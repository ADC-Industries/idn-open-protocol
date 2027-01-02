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
        gpu_depth: Depth::Eight,
        gpu_only: false,
    }
}

/// A picture's header says when its GPU slot has 16 bits a sample; for one of 8 bits, or
/// not on the GPU at all, the flags are what they were without that.
#[test]
fn a_slot_says_when_the_gpus_planes_have_16_bits() {
    let ring = Ring::create(
        "idn-test-d",
        picture_bytes(&picture(1).planes, Some("<x/>")),
        PIC_SLOTS,
    )
    .unwrap();
    let there = Some((1, 9));
    for (seq, gpu, given, flags, read) in [
        (1, there, Depth::Eight, 0, Depth::Eight),
        (2, there, Depth::Sixteen, 8, Depth::Sixteen),
        (3, None, Depth::Sixteen, 0, Depth::Eight),
    ] {
        let mut p = picture(seq);
        (p.gpu, p.gpu_depth) = (gpu, given);
        let h = pic_header(&p.parts()).unwrap();
        let said = u32::from_le_bytes(h[PIC_FLAGS..PIC_FLAGS + 4].try_into().unwrap());
        assert_eq!(said, flags, "{gpu:?} {given:?}");
        assert!(put_picture(&ring, seq, &p.parts()));
        let got = get_picture(&ring, seq, false).unwrap();
        assert_eq!((got.gpu, got.gpu_depth), (gpu, read));
        assert_eq!(got.planes, p.planes, "the samples here stay 8 bits");
    }
}

