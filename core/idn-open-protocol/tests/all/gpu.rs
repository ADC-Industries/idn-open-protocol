//! Pictures on the GPU between programs on one machine (`gpu/1`, §E.27): an output given
//! its application's GPU sends pictures that are there too; an input given a device on the
//! same GPU gets them GPU to GPU, another without one gets the samples through shared
//! memory, and once only the first reads, the samples aren't copied there at all.
#![cfg(all(feature = "gpu", target_os = "linux"))]

use idn_open_protocol::api::{Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig};
use idn_open_protocol::gpu::{GpuHandIn, PlaneAt};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::Arc;
use std::time::{Duration, Instant};

use idn_open_protocol::gpu::block_on;

/// Two devices on this machine's GPU (as two programs have), or none.
fn two_devices() -> Option<(GpuHandIn, GpuHandIn)> {
    let [a, b] = devices()?;
    Some((a, b))
}

/// As many devices on this machine's GPU, or none.
fn devices<const N: usize>() -> Option<[GpuHandIn; N]> {
    let mut d = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    d.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(d);
    let adapter = block_on(instance.request_adapter(&Default::default())).ok()?;
    if adapter.get_info().device_type == wgpu::DeviceType::Cpu {
        return None;
    }
    let dev = || {
        let (device, queue) = block_on(adapter.request_device(&Default::default())).ok()?;
        Some(GpuHandIn { device, queue })
    };
    let all: Option<Vec<GpuHandIn>> = (0..N).map(|_| dev()).collect();
    all?.try_into().ok()
}

