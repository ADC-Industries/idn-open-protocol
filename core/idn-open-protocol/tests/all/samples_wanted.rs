//! An output knows whether anything wants its pictures' samples in memory (§E.27): an
//! idle tap (a gateway with nothing to record) doesn't; a tap or a receiver does.

use idn_open_protocol::api::{Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[test]
fn samples_are_wanted_by_taps_that_want_them_and_by_receivers() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Program")).unwrap();
    assert!(!out.samples_wanted(), "nothing takes it");
    let recording = Arc::new(AtomicBool::new(false));
    let r = recording.clone();
    let idle = out.tap_while(move || r.load(Ordering::Relaxed), |_| {});
    assert!(!out.samples_wanted(), "a gateway with nothing to record");
    recording.store(true, Ordering::Relaxed);
    assert!(out.samples_wanted(), "a gateway recording");
    drop(idle);
    let tap = out.tap(|_| {});
    assert!(out.samples_wanted(), "a plain tap");
    drop(tap);
    assert!(!out.samples_wanted());
    // A receiver over the network wants them once its session has had a picture.
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{}", out.port()))).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !out.samples_wanted() {
        assert!(Instant::now() < end, "the receiver's session doesn't count");
        let plane = |w: usize, v: u8| Plane {
            width: w,
            height: 36,
            data: vec![v; w * 36],
        };
        let _ = out.send_planes(PlanarFrame {
            layout: Fourcc::Shq2,
            width: 64,
            height: 36,
            planes: Arc::new(vec![plane(64, 120), plane(32, 128), plane(32, 128)]),
            timestamp: None,
            timecode: None,
            own_clock: false,
            audio: None,
            coded: None,
            color: None,
        });
        let _ = input.recv(Duration::from_millis(50));
    }
}

/// Decoded pictures are needed for a tap only while it wants some: an idle recorder kept a
/// file player decoding for nothing.
#[test]
fn an_idle_tap_needs_no_decoded_pictures() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("File")).unwrap();
    assert!(!out.needs_pictures(), "nothing takes it");
    let recording = Arc::new(AtomicBool::new(false));
    let r = recording.clone();
    let idle = out.tap_while(move || r.load(Ordering::Relaxed), |_| {});
    assert!(!out.needs_pictures(), "a recorder with nothing to record");
    recording.store(true, Ordering::Relaxed);
    assert!(out.needs_pictures(), "a recorder recording");
    drop(idle);
    let _tap = out.tap(|_| {});
    assert!(out.needs_pictures(), "a plain tap");
}

/// A receiver on this machine taking pictures through the ring wants them only there
/// (`samples_wanted_off_ring` false), and a picture filled straight into the ring
/// (`send_planes_filled`) reaches it with its samples.
#[test]
fn a_receiver_through_the_ring_wants_samples_only_there() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Ring")).unwrap();
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{}", out.port()))).unwrap();
    let plane = |w: usize, v: u8, samples: bool| Plane {
        width: w,
        height: 36,
        data: if samples { vec![v; w * 36] } else { Vec::new() },
    };
    let frame = |samples: bool| PlanarFrame {
        layout: Fourcc::Shq2,
        width: 64,
        height: 36,
        planes: Arc::new(vec![
            plane(64, 120, samples),
            plane(32, 100, samples),
            plane(32, 150, samples),
        ]),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    };
    // Until its pictures come through the ring.
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < end, "never through the ring alone");
        let _ = out.send_planes(frame(true));
        while let Some(ev) = input.recv(Duration::from_millis(20)) {
            let _ = ev;
        }
        if out.samples_wanted() && !out.samples_wanted_off_ring() {
            break;
        }
    }
    // Filled straight into the ring: the receiver gets the samples written.
    let mut got = None;
    let end = Instant::now() + Duration::from_secs(10);
    while got.is_none() {
        assert!(Instant::now() < end, "no filled picture came");
        let _ = out.send_planes_filled(frame(false), &mut |planes| {
            for (p, v) in planes.iter_mut().zip([60u8, 90, 200]) {
                p.fill(v);
            }
            true
        });
        while let Some(ev) = input.recv(Duration::from_millis(20)) {
            if let InputEvent::Video(v) = ev
                && v.via == "machine"
                && v.picture.planes[0].data.first() == Some(&60)
            {
                got = Some(v.picture);
            }
        }
    }
    let p = got.unwrap();
    assert!(p.planes[0].data.iter().all(|&b| b == 60));
    assert!(p.planes[1].data.iter().all(|&b| b == 90));
    assert!(p.planes[2].data.iter().all(|&b| b == 200));
}