/// 16 bits a sample in the GPU slots only where the source offers them and the receiver
/// wants them; a peer that doesn't say so, or says something else, has 8.
#[test]
fn sixteen_bits_on_the_gpu_need_both_ends() {
    let e = |xml: &str| crate::control::parse_element(xml).unwrap();
    let deep = e(r#"<x_idn_machine gen="1" gpu="ab" gpu_bits="16"/>"#);
    assert_eq!(gpu_depth(&deep), Depth::Sixteen);
    let sixteen = r#" gpu="1" gpu_bits="16""#;
    let eight = r#" gpu="1""#;
    assert_eq!(gpu_answer(&deep, true, true), sixteen);
    assert_eq!(gpu_answer(&deep, true, false), eight, "not wanted");
    assert_eq!(gpu_answer(&deep, false, true), "", "the slots not opened");
    for other in [
        r#"<x_idn_machine gen="1" gpu="ab"/>"#,
        r#"<x_idn_machine gen="1" gpu="ab" gpu_bits="8"/>"#,
        r#"<x_idn_machine gen="1" gpu="ab" gpu_bits=""/>"#,
        r#"<x_idn_machine gen="1" gpu="ab" gpu_bits="lots"/>"#,
        r#"<x_idn_machine gen="1" gpu_bits="16"/>"#,
    ] {
        assert_eq!(gpu_depth(&e(other)), Depth::Eight, "{other}");
        assert_eq!(gpu_answer(&e(other), true, true), eight, "{other}");
    }
    // The answer as the source reads it.
    let answer = |words: &str| e(&format!(r#"<x_idn_machine_ok gen="1"{words}/>"#));
    assert_eq!(gpu_depth(&answer(sixteen)), Depth::Sixteen);
    assert_eq!(gpu_depth(&answer(eight)), Depth::Eight);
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

/// With 16-bit planes in memory too, an input that wants 16 bits takes a picture from the
/// GPU ring when it has them there, else from memory.
#[cfg(feature = "gpu")]
#[test]
fn sixteen_bits_are_taken_from_where_they_are() {
    let mut p = picture(1);
    let deep = |p: &Plane| Plane16 {
        width: p.width,
        height: p.height,
        data: p.data.iter().map(|&v| u16::from(v) << 8).collect(),
    };
    let planes: Vec<Plane16> = p.planes.iter().map(deep).collect();
    let need = picture_bytes(&p.planes, Some("<x/>")) + precise_bytes(&planes);
    let ring = Ring::create("idn-test-d", need, PIC_SLOTS).unwrap();
    p.precise = Some(planes);
    p.gpu = Some((2, 41));
    for (seq, depth) in [(1, Depth::Eight), (2, Depth::Sixteen)] {
        p.gpu_depth = depth;
        assert!(put_picture(&ring, seq, &p.parts()));
        assert!(get_picture(&ring, seq, true).unwrap().precise.is_some());
        let there = |precise| {
            let sh = get_picture_in_gpu_ring(&ring, seq, precise)?;
            assert!(sh.precise.is_none());
            Some(sh.gpu_depth)
        };
        assert_eq!(there(false), Some(depth));
        assert_eq!(there(true), Some(depth).filter(|d| *d == Depth::Sixteen));
    }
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
    let w = Ring::create(
        "idn-test-a",
        sound_bytes(&ch, Some("<t/>"), false),
        AUDIO_SLOTS,
    )
    .unwrap();
    let r = Ring::open(w.name(), w.slot_bytes(), AUDIO_SLOTS, w.region.namespace()).unwrap();
    let c = Control::create().unwrap();
    let watcher = Control::open(c.name(), c.region.namespace()).unwrap();
    let t = std::thread::spawn(move || watcher.wait((0, 0), Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(50));
    assert!(put_sound(&w, 1, 48000, 10, 20, &ch, Some("<t/>"), None));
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
        None,
        None
    ));
}

/// A block's account goes round the ring with it, with metadata or without; bytes there
/// that are no account are none, and the block is taken all the same.
#[test]
fn a_blocks_account_goes_round_the_ring() {
    use idn_sound::time::Clock;
    let ch = vec![vec![0.25f32; 96], vec![-0.5; 96]];
    let need = sound_bytes(&ch, Some("<t/>"), true);
    let ring = Ring::create("idn-test-n", need, AUDIO_SLOTS).unwrap();
    let account = Account::taken(96_000, 48_000, Clock::Site(7)).after(1_333_333);
    let mut seq = 0;
    for metadata in [None, Some("<t/>")] {
        for account in [None, Some(account)] {
            seq += 1;
            assert!(put_sound(
                &ring,
                seq,
                48000,
                10,
                20,
                &ch,
                metadata,
                account.as_ref()
            ));
            let got = get_sound(&ring, seq).unwrap();
            assert_eq!(got.account, account);
            assert_eq!(got.metadata.as_deref(), metadata);
            assert_eq!(got.channels, ch);
        }
    }
    // The last block again, its last bytes (the account) of a clock not known here.
    let slot = seq as usize % AUDIO_SLOTS;
    let mut b = slot_bytes_of(&ring, slot, 16 + need);
    b[16 + need - ACCOUNT_BYTES + 16] = 9;
    assert!(ring.write(seq + 1, &[&b[16..]]));
    let got = get_sound(&ring, seq + 1).unwrap();
    assert_eq!((got.account, got.channels), (None, ch));
}

/// The bytes of slot `slot` of `ring`, `n` of them.
fn slot_bytes_of(ring: &Ring, slot: usize, n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    assert!(ring.region.read(slot * ring.slot_bytes(), &mut b));
    b
}

/// §E.26, §E.27: a picture's slot, byte by byte. The two programs may be of different
/// releases: a field moved, or another number of slots, would show wrong pictures or none.
#[test]
fn a_pictures_slot_has_the_spec_s_layout() {
    assert_eq!(PIC_SLOTS, 4);
    let mut p = picture(7);
    p.frame_rate = (30000, 1001);
    p.timecode = 0x0102_0304_0506_0708;
    p.timestamp = 0x1112_1314_1516_1718;
    p.high_precision = true;
    p.gpu = Some((2, 0x2122_2324_2526_2728));
    let need = picture_bytes(&p.planes, Some("<x/>"));
    let ring = Ring::create("idn-test-l", need, 4).unwrap();
    // The fifth of four slots: the second again.
    assert!(put_picture(&ring, 5, &p.parts()));
    #[rustfmt::skip]
    let mut want = vec![
        10, 0, 0, 0, 0, 0, 0, 0, // the stamp: twice the picture's number
        0x74, 0x12, 0, 0, 0, 0, 0, 0, // the bytes used: 112 + 64x36 + 2 of 32x36 + 4
        b'S', b'H', b'Q', b'2',
        64, 0, 0, 0, 36, 0, 0, 0, // 4: size
        0x30, 0x75, 0, 0, 0xe9, 0x03, 0, 0, // 12: frame rate
        3, 0, 0, 0, // 20: planes
        4, 0, 0, 0, // 24: metadata's length
        8, 7, 6, 5, 4, 3, 2, 1, // 28: timecode
        0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // 36: timestamp
        64, 0, 0, 0, 36, 0, 0, 0, // 44: each plane's size
        32, 0, 0, 0, 36, 0, 0, 0,
        32, 0, 0, 0, 36, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
        3, 0, 0, 0, // 76: the GPU slot plus one
        0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // 80: its number there
        2, 0, 0, 0, // 88: flags: more than 8 bits a sample
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // to 112
    ];
    assert_eq!(want.len(), 16 + 112);
    want.extend_from_slice(&[7; 64 * 36]);
    want.extend_from_slice(&[128; 32 * 36]);
    want.extend_from_slice(&[129; 32 * 36]);
    want.extend_from_slice(b"<x/>");
    assert_eq!(slot_bytes_of(&ring, 1, want.len()), want);
    // Those bytes, written by another program, are that picture.
    let other = Ring::create("idn-test-l", need, 4).unwrap();
    assert!(other.write(5, &[&want[16..]]));
    assert_eq!(get_picture(&other, 5, false), Some(p.clone()));
    // The flags: 1, on the GPU only (no samples: the metadata follows the header).
    p.gpu_only = true;
    assert!(put_picture(&ring, 6, &p.parts()));
    let b = slot_bytes_of(&ring, 2, 16 + 112 + 4);
    assert_eq!(b[8..16], [116, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(b[16 + 88..16 + 92], [3, 0, 0, 0]);
    assert_eq!(&b[16 + 112..], b"<x/>");
    // 4: the 16-bit planes after the metadata.
    p.gpu = None;
    p.gpu_only = false;
    let sixteen = |p: &Plane, v: u16| Plane16 {
        width: p.width,
        height: p.height,
        data: vec![v; p.data.len()],
    };
    p.precise = Some(vec![
        sixteen(&p.planes[0], 0x0102),
        sixteen(&p.planes[1], 0x0304),
        sixteen(&p.planes[2], 0x0506),
    ]);
    let ring = Ring::create("idn-test-l", 3 * need, 4).unwrap();
    assert!(put_picture(&ring, 4, &p.parts()));
    let samples = 64 * 36 + 2 * 32 * 36;
    let b = slot_bytes_of(&ring, 0, 16 + 112 + samples + 4 + 2 * samples);
    assert_eq!(b[16 + 76..16 + 80], [0; 4], "in no GPU ring");
    assert_eq!(b[16 + 88..16 + 92], [6, 0, 0, 0]);
    let after = &b[16 + 112 + samples + 4..];
    assert_eq!(after[..2], 0x0102u16.to_ne_bytes());
    assert_eq!(after[2 * 64 * 36..][..2], 0x0304u16.to_ne_bytes());
    assert_eq!(after[2 * samples - 2..], 0x0506u16.to_ne_bytes());
}

/// §E.27: the GPU slots' stamps in the control page, from byte 64, 8 bytes each.
#[test]
fn the_gpu_stamps_are_from_byte_64_of_the_control_page() {
    let c = Control::create().unwrap();
    for slot in 0..3u64 {
        c.gpu_stamp(slot as usize)
            .unwrap()
            .store(0x40 + slot, Ordering::Release);
    }
    let mut b = [0u8; 24];
    assert!(c.region.read(64, &mut b));
    let mut want = [0u8; 24];
    (want[0], want[8], want[16]) = (0x40, 0x41, 0x42);
    assert_eq!(b, want);
}

/// §E.26: a block of sound's slot, byte by byte.
#[test]
fn a_sounds_slot_has_the_spec_s_layout() {
    assert_eq!(AUDIO_SLOTS, 64);
    let ring = Ring::create("idn-test-m", 1024, 64).unwrap();
    let sound = Sound {
        sample_rate: 48000,
        timecode: 0x0102_0304_0506_0708,
        timestamp: 0x1112_1314_1516_1718,
        channels: vec![vec![1.0, -2.0], vec![0.5, 0.0]],
        metadata: Some("<s/>".into()),
        account: None,
    };
    let put = |ring: &Ring, seq| {
        put_sound(
            ring,
            seq,
            sound.sample_rate,
            sound.timecode,
            sound.timestamp,
            &sound.channels,
            sound.metadata.as_deref(),
            sound.account.as_ref(),
        )
    };
    assert!(put(&ring, 65));
    #[rustfmt::skip]
    let mut want = vec![
        130, 0, 0, 0, 0, 0, 0, 0, // the stamp: twice the block's number
        52, 0, 0, 0, 0, 0, 0, 0, // the bytes used: 32 + 4 floats + 4
        0x80, 0xbb, 0, 0, // 0: sample rate
        2, 0, 0, 0, // 4: channels
        2, 0, 0, 0, // 8: samples a channel
        4, 0, 0, 0, // 12: metadata's length
        8, 7, 6, 5, 4, 3, 2, 1, // 16: timecode
        0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // 24: timestamp
    ];
    // One channel after another, floats in the machine's own order.
    for x in [1.0f32, -2.0, 0.5, 0.0] {
        want.extend_from_slice(&x.to_ne_bytes());
    }
    want.extend_from_slice(b"<s/>");
    assert_eq!(slot_bytes_of(&ring, 1, want.len()), want);
    let other = Ring::create("idn-test-m", 1024, 64).unwrap();
    assert!(other.write(65, &[&want[16..]]));
    assert_eq!(get_sound(&other, 65), Some(sound));
}

/// The slots of a sound ring, by the blocks' length: half a second of them, within limits.
#[test]
fn a_sound_ring_has_slots_by_time() {
    for (samples, rate, slots) in [
        (32, 48_000, 1024),
        (64, 48_000, 512),
        (96, 48_000, 256),
        (240, 48_000, 128),
        (375, 48_000, 64),
        (1_602, 48_000, 64),
        (32, 96_000, MAX_SLOTS), // (341 ms: no ring has more)
        (0, 48_000, MAX_SLOTS),
        (480, 0, AUDIO_SLOTS),
    ] {
        assert_eq!(sound_slots(samples, rate), slots, "{samples} at {rate}");
        let held = slots as u64 * samples as u64 * 1000;
        assert!(slots == MAX_SLOTS || held >= 500 * u64::from(rate));
    }
    // In memory, by the channels too: no more than a ring may take, with fewer slots then.
    for (channels, samples, rate, want) in [
        (2, 32, 48_000, Some((4096, 1024))),
        (64, 32, 48_000, Some((12_288, 1024))),
        (128, 32, 48_000, Some((20_480, 819))),  // (546 ms)
        (256, 32, 48_000, Some((40_960, 409))),  // (273 ms)
        (256, 480, 48_000, Some((557_056, 30))), // (300 ms)
        (2, 1_602, 48_000, Some((16_384, 64))),
        (256, 7_000, 48_000, Some((8_065_024, 2))),
        (256, 8_000, 48_000, None),
    ] {
        let need = AUDIO_HEAD + channels * samples * 4;
        let got = sound_ring(need, samples, rate);
        assert_eq!(got, want, "{channels} channels, {samples} samples");
        assert!(got.is_none_or(|(bytes, slots)| bytes * slots <= MAX_SOUND_RING));
    }
    let ring = Ring::create("idn-test-t", 64, MAX_SLOTS).unwrap();
    let open = |slots| {
        Ring::open(
            ring.name(),
            ring.slot_bytes(),
            slots,
            ring.region.namespace(),
        )
    };
    assert_eq!(open(MAX_SLOTS).unwrap().slots(), MAX_SLOTS);
    assert!(open(MAX_SLOTS + 1).is_err() && open(0).is_err());
}

/// An item written over while it is copied out is dropped: the copy may be a mix of two.
#[test]
fn an_item_written_over_while_it_is_copied_is_dropped() {
    let ring = Ring::create("idn-test-o", 1024, 4).unwrap();
    assert!(ring.write(3, &[b"old"]));
    let undisturbed = ring.read(3, |_, _, used| Some(used));
    assert_eq!(undisturbed, Some(3));
    let copied = ring.read(3, |_, _, _| {
        assert!(ring.write(7, &[b"new"]));
        Some(())
    });
    assert_eq!(copied, None, "written over whole");
    // Still being written as the copy ends.
    let copied = ring.read(7, |_, _, _| {
        assert!(!ring.write_with(11, 3, |_| false));
        Some(())
    });
    assert_eq!(copied, None, "being written over");
}

/// A ring is another program's memory: a block whose header says what can't be is refused,
/// not read past its slot, nor handed on.
#[test]
fn a_block_of_sound_with_a_false_header_is_refused() {
    let ring = Ring::create("idn-test-h", 1024, 4).unwrap();
    // (Sample rate, channels, samples, metadata's length), before 16 bytes.
    let got = |fields: [u32; 4]| {
        let mut b: Vec<u8> = fields.iter().flat_map(|v| v.to_le_bytes()).collect();
        b.extend_from_slice(&[0; 16 + 16]);
        assert!(ring.write(1, &[&b]));
        get_sound(&ring, 1)
    };
    let good = got([48000, 2, 1, 8]).expect("a good one");
    assert_eq!((good.channels.len(), good.channels[0].len()), (2, 1));
    for fields in [
        [48000, 0, 1, 0],
        [48000, 257, 0, 0],
        [48000, 2, 3, 0],
        [48000, 256, u32::MAX, 0],
        [48000, 2, 1, 9],
        [48000, 2, 1, u32::MAX],
        [1, 2, 1, 8],
        [0, 2, 1, 8],
        [384_001, 2, 1, 8],
    ] {
        assert_eq!(got(fields), None, "{fields:?}");
    }
}