#[test]
fn pictures_go_gpu_to_gpu_and_samples_stay_out_of_shared_memory() {
    let Some((a, b)) = two_devices() else {
        idn_common::testing::skip("gpu", "no Vulkan GPU here");
        return;
    };
    let (w, h) = (320usize, 180usize);
    let values = [100u8, 110, 120];
    let sizes = [(w, h), (w / 2, h), (w / 2, h)];
    // The planes on the GPU, packed one after another as the application has them.
    let mut bytes = Vec::new();
    let mut from = Vec::new();
    for (&(pw, ph), &v) in sizes.iter().zip(&values) {
        from.push(PlaneAt {
            offset: bytes.len() as u64,
            row_bytes: pw as u32,
            width: pw as u32,
            height: ph as u32,
        });
        bytes.extend(std::iter::repeat_n(v, pw * ph));
    }
    let src = a.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes.len() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    a.queue.write_buffer(&src, 0, &bytes);
    let planes: Arc<Vec<Plane>> = Arc::new(
        sizes
            .iter()
            .zip(&values)
            .map(|(&(pw, ph), &v)| Plane {
                width: pw,
                height: ph,
                data: vec![v; pw * ph],
            })
            .collect(),
    );

    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("GPU")).unwrap();
    out.use_gpu(Some(a.clone()));
    let addr = format!("127.0.0.1:{}", out.port());
    let on_gpu = Input::open(InputConfig {
        receiver_name: "on the GPU".into(),
        gpu: Some(b.clone()),
        ..InputConfig::new(&addr)
    })
    .unwrap();
    let mut on_cpu = Some(
        Input::open(InputConfig {
            receiver_name: "on the CPU".into(),
            ..InputConfig::new(&addr)
        })
        .unwrap(),
    );
    let send = || {
        out.send_planes_gpu(
            PlanarFrame {
                layout: Fourcc::Shq2,
                width: w,
                height: h,
                planes: planes.clone(),
                timestamp: None,
                timecode: None,
                own_clock: false,
                audio: None,
                coded: None,
                color: None,
            },
            &src,
            &from,
        )
        .unwrap()
    };
    // (GPU pictures, CPU pictures through the ring, GPU pictures after the CPU reader left)
    let (mut gpu_n, mut cpu_n, mut gpu_alone) = (0, 0, 0);
    let mut checked = false;
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end && gpu_alone < 20 {
        send();
        while let Some(ev) = on_gpu.recv(Duration::from_millis(1)) {
            if let InputEvent::Video(v) = ev
                && v.via == "machine"
            {
                // (The first through the rings may come before it took them on the GPU.)
                let Some(g) = v.gpu.as_ref() else {
                    assert!(on_cpu.is_some() && gpu_n == 0, "on the GPU from then on");
                    continue;
                };
                assert!(v.picture.planes.iter().all(|p| p.data.is_empty()));
                if !checked {
                    let got = g.read_planes(&b).unwrap();
                    for (k, p) in got.iter().enumerate() {
                        assert_eq!(p.len(), sizes[k].0 * sizes[k].1);
                        assert!(p.iter().all(|&x| x == values[k]), "plane {k}");
                    }
                    checked = true;
                }
                if on_cpu.is_some() {
                    gpu_n += 1;
                } else {
                    gpu_alone += 1;
                }
            }
        }
        if let Some(c) = &on_cpu {
            while let Some(ev) = c.recv(Duration::from_millis(1)) {
                if let InputEvent::Video(v) = ev
                    && v.via == "machine"
                {
                    assert!(v.gpu.is_none());
                    assert!(v.picture.planes[0].data.iter().all(|&x| x == values[0]));
                    cpu_n += 1;
                }
            }
            if gpu_n >= 20 && cpu_n >= 20 {
                // The samples' reader leaves: the GPU's reader goes on alone.
                on_cpu = None;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    eprintln!("GPU {gpu_n} with the CPU reader, CPU {cpu_n}, GPU alone {gpu_alone}");
    let st = out.stats();
    assert_eq!((st.machine_readers, st.gpu_readers), (1, 1), "{st:?}");
    assert!(gpu_n >= 20 && cpu_n >= 20, "GPU {gpu_n}, CPU {cpu_n}");
    assert!(gpu_alone >= 20, "{gpu_alone} pictures on the GPU alone");
    assert!(checked);
}

/// The application opens its GPU again and gives the output the new device: the receivers get
/// its pictures from there, the one on the GPU and the one whose SpeedHQ is encoded there, and
/// none of the old ones after them.
#[test]
fn an_output_goes_on_with_another_device() {
    use idn_open_protocol::gpu::ReadBuffers;
    use idn_open_protocol::input::VideoIn;
    use idn_open_protocol::picture::sizes_only;
    let Some([a, b, c]) = devices::<3>() else {
        idn_common::testing::skip("gpu", "no Vulkan GPU here");
        return;
    };
    let (w, h) = (320usize, 180usize);
    let sizes = [(w, h), (w / 2, h), (w / 2, h)];
    let (before, after) = ([100u8, 110, 120], [50u8, 140, 90]);
    let (mut from, mut end) = (Vec::new(), 0);
    for &(pw, ph) in &sizes {
        from.push(PlaneAt {
            offset: end,
            row_bytes: pw as u32,
            width: pw as u32,
            height: ph as u32,
        });
        end += (pw * ph) as u64;
    }
    let picture = |hand: &GpuHandIn, values: [u8; 3]| {
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: end,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let planes = sizes.iter().zip(values);
        let bytes: Vec<u8> = planes
            .flat_map(|(&(pw, ph), v)| std::iter::repeat_n(v, pw * ph))
            .collect();
        hand.queue.write_buffer(&buffer, 0, &bytes);
        let planes = sizes.iter().zip(values);
        let planes = planes.map(|(&(width, height), v)| Plane {
            width,
            height,
            data: vec![v; width * height],
        });
        (buffer, Arc::new(planes.collect::<Vec<Plane>>()))
    };
    let (old, new) = (picture(&a, before), picture(&c, after));

    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Opened again")).unwrap();
    out.use_gpu(Some(a.clone()));
    let addr = format!("127.0.0.1:{}", out.port());
    let here = Input::open(InputConfig {
        receiver_name: "on the GPU".into(),
        gpu: Some(b.clone()),
        ..InputConfig::new(&addr)
    })
    .unwrap();
    let there = Input::open(InputConfig {
        receiver_name: "over the network".into(),
        machine: false,
        ..InputConfig::new(&addr)
    })
    .unwrap();
    let send = |(src, samples): &(wgpu::Buffer, Arc<Vec<Plane>>)| {
        let f = PlanarFrame {
            layout: Fourcc::Shq2,
            width: w,
            height: h,
            planes: samples.clone(),
            ..Default::default()
        };
        if out.samples_wanted() {
            out.send_planes_gpu(f, src, &from).unwrap();
        } else {
            let planes = Arc::new(sizes_only(&sizes));
            let f = PlanarFrame { planes, ..f };
            out.send_planes_gpu_sizes(f, src, &from).unwrap();
        }
    };
    let kept = ReadBuffers::default();
    // Whether it is the picture of the new device; it is one of the two, all of it.
    let is_new = |v: &VideoIn| {
        let planes = match &v.gpu {
            Some(g) => g.read_planes_kept(&b, &kept).unwrap(),
            None => v.picture.planes.iter().map(|p| p.data.to_vec()).collect(),
        };
        let is = |values: [u8; 3]| {
            let mut all = planes.iter().zip(values);
            // (SpeedHQ may be a level off.)
            all.all(|(p, v)| !p.is_empty() && p.iter().all(|&x| x.abs_diff(v) <= 2))
        };
        assert!(is(before) || is(after), "neither picture, or a mix");
        is(after)
    };
    // (Pictures of the old device, then of the new one: on the GPU here, over the network.)
    let (mut olds, mut news) = ([0, 0], [0, 0]);
    let mut given = false;
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end && news.iter().any(|&n| n < 10) {
        if !given && olds.iter().all(|&n| n >= 10) {
            out.use_gpu(Some(c.clone()));
            given = true;
        }
        send(if given { &new } else { &old });
        for (k, input) in [&here, &there].into_iter().enumerate() {
            while let Some(ev) = input.recv(Duration::from_millis(1)) {
                let InputEvent::Video(v) = ev else { continue };
                let on_gpu = v.gpu.is_some();
                if is_new(&v) {
                    assert!(given);
                    news[k] += usize::from(k == 1 || on_gpu);
                } else {
                    assert_eq!(news[k], 0, "an old picture after a new one");
                    olds[k] += usize::from(k == 1 || on_gpu);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        news.iter().all(|&n| n >= 10),
        "of the old device {olds:?}, of the new one {news:?}"
    );
}

/// A picture above 8 bits goes GPU to GPU in 16 bits to an input that asked for them, its
/// samples staying out of memory; one that takes 8 on the GPU gets it rounded, beside the
/// first too, and never misread; when it leaves, the first has 16 bits again.
#[test]
fn sixteen_bits_go_gpu_to_gpu_while_every_reader_takes_them() {
    use idn_open_protocol::gpu::ReadBuffers;
    use idn_open_protocol::input::VideoIn;
    use idn_open_protocol::picture::{Depth, sizes_only};
    use idn_open_protocol::shq::Plane16;
    let Some((a, b)) = two_devices() else {
        idn_common::testing::skip("gpu", "no Vulkan GPU here");
        return;
    };
    let (w, h) = (320usize, 180usize);
    // (10-bit values: the first and the last round up.)
    let values = [0x6480u16, 0x6e40, 0x78c0];
    let rounded = values.map(|v| ((v + 128) >> 8) as u8);
    let sizes = [(w, h), (w / 2, h), (w / 2, h)];
    let (mut bytes, mut from) = (Vec::new(), Vec::new());
    for (&(pw, ph), &v) in sizes.iter().zip(&values) {
        from.push(PlaneAt {
            offset: bytes.len() as u64,
            row_bytes: pw as u32 * 2,
            width: pw as u32,
            height: ph as u32,
        });
        bytes.extend(v.to_le_bytes().repeat(pw * ph));
    }
    let src = a.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes.len() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    a.queue.write_buffer(&src, 0, &bytes);
    let samples: Vec<Plane16> = sizes
        .iter()
        .zip(&values)
        .map(|(&(width, height), &v)| Plane16 {
            width,
            height,
            data: vec![v; width * height],
        })
        .collect();
    let samples = Arc::new(samples);

    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let mut cfg = OutputConfig::new("Deep");
    cfg.color_info = Some(idn_open_protocol::ext::ColorInfo {
        bits: 10,
        ..Default::default()
    });
    let out = Output::new(&publisher, cfg).unwrap();
    out.use_gpu(Some(a.clone()));
    let open = |name: &str, precise: bool| {
        Input::open(InputConfig {
            receiver_name: name.into(),
            gpu: Some(b.clone()),
            precise,
            ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
        })
        .unwrap()
    };
    let kept = ReadBuffers::default();
    // Whatever way a picture comes, its samples are the ones sent: how many bits it has on
    // the GPU (`None`: it came in memory).
    let look = |v: &VideoIn| -> Option<Depth> {
        let Some(g) = &v.gpu else {
            for (k, p) in v.picture.precise.iter().flatten().enumerate() {
                assert!(p.data.iter().all(|&x| x == values[k]), "plane {k}");
            }
            for (k, p) in v.picture.planes.iter().enumerate() {
                assert!(p.data.iter().all(|&x| x == rounded[k]), "plane {k}");
            }
            return None;
        };
        if g.desc.depth == Depth::Sixteen {
            assert_eq!(g.desc.bits, 10);
            let got = g.read_planes16_kept(&b, &kept).unwrap();
            for (k, p) in got.iter().enumerate() {
                assert_eq!(p.len(), sizes[k].0 * sizes[k].1);
                assert!(p.iter().all(|&x| x == values[k]), "plane {k}");
            }
        } else {
            let got = g.read_planes_kept(&b, &kept).unwrap();
            for (k, p) in got.iter().enumerate() {
                assert!(p.iter().all(|&x| x == rounded[k]), "plane {k}");
            }
        }
        Some(g.desc.depth)
    };
    let send = || {
        let frame = PlanarFrame {
            layout: Fourcc::Shq2,
            width: w,
            height: h,
            planes: Arc::new(sizes_only(&sizes)),
            ..Default::default()
        };
        let wanted = out.samples_wanted().then(|| samples.clone());
        out.send_planes_gpu_precise(frame, wanted, &src, &from)
            .unwrap()
    };
    let deep = open("16 bits", true);
    let mut eight: Option<Input> = None;
    // The first alone, the second beside it, the first alone again.
    let (mut alone, mut beside, mut again) = (0, 0, 0);
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end && again < 10 {
        send();
        while let Some(ev) = deep.recv(Duration::from_millis(1)) {
            if let InputEvent::Video(v) = ev
                && v.via == "machine"
                && look(&v) == Some(Depth::Sixteen)
            {
                if eight.is_none() && beside == 0 {
                    assert!(v.picture.planes.iter().all(|p| p.data.is_empty()));
                    alone += 1;
                } else if eight.is_none() {
                    again += 1;
                }
            }
        }
        if let Some(e) = &eight {
            while let Some(ev) = e.recv(Duration::from_millis(1)) {
                if let InputEvent::Video(v) = ev
                    && v.via == "machine"
                {
                    let depth = look(&v);
                    assert_ne!(depth, Some(Depth::Sixteen), "it asked for 8");
                    beside += usize::from(depth.is_some());
                }
            }
            if beside >= 20 {
                eight = None;
            }
        } else if alone >= 10 && beside == 0 {
            eight = Some(open("8 bits", false));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        alone >= 10 && beside >= 20 && again >= 10,
        "16 bits alone {alone}, 8 bits beside {beside}, 16 bits again {again}"
    );
}

/// A picture shrunk on the GPU by whole factors (the proxy of a 1080p or 2160p picture)
/// has exactly the samples the CPU's area scaling gives.
#[test]
fn a_picture_shrinks_on_the_gpu_as_on_the_cpu() {
    use idn_open_protocol::gpu::{GpuPicture, PlaneShrink, open_device, slot_layout};
    let Some(hand) = open_device("test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let shrink = PlaneShrink::new(&hand.device);
    let mut seed = 7u32;
    for (w, h, k) in [(1920u32, 1080u32, 3u32), (3840, 2160, 6), (1280, 720, 2)] {
        // 4:2:2: Y, then Cb and Cr half as wide.
        let sizes = [(w, h), (w / 2, h), (w / 2, h)];
        let (at, bytes) = slot_layout(&sizes, idn_open_protocol::picture::Depth::Eight);
        let mut data = vec![0u8; bytes as usize];
        let mut planes = Vec::new();
        for p in &at {
            let mut samples = Vec::with_capacity((p.width * p.height) as usize);
            for y in 0..p.height as usize {
                for x in 0..p.width as usize {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    let v = ((seed >> 16) as u8 / 2).wrapping_add((x / 7 + y / 5) as u8);
                    data[p.offset as usize + y * p.row_bytes as usize + x] = v;
                    samples.push(v);
                }
            }
            planes.push(Plane {
                width: p.width as usize,
                height: p.height as usize,
                data: samples,
            });
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        let pic = GpuPicture::eight(Arc::new(buffer), at);
        let small: Vec<(u32, u32)> = sizes.iter().map(|&(pw, ph)| (pw / k, ph / k)).collect();
        assert!(PlaneShrink::fits(&pic.planes, &small));
        let out = shrink.run(&hand, &pic, &small).expect("shrunk");
        let got = out.read_planes(&hand).unwrap();
        for (i, p) in planes.iter().enumerate() {
            let want = idn_open_protocol::scale::area(p, small[i].0 as usize, small[i].1 as usize);
            assert_eq!(got[i], want.data, "{w}x{h} by {k}, plane {i}");
        }
    }
    // Not a whole factor: not shrunk there.
    assert!(!PlaneShrink::fits(
        &slot_layout(&[(1366, 768)], idn_open_protocol::picture::Depth::Eight).0,
        &[(640, 360)]
    ));
}

/// A picture shrunk on the GPU to a size that isn't a whole factor of it (a receiver's
/// --max-size of 1000x600 makes 1000x562): each sample within one step of the CPU's area
/// scaling, and almost all the same.
#[test]
fn a_picture_shrinks_to_any_smaller_size_on_the_gpu() {
    use idn_open_protocol::gpu::{GpuPicture, PlaneShrink, open_device, slot_layout};
    let Some(hand) = open_device("test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let shrink = PlaneShrink::new(&hand.device);
    let mut seed = 11u32;
    for (w, h, nw, nh) in [
        (3840u32, 2160u32, 1000u32, 562u32),
        (1920, 1080, 1000, 562),
        (1920, 1080, 640, 270),
    ] {
        let sizes = [(w, h), (w / 2, h), (w / 2, h)];
        let small = [(nw, nh), (nw / 2, nh), (nw / 2, nh)];
        let (at, bytes) = slot_layout(&sizes, idn_open_protocol::picture::Depth::Eight);
        let mut data = vec![0u8; bytes as usize];
        let mut planes = Vec::new();
        for p in &at {
            let mut samples = Vec::with_capacity((p.width * p.height) as usize);
            for y in 0..p.height as usize {
                for x in 0..p.width as usize {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    let v = ((seed >> 16) as u8 / 3).wrapping_add(((x / 9 + y / 4) * 7) as u8);
                    data[p.offset as usize + y * p.row_bytes as usize + x] = v;
                    samples.push(v);
                }
            }
            planes.push(Plane {
                width: p.width as usize,
                height: p.height as usize,
                data: samples,
            });
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        let pic = GpuPicture::eight(Arc::new(buffer), at);
        assert!(PlaneShrink::fits_any(&pic.planes, &small));
        let out = shrink.run(&hand, &pic, &small).expect("shrunk");
        let got = out.read_planes(&hand).unwrap();
        for (i, p) in planes.iter().enumerate() {
            let want = idn_open_protocol::scale::area(p, small[i].0 as usize, small[i].1 as usize);
            let (mut off, mut worst) = (0usize, 0u8);
            for (a, b) in got[i].iter().zip(&want.data) {
                worst = worst.max(a.abs_diff(*b));
                off += (a != b) as usize;
            }
            assert!(
                worst <= 1,
                "{w}x{h} to {nw}x{nh}, plane {i}: {worst} steps off"
            );
            assert!(
                off * 100 < want.data.len(),
                "{off} of {} off",
                want.data.len()
            );
        }
    }
}