/// A picture whose samples are left where they are (`send_planes_later`) is never read by the
/// thread that sends it, and reaches both a receiver through the ring and one over the
/// connection with its samples; a tap that reads samples is given none of it.
#[test]
fn a_picture_read_later_is_read_by_its_receivers() {
    use idn_open_protocol::picture::SamplesLater;
    struct Elsewhere {
        sender: std::thread::ThreadId,
        by_the_sender: AtomicBool,
    }
    impl SamplesLater for Elsewhere {
        fn read(&self, planes: &mut [&mut [u8]]) -> bool {
            if std::thread::current().id() == self.sender {
                self.by_the_sender.store(true, Ordering::Relaxed);
            }
            for (p, v) in planes.iter_mut().zip([60u8, 128, 128]) {
                p.fill(v);
            }
            true
        }
        fn there(&self) -> bool {
            true
        }
        fn done(&self) {}
    }
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Later")).unwrap();
    let tapped = Arc::new(AtomicBool::new(false));
    let t = tapped.clone();
    let _tap = out.tap_while(|| false, move |_| t.store(true, Ordering::Relaxed));
    let addr = format!("127.0.0.1:{}", out.port());
    let far = Input::open(InputConfig {
        machine: false,
        ..InputConfig::new(&addr)
    })
    .unwrap();
    let here = Input::open(InputConfig::new(&addr)).unwrap();
    let from = Arc::new(Elsewhere {
        sender: std::thread::current().id(),
        by_the_sender: AtomicBool::new(false),
    });
    let sizes = |w: usize| Plane {
        width: w,
        height: 36,
        data: Vec::new(),
    };
    let (mut ring, mut connection) = (false, false);
    let end = Instant::now() + Duration::from_secs(20);
    while !(ring && connection) {
        assert!(
            Instant::now() < end,
            "ring: {ring}, connection: {connection}"
        );
        let f = PlanarFrame {
            layout: Fourcc::Shq2,
            width: 64,
            height: 36,
            planes: Arc::new(vec![sizes(64), sizes(32), sizes(32)]),
            timestamp: None,
            timecode: None,
            own_clock: false,
            audio: None,
            coded: None,
            color: None,
        };
        out.send_planes_later(f, from.clone()).unwrap();
        let near = |v: &u8| v.abs_diff(60) <= 2;
        while let Some(ev) = far.recv(Duration::from_millis(10)) {
            if let InputEvent::Video(v) = ev {
                connection |= v.picture.planes[0].data.first().is_some_and(near);
            }
        }
        while let Some(ev) = here.recv(Duration::from_millis(10)) {
            if let InputEvent::Video(v) = ev {
                ring |= v.via == "machine" && v.picture.planes[0].data.first().is_some_and(near);
            }
        }
    }
    assert!(!from.by_the_sender.load(Ordering::Relaxed));
    assert!(!tapped.load(Ordering::Relaxed), "a tap got none of it");
}

