use super::*;

/// The offer names the namespace the rings are in on Windows (none elsewhere), and
/// the rings open from it, to write as well.
#[test]
fn an_offer_says_where_its_rings_are() {
    let control = Control::create().unwrap();
    let x = offer_xml(1, &control, None, None, "");
    let e = crate::control::parse_element(&x).unwrap();
    let ns = e.attr("ns").and_then(Namespace::parse);
    assert_eq!(ns, control.region.namespace(), "{x}");
    assert_eq!(ns.is_some(), cfg!(windows));
    let other = Control::open(control.name(), ns).unwrap();
    other.publish(true, 5);
    assert_eq!(control.heads(), (0, 5), "written from the receiver's side");
}

#[test]
fn idle_step_starts_short_and_backs_off_to_4_ms() {
    let ms = Duration::from_millis;
    assert_eq!(idle_step(Duration::ZERO), ms(1));
    assert_eq!(idle_step(ms(49)), ms(1));
    assert_eq!(idle_step(ms(100)), ms(2));
    assert_eq!(idle_step(ms(250)), ms(4));
    assert_eq!(idle_step(Duration::from_secs(5)), ms(4));
    let mut last = Duration::ZERO;
    for i in 0..200 {
        let step = idle_step(ms(i));
        assert!(step >= last, "never shorter while nothing changes");
        last = step;
    }
}

fn picture(seq: u64) -> Shared {
    Shared {
        fourcc: Fourcc::Shq2,
        width: 64,
        height: 36,
        frame_rate: (30, 1),
        timecode: seq as i64 * 333_333,
        timestamp: 17_000_000_000_000_000 + seq as i64,
        planes: vec![
            Plane {
                width: 64,
                height: 36,
                data: vec![seq as u8; 64 * 36],
            },
            Plane {
                width: 32,
                height: 36,
                data: vec![128; 32 * 36],
            },
            Plane {
                width: 32,
                height: 36,
                data: vec![129; 32 * 36],
            },
        ],
        precise: None,
        high_precision: false,
        metadata: Some("<x/>".into()),
        gpu: None,
        gpu_only: false,
    }
}

/// Planes the GPU copies out of imported memory itself (what a ring imported with
/// `import_host` gives, S2): tried with anonymous memory, which every driver imports.
#[cfg(all(feature = "gpu", target_os = "linux"))]
#[test]
fn planes_copied_by_the_gpu_out_of_imported_memory() {
    let Some(hand) = crate::gpu::open_device("test", true) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let n = 1 << 20;
    // SAFETY: an anonymous mapping, unmapped after the buffer and its copies are gone.
    let mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            n,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    } as *mut u8;
    assert!(!mem.is_null());
    let (w, h) = (64usize, 36usize);
    let planes = picture(3).planes;
    let mut at = 4096usize;
    let mut from = Vec::new();
    for p in &planes {
        // SAFETY: within the mapping.
        unsafe { std::ptr::copy_nonoverlapping(p.data.as_ptr(), mem.add(at), p.data.len()) };
        from.push(crate::gpu::PlaneAt {
            offset: at as u64,
            row_bytes: p.width as u32,
            width: p.width as u32,
            height: p.height as u32,
        });
        at += p.data.len();
    }
    let _ = (w, h);
    // SAFETY: `host` is dropped (and its copy waited for) before the mapping goes.
    match unsafe { crate::gpu::import_host(&hand.device, mem, n) } {
        Ok(Some(host)) => {
            let mut up = crate::gpu::Uploads::new(&hand);
            let g = up.copy_host(&host, &from).expect("copied");
            let back = g.read_planes(&hand).unwrap();
            for (b, p) in back.iter().zip(&planes) {
                assert_eq!(b, &p.data);
            }
        }
        other => idn_common::testing::skip(
            "gpu-feature",
            format!("this GPU can't import memory ({other:?})"),
        ),
    }
    // SAFETY: as above.
    unsafe { libc::munmap(mem as *mut _, n) };
}

/// Written by a filler straight into the slot (a GPU's mapped read-back): read as a
/// picture put from memory is.
#[test]
fn a_picture_filled_in_place_reads_as_one_put() {
    let ring = Ring::create(
        "idn-test-f",
        picture_bytes(&picture(1).planes, Some("<x/>")),
        PIC_SLOTS,
    )
    .unwrap();
    let want = picture(9);
    let mut sizes = want.clone();
    sizes.planes.iter_mut().for_each(|p| p.data.clear());
    let ok = put_picture_filled(&ring, 9, &sizes.parts(), |planes| {
        for (dst, src) in planes.iter_mut().zip(&want.planes) {
            dst.copy_from_slice(&src.data);
        }
        true
    });
    assert!(ok);
    assert_eq!(get_picture(&ring, 9, false), Some(want));
    // A filler that couldn't: not written.
    assert!(!put_picture_filled(&ring, 10, &sizes.parts(), |_| false));
}

/// Straight from the ring to the GPU (for an input that draws there), its rows where
/// the slot layout has them; so does one in the source's GPU ring too, but not one there
/// only.
#[cfg(feature = "gpu")]
#[test]
fn a_picture_goes_from_the_ring_to_the_gpu() {
    let Some(hand) = crate::gpu::open_device("test", true) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let ring = Ring::create(
        "idn-test-u",
        picture_bytes(&picture(1).planes, Some("<x/>")),
        PIC_SLOTS,
    )
    .unwrap();
    let mut p = picture(5);
    for (i, b) in p.planes[0].data.iter_mut().enumerate() {
        *b = (i * 7 % 251) as u8;
    }
    assert!(put_picture(&ring, 5, &p.parts()));
    let mut up = crate::gpu::Uploads::new(&hand);
    let (got, g) = get_picture_gpu(&ring, 5, &mut up, None, false).unwrap();
    let g = g.expect("uploaded");
    assert!(got.planes.iter().all(|p| p.data.is_empty()));
    assert_eq!((got.planes[1].width, got.planes[1].height), (32, 36));
    assert_eq!(got.metadata.as_deref(), Some("<x/>"));
    assert!(g.planes[0].row_bytes as usize > 64);
    let back = g.read_planes(&hand).unwrap();
    for (b, want) in back.iter().zip(&p.planes) {
        assert_eq!(b, &want.data);
    }
    // More, through the staging buffers again (each mapped again after its copy).
    for seq in 10..18u64 {
        let mut q = picture(seq);
        q.planes[0]
            .data
            .iter_mut()
            .for_each(|b| *b = (seq * 9) as u8);
        assert!(put_picture(&ring, seq, &q.parts()));
        let (_, g) = get_picture_gpu(&ring, seq, &mut up, None, false).unwrap();
        let back = g.unwrap().read_planes(&hand).unwrap();
        assert_eq!(back[0], q.planes[0].data, "picture {seq}");
        assert_eq!(back[2], q.planes[2].data, "picture {seq}");
    }
    // The ring imported as a GPU buffer, where this GPU can: the GPU copies the planes
    // out of it (S2), the same samples.
    let (ptr, len) = ring.memory();
    // SAFETY: `host` is dropped before `ring` (declared after it).
    // (AMD's driver refuses shared memory, a sealed memfd: an error, not tested.)
    let host = unsafe { crate::gpu::import_host(&hand.device, ptr, len) }.unwrap_or_else(|e| {
        eprintln!("shared memory not imported ({e})");
        None
    });
    match &host {
        Some(host) => {
            let mut q = picture(20);
            q.planes[0]
                .data
                .iter_mut()
                .enumerate()
                .for_each(|(i, b)| *b = (i % 199) as u8);
            assert!(put_picture(&ring, 20, &q.parts()));
            let (got, g) = get_picture_gpu(&ring, 20, &mut up, Some(host), false).unwrap();
            assert!(got.planes.iter().all(|p| p.data.is_empty()));
            let back = g.unwrap().read_planes(&hand).unwrap();
            for (b, want) in back.iter().zip(&q.planes) {
                assert_eq!(b, &want.data, "through the imported ring");
            }
        }
        None => idn_common::testing::skip("gpu-feature", "this GPU can't read shared memory"),
    }
    drop(host);
    // Gone from its slot: none.
    assert!(get_picture_gpu(&ring, 5 + PIC_SLOTS as u64, &mut up, None, false).is_none());
    // In the source's GPU ring too: its samples uploaded from here all the same.
    p.gpu = Some((0, 1));
    assert!(put_picture(&ring, 6, &p.parts()));
    let (got, g) = get_picture_gpu(&ring, 6, &mut up, None, false).unwrap();
    assert_eq!(got.gpu, p.gpu);
    assert!(got.planes.iter().all(|p| p.data.is_empty()));
    let back = g.expect("uploaded").read_planes(&hand).unwrap();
    for (b, want) in back.iter().zip(&p.planes) {
        assert_eq!(b, &want.data);
    }
    // There only: no samples to upload.
    p.gpu_only = true;
    assert!(put_picture(&ring, 7, &p.parts()));
    let (got, g) = get_picture_gpu(&ring, 7, &mut up, None, false).unwrap();
    assert!(g.is_none() && got.gpu_only);
}