/// An input of this same process takes a picture whose samples are left where they are as a
/// receiver does: it reads them on its own thread, and doesn't make the application send them
/// with its pictures (`taps_want_samples`), though it wants them in this process's memory. One
/// taken back before it was read is counted as late, not shown.
#[test]
fn an_input_of_this_process_reads_a_picture_left_where_it_is() {
    use idn_open_protocol::input::ConnectionState;
    use idn_open_protocol::picture::SamplesLater;
    struct Elsewhere {
        sender: std::thread::ThreadId,
        by_the_sender: AtomicBool,
        there: bool,
    }
    impl SamplesLater for Elsewhere {
        fn read(&self, planes: &mut [&mut [u8]]) -> bool {
            if std::thread::current().id() == self.sender {
                self.by_the_sender.store(true, Ordering::Relaxed);
            }
            for (p, v) in planes.iter_mut().zip([60u8, 90, 200]) {
                p.fill(v);
            }
            self.there
        }
        fn there(&self) -> bool {
            self.there
        }
        fn done(&self) {}
    }
    let (_publisher, out) = output("Read here");
    let input = Input::open(InputConfig {
        local: true,
        ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
    })
    .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !matches!(
        input.recv(Duration::from_millis(50)),
        Some(InputEvent::State(ConnectionState::Connected(_)))
    ) {
        assert!(Instant::now() < end, "not connected");
    }
    assert!(!out.taps_want_samples(), "it reads them itself");
    assert!(out.samples_wanted(), "its samples are wanted all the same");
    assert!(
        out.samples_wanted_off_ring(),
        "here, not straight into shared memory"
    );
    let from = |there| {
        Arc::new(Elsewhere {
            sender: std::thread::current().id(),
            by_the_sender: AtomicBool::new(false),
            there,
        })
    };
    let frame = || PlanarFrame {
        planes: Arc::new(idn_open_protocol::picture::sizes_only(&[
            (64, 36),
            (32, 36),
            (32, 36),
        ])),
        ..ready(0)
    };
    // Taken back before it is read, then one still there.
    out.send_planes_later(frame(), from(false)).unwrap();
    let whole = from(true);
    out.send_planes_later(frame(), whole.clone()).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let got = loop {
        assert!(Instant::now() < end, "no picture came");
        if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(50)) {
            break v;
        }
    };
    assert_eq!(got.via, "local");
    for (p, v) in got.picture.planes.iter().zip([60u8, 90, 200]) {
        assert!(p.data.len() == p.width * p.height && p.data.iter().all(|&b| b == v));
    }
    assert!(!whole.by_the_sender.load(Ordering::Relaxed));
    let st = input.stats();
    assert_eq!((st.video, st.late), (1, 1), "shown, and taken back");
    // A recorder beside it still has every picture sent with its samples.
    let recorder = out.tap(|_| {});
    assert!(out.taps_want_samples());
    drop(recorder);
    assert!(!out.taps_want_samples());
    drop(input);
}

/// A receiver on this machine keeps its pictures through the ring while a receiver over
/// the network gets SpeedHQ from the GPU (§E.26, §E.27). The output sends its samples
/// only while `samples_wanted` says so, as the switcher does: counted out while the GPU
/// encoded for it, the receiver here never had samples in the ring and was served over
/// the connection (a monitor on the switcher's PC beside a projector, 2026-11-03).
#[cfg(feature = "gpu")]
#[test]
fn a_receiver_here_keeps_the_ring_beside_one_the_gpu_encodes_for() {
    use idn_open_protocol::gpu::{GpuPicture, open_device, slot_layout};
    let Some(hand) = open_device("test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Both")).unwrap();
    out.use_gpu(Some(hand.clone()));
    let addr = format!("127.0.0.1:{}", out.port());
    let far = Input::open(InputConfig {
        machine: false,
        ..InputConfig::new(&addr)
    })
    .unwrap();
    let here = Input::open(InputConfig::new(&addr)).unwrap();
    let (w, h) = (64u32, 36u32);
    let (at, bytes) = slot_layout(
        &[(w, h), (w / 2, h), (w / 2, h)],
        idn_open_protocol::picture::Depth::Eight,
    );
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let mut data = vec![0u8; bytes as usize];
    for (p, v) in at.iter().zip([120u8, 100, 150]) {
        for y in 0..p.height as usize {
            let o = p.offset as usize + y * p.row_bytes as usize;
            data[o..o + p.width as usize].fill(v);
        }
    }
    hand.queue.write_buffer(&buffer, 0, &data);
    let pic = GpuPicture::eight(Arc::new(buffer), at.clone());
    let plane = |pw: u32, v: u8, samples: bool| Plane {
        width: pw as usize,
        height: h as usize,
        data: if samples {
            vec![v; (pw * h) as usize]
        } else {
            Vec::new()
        },
    };
    let frame = |samples: bool| PlanarFrame {
        layout: Fourcc::Shq2,
        width: w as usize,
        height: h as usize,
        planes: Arc::new(vec![
            plane(w, 120, samples),
            plane(w / 2, 100, samples),
            plane(w / 2, 150, samples),
        ]),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    };
    // The last pictures the receiver here got, by how they came.
    let mut via: std::collections::VecDeque<&'static str> = Default::default();
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(
            Instant::now() < end,
            "the receiver here never kept to the ring: {via:?}"
        );
        let samples = out.samples_wanted();
        let _ = if samples {
            out.send_planes_gpu(frame(true), &pic.buffer, &pic.planes)
        } else {
            out.send_planes_gpu_sizes(frame(false), &pic.buffer, &pic.planes)
        };
        while far.recv(Duration::ZERO).is_some() {}
        while let Some(ev) = here.recv(Duration::from_millis(30)) {
            if let InputEvent::Video(v) = ev {
                via.push_back(v.via);
                if via.len() > 20 {
                    via.pop_front();
                }
            }
        }
        if via.len() == 20 && via.iter().all(|&v| v == "machine") {
            break;
        }
    }
}