/// What an input needs to take a picture from the source's GPU ring: all but its samples,
/// the same as with them; nothing for a picture that isn't there or is gone.
#[cfg(feature = "gpu")]
#[test]
fn a_picture_in_the_gpu_ring_is_told_without_its_samples() {
    let ring = Ring::create(
        "idn-test-r",
        picture_bytes(&picture(1).planes, Some("<x/>")),
        PIC_SLOTS,
    )
    .unwrap();
    let mut p = picture(1);
    assert!(put_picture(&ring, 1, &p.parts()));
    assert_eq!(get_picture_in_gpu_ring(&ring, 1, false), None);
    p.gpu = Some((2, 41));
    for (seq, gpu_only) in [(2, false), (3, true)] {
        p.gpu_only = gpu_only;
        assert!(put_picture(&ring, seq, &p.parts()));
        let mut want = get_picture(&ring, seq, false).unwrap();
        want.planes.iter_mut().for_each(|p| p.data.clear());
        assert_eq!(want.metadata.as_deref(), Some("<x/>"));
        assert_eq!(get_picture_in_gpu_ring(&ring, seq, false), Some(want));
    }
    assert_eq!(
        get_picture_in_gpu_ring(&ring, 2 + PIC_SLOTS as u64, false),
        None
    );
}

#[test]
fn a_picture_on_the_gpu_only_keeps_its_sizes_not_its_samples() {
    let control = Control::create().unwrap();
    let ring = Ring::create(
        "idn-test-g",
        picture_bytes(&picture(1).planes, Some("<x/>")),
        PIC_SLOTS,
    )
    .unwrap();
    let mut p = picture(7);
    p.gpu = Some((2, 41));
    p.gpu_only = true;
    assert!(put_picture(&ring, 7, &p.parts()));
    let got = get_picture(&ring, 7, false).unwrap();
    assert_eq!(got.gpu, Some((2, 41)));
    assert!(got.gpu_only);
    assert_eq!(got.planes.len(), 3);
    assert_eq!((got.planes[1].width, got.planes[1].height), (32, 36));
    assert!(got.planes.iter().all(|p| p.data.is_empty()));
    assert_eq!(got.metadata.as_deref(), Some("<x/>"));
    // In both: the samples too.
    p.gpu_only = false;
    assert!(put_picture(&ring, 8, &p.parts()));
    let got = get_picture(&ring, 8, false).unwrap();
    assert_eq!((got.gpu, got.gpu_only), (Some((2, 41)), false));
    assert_eq!(got.planes[0].data, picture(7).planes[0].data);
    // The GPU slots' stamps are in the control page.
    control.gpu_stamp(2).unwrap().store(82, Ordering::Release);
    assert_eq!(control.gpu_stamp(2).unwrap().load(Ordering::Acquire), 82);
    assert!(control.gpu_stamp(GPU_STAMPS).is_none());
}

#[test]
fn a_picture_whose_planes_dont_match_its_fourcc_is_refused() {
    let need = picture_bytes(&picture(0).planes, Some("<x/>"));
    let w = Ring::create("idn-test-q", need, PIC_SLOTS).unwrap();
    // SHQ2 with full-width chroma (4:4:4 sizes).
    let mut wide = picture(1);
    for p in &mut wide.planes[1..] {
        p.width = 64;
        p.height = 18;
    }
    assert!(put_picture(&w, 1, &wide.parts()));
    assert_eq!(get_picture(&w, 1, false), None);
    // SHQ2 with its chroma planes missing.
    let mut short = picture(2);
    short.planes.truncate(1);
    assert!(put_picture(&w, 2, &short.parts()));
    assert_eq!(get_picture(&w, 2, false), None);
    // SHQ7 without its alpha plane.
    let mut alpha = picture(3);
    alpha.fourcc = Fourcc::Shq7;
    assert!(put_picture(&w, 3, &alpha.parts()));
    assert_eq!(get_picture(&w, 3, false), None);
    // As its fourcc says: read.
    assert!(put_picture(&w, 4, &picture(4).parts()));
    assert_eq!(get_picture(&w, 4, false), Some(picture(4)));
}