/// A recorder on the GPU whose recording stopped (a gateway idle for its last seconds)
/// gets no picture with neither samples nor a copy on the GPU: the switcher's pictures,
/// left on the GPU while nothing records, reached the encoder so and it panicked, and
/// every later recording of that switcher was empty.
#[cfg(feature = "gpu")]
#[test]
fn an_idle_recorder_on_the_gpu_gets_no_empty_pictures() {
    use idn_open_protocol::gpu::{GpuPicture, open_device, slot_layout};
    use std::sync::atomic::AtomicUsize;
    let Some(hand) = open_device("test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Program")).unwrap();
    out.use_gpu(Some(hand.clone()));
    let (w, h) = (64u32, 36u32);
    let (at, bytes) = slot_layout(
        &[(w, h), (w / 2, h), (w / 2, h)],
        idn_open_protocol::picture::Depth::Eight,
    );
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let pic = GpuPicture::eight(Arc::new(buffer), at);
    let plane = |pw: u32| Plane {
        width: pw as usize,
        height: h as usize,
        data: Vec::new(),
    };
    let frame = || PlanarFrame {
        layout: Fourcc::Shq2,
        width: w as usize,
        height: h as usize,
        planes: Arc::new(vec![plane(w), plane(w / 2), plane(w / 2)]),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    };
    let recording = Arc::new(AtomicBool::new(true));
    let (got, empty) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (r, g, e) = (recording.clone(), got.clone(), empty.clone());
    let _tap = out.tap_gpu_while(
        move || r.load(Ordering::Relaxed),
        move |f| {
            g.fetch_add(1, Ordering::Relaxed);
            if f.gpu.is_none() && f.planes.first().is_some_and(|p| p.data.is_empty()) {
                e.fetch_add(1, Ordering::Relaxed);
            }
        },
    );
    for i in 0..20 {
        if i == 10 {
            recording.store(false, Ordering::Relaxed); // the last recording stopped
        }
        let _ = out.send_planes_gpu_sizes(frame(), &pic.buffer, &pic.planes);
    }
    assert!(
        got.load(Ordering::Relaxed) >= 10,
        "recording, it took the pictures on the GPU"
    );
    assert_eq!(
        empty.load(Ordering::Relaxed),
        0,
        "pictures with nothing to take"
    );
}