/// A picture above 8 bits: its 16-bit planes go beside the 8-bit ones, and come out only
/// for a reader that asks for them; either is told that the source has them.
#[test]
fn sixteen_bit_planes_come_out_for_a_reader_that_asks() {
    let mut p = picture(1);
    let sixteen: Vec<Plane16> = p
        .planes
        .iter()
        .enumerate()
        .map(|(k, p)| Plane16 {
            width: p.width,
            height: p.height,
            data: (0..p.data.len()).map(|i| (k * 20_000 + i) as u16).collect(),
        })
        .collect();
    p.precise = Some(sixteen.clone());
    p.high_precision = true;
    let need = picture_bytes(&p.planes, Some("<x/>")) + precise_bytes(&sixteen);
    let ring = Ring::create("idn-test-h", need, PIC_SLOTS).unwrap();
    assert!(put_picture(&ring, 1, &p.parts()));
    assert_eq!(get_picture(&ring, 1, true), Some(p.clone()));
    let eight = Shared {
        precise: None,
        ..p.clone()
    };
    assert_eq!(get_picture(&ring, 1, false), Some(eight.clone()));
    // Only the 8-bit planes put in: said to be from more than 8 bits, with none here.
    assert!(put_picture(&ring, 2, &eight.parts()));
    assert_eq!(get_picture(&ring, 2, true), Some(eight.clone()));
    // Of other sizes than the 8-bit ones: left out.
    p.precise.as_mut().unwrap()[1].width = 16;
    assert!(put_picture(&ring, 3, &p.parts()));
    assert_eq!(get_picture(&ring, 3, true), Some(eight));
}

#[test]
fn pictures_go_round_the_ring_and_old_ones_are_gone() {
    let need = picture_bytes(&picture(0).planes, Some("<x/>"));
    let w = Ring::create("idn-test-p", need, PIC_SLOTS).unwrap();
    let r = Ring::open(w.name(), w.slot_bytes(), PIC_SLOTS, w.region.namespace()).unwrap();
    for seq in 1..=6u64 {
        assert!(put_picture(&w, seq, &picture(seq).parts()));
        assert_eq!(get_picture(&r, seq, false), Some(picture(seq)));
    }
    // Six written into four slots: 1 and 2 are written over.
    assert_eq!(get_picture(&r, 2, false), None);
    assert_eq!(get_picture(&r, 3, false), Some(picture(3)));
    // Too big for its slot: refused, nothing written.
    let mut big = picture(7);
    big.planes[0].data = vec![0; w.slot_bytes()];
    big.planes[0].height = w.slot_bytes() / 64;
    assert!(!put_picture(&w, 7, &big.parts()));
    assert_eq!(get_picture(&r, 7, false), None);
    assert!(is_this_machine("127.0.0.1".parse().unwrap()));
    assert!(!is_this_machine("203.0.113.9".parse().unwrap()));
}

#[test]
fn sound_goes_round_its_ring_and_the_bell_wakes_a_watcher() {
    let ch = vec![vec![0.25f32; 96], vec![-0.5; 96]];
    let w = Ring::create("idn-test-a", sound_bytes(&ch, Some("<t/>")), AUDIO_SLOTS).unwrap();
    let r = Ring::open(w.name(), w.slot_bytes(), AUDIO_SLOTS, w.region.namespace()).unwrap();
    let c = Control::create().unwrap();
    let watcher = Control::open(c.name(), c.region.namespace()).unwrap();
    let t = std::thread::spawn(move || watcher.wait((0, 0), Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(50));
    assert!(put_sound(&w, 1, 48000, 10, 20, &ch, Some("<t/>")));
    c.publish(true, 1);
    assert_eq!(t.join().unwrap(), (0, 1), "woken with the new block");
    let got = get_sound(&r, 1).unwrap();
    assert_eq!(got.channels, ch);
    assert_eq!(
        (got.sample_rate, got.timecode, got.timestamp),
        (48000, 10, 20)
    );
    assert_eq!(got.metadata.as_deref(), Some("<t/>"));
    assert!(!put_sound(
        &w,
        2,
        48000,
        0,
        0,
        &[vec![0.0; 3], vec![0.0; 4]],
        None
    ));
}