/// A file's picture kept on the GPU that comes with its compressed picture too (H.264
/// passed through) reaches a tap on the GPU with its picture there: sent as a compressed
/// one, it went without it, and the switcher's input of the file had nothing to show (lab
/// 321-B, 321-C).
#[cfg(feature = "gpu")]
#[test]
fn a_picture_on_the_gpu_with_its_compressed_one_keeps_its_gpu_picture() {
    use idn_open_protocol::codec::{Codec, CodedPicture};
    use idn_open_protocol::gpu::{GpuPicture, open_device, slot_layout};
    use std::sync::atomic::AtomicUsize;
    let Some(hand) = open_device("test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("File")).unwrap();
    out.use_gpu(Some(hand.clone()));
    let (w, h) = (64u32, 36u32);
    let (at, bytes) = slot_layout(
        &[(w, h), (w / 2, h), (w / 2, h)],
        idn_open_protocol::picture::Depth::Eight,
    );
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let pic = GpuPicture::eight(Arc::new(buffer), at);
    let plane = |pw: u32| Plane {
        width: pw as usize,
        height: h as usize,
        data: Vec::new(),
    };
    let (on_gpu, none) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (g, n) = (on_gpu.clone(), none.clone());
    let _tap = out.tap_gpu_while(
        || true,
        move |f| {
            if f.gpu.is_some() {
                g.fetch_add(1, Ordering::Relaxed);
            } else {
                n.fetch_add(1, Ordering::Relaxed);
            }
        },
    );
    for _ in 0..5 {
        let f = PlanarFrame {
            layout: Fourcc::Shq2,
            width: w as usize,
            height: h as usize,
            planes: Arc::new(vec![plane(w), plane(w / 2), plane(w / 2)]),
            timestamp: None,
            timecode: None,
            own_clock: false,
            audio: None,
            coded: Some(CodedPicture {
                codec: Codec::H264,
                keyframe: true,
                data: vec![0, 0, 0, 1, 0x65],
                extra: Vec::new(),
            }),
            color: None,
        };
        out.send_planes_gpu_only(f, pic.clone()).unwrap();
    }
    assert_eq!(
        on_gpu.load(Ordering::Relaxed),
        5,
        "each with its picture on the GPU"
    );
    assert_eq!(none.load(Ordering::Relaxed), 0);
}

/// A picture of 16 bits a sample on the GPU only: a tap that takes them gets it as it is,
/// another in 8 bits; an output without the GPU can't round it, and refuses it. An 8-bit
/// one goes to both as it came.
#[cfg(feature = "gpu")]
#[test]
fn a_tap_on_the_gpu_gets_the_depth_it_takes() {
    use idn_open_protocol::gpu::{GpuPicture, open_device, slot_layout};
    use idn_open_protocol::picture::{Depth, sizes_only};
    use std::sync::Mutex;
    let Some(hand) = open_device("test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Deep")).unwrap();
    let picture = |depth: Depth| {
        let (at, bytes) = slot_layout(&[(64, 36), (32, 36), (32, 36)], depth);
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let data = 0x6480u16.to_le_bytes().repeat(bytes as usize / 2);
        hand.queue.write_buffer(&buffer, 0, &data);
        let mut pic = GpuPicture::eight(Arc::new(buffer), at);
        if depth == Depth::Sixteen {
            (pic.desc.depth, pic.desc.bits) = (depth, 10);
        }
        pic
    };
    let frame = || PlanarFrame {
        layout: Fourcc::Shq2,
        width: 64,
        height: 36,
        planes: Arc::new(sizes_only(&[(64, 36), (32, 36), (32, 36)])),
        ..Default::default()
    };
    let deep = picture(Depth::Sixteen);
    assert!(out.send_planes_gpu_only(frame(), deep.clone()).is_err());
    out.use_gpu(Some(hand.clone()));
    let came: Arc<Mutex<Vec<(&str, GpuPicture)>>> = Arc::default();
    let note = |name: &'static str| {
        let came = came.clone();
        move |f: &idn_open_protocol::api::TappedFrame| {
            let g = f.gpu.clone().expect("on the GPU");
            assert_eq!(f.desc().depth, g.desc.depth);
            came.lock().unwrap().push((name, g));
        }
    };
    let _eight = out.tap_gpu_while(|| true, note("8"));
    let _sixteen = out.tap_gpu_precise_while(|| true, note("16"));
    assert!(!out.samples_wanted());
    out.send_planes_gpu_only(frame(), deep.clone()).unwrap();
    let got = std::mem::take(&mut *came.lock().unwrap());
    let named = |name: &str| got.iter().find(|g| g.0 == name).expect("came").1.clone();
    assert!(Arc::ptr_eq(&named("16").buffer, &deep.buffer));
    assert_eq!(named("16").desc.bits, 10);
    let eight = named("8");
    assert_eq!(eight.desc.depth, Depth::Eight);
    assert_eq!(eight.read_planes(&hand).unwrap()[2], [0x65; 32 * 36]);
    let plain = picture(Depth::Eight);
    out.send_planes_gpu_only(frame(), plain.clone()).unwrap();
    let got = std::mem::take(&mut *came.lock().unwrap());
    assert_eq!(got.len(), 2);
    assert!(
        got.iter()
            .all(|(_, g)| Arc::ptr_eq(&g.buffer, &plain.buffer))
    );
}

/// A 64 × 36 picture of ready planes, its luma `v`.
fn ready(v: u8) -> PlanarFrame {
    let plane = |w: usize, v: u8| Plane {
        width: w,
        height: 36,
        data: vec![v; w * 36],
    };
    PlanarFrame {
        layout: Fourcc::Shq2,
        width: 64,
        height: 36,
        planes: Arc::new(vec![plane(64, v), plane(32, 128), plane(32, 128)]),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    }
}

fn output(name: &str) -> (Publisher, Output) {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new(name)).unwrap();
    (publisher, out)
}

/// A receiver over the network of `out`.
fn network_receiver(out: &Output) -> Input {
    Input::open(InputConfig {
        machine: false,
        ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
    })
    .unwrap()
}

/// A source that makes no picture while nothing takes them: a receiver that comes counts
/// before it has had one, and has its first within a second of asking (told by what counts
/// only those that had one, it would stay black).
#[test]
fn a_resting_source_has_a_picture_for_a_receiver_that_comes() {
    let (_publisher, out) = output("Resting");
    let recording = Arc::new(AtomicBool::new(false));
    let r = recording.clone();
    let tap = out.tap_while(move || r.load(Ordering::Relaxed), |_| {});
    assert!(!out.pictures_taken(), "a tap that wants none");
    recording.store(true, Ordering::Relaxed);
    assert!(out.pictures_taken(), "a tap that wants some");
    drop(tap);
    assert!(!out.pictures_taken());

    // The first of a size always goes, the next ones not.
    assert!(!out.picture_rests(64, 36));
    out.send_planes(ready(50)).unwrap();
    for _ in 0..10 {
        assert!(out.picture_rests(64, 36));
    }
    assert!(!out.picture_rests(128, 72), "another size");
    assert_eq!(out.stats().rested, 10);

    // From here on nothing is sent but what `pictures_taken` asks for.
    let input = network_receiver(&out);
    let (end, mut asked) = (Instant::now() + Duration::from_secs(15), None);
    'pictures: loop {
        assert!(Instant::now() < end, "no picture came");
        if out.pictures_taken() {
            asked.get_or_insert_with(Instant::now);
            out.send_planes(ready(200)).unwrap();
        }
        while let Some(ev) = input.recv(Duration::from_millis(20)) {
            if matches!(ev, InputEvent::Video(_)) {
                break 'pictures;
            }
        }
    }
    let waited = asked.expect("sent only when asked").elapsed();
    assert!(waited < Duration::from_secs(1), "{waited:?}");
}

/// The same planes sent again (a still picture) are encoded once, however often they go; a
/// changed picture is encoded and shown.
#[test]
fn a_still_picture_of_ready_planes_is_encoded_once() {
    let (_publisher, out) = output("Still");
    let input = network_receiver(&out);
    let shown = |v: u8, still: &PlanarFrame| {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(Instant::now() < end, "never shown");
            out.send_planes(still.clone()).unwrap();
            while let Some(ev) = input.recv(Duration::from_millis(20)) {
                if let InputEvent::Video(f) = ev
                    && f.picture.planes[0].data[0].abs_diff(v) < 8
                {
                    return;
                }
            }
        }
    };
    let still = ready(60);
    shown(60, &still);
    let before = out.stats().shq_encodes;
    for _ in 0..30 {
        out.send_planes(still.clone()).unwrap();
        while input.recv(Duration::from_millis(10)).is_some() {}
    }
    // (One or two more for a quality that moved meanwhile.)
    let again = out.stats().shq_encodes - before;
    assert!(
        again <= 3,
        "{again} encodes of a still picture sent 30 times"
    );
    shown(190, &ready(190));
}
