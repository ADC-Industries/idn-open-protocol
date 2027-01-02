//! Tests of inputs: configuration, the event queue, fields, limits and the inbox.

use super::session::{DecColor, Source};
use super::*;

/// What is kept of the session and of its source, by its fields' own names in these tests.
impl std::ops::Deref for Worker {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.session
    }
}

impl std::ops::DerefMut for Worker {
    fn deref_mut(&mut self) -> &mut Session {
        &mut self.session
    }
}

impl std::ops::Deref for Session {
    type Target = Source;

    fn deref(&self) -> &Source {
        &self.source
    }
}

impl std::ops::DerefMut for Session {
    fn deref_mut(&mut self) -> &mut Source {
        &mut self.source
    }
}

#[test]
fn lossless_by_default_but_not_for_previews() {
    let c = InputConfig::new("HOST (Desk)");
    assert!(c.lossless_audio && c.wants_lossless());
    let tile = InputConfig {
        low_bandwidth: true,
        ..InputConfig::new("HOST (Desk)")
    };
    assert!(!tile.wants_lossless());
    let thumb = InputConfig {
        picture_every: Some(60),
        ..InputConfig::new("HOST (Desk)")
    };
    assert!(!thumb.wants_lossless());
    let off = InputConfig {
        lossless_audio: false,
        ..InputConfig::new("HOST (Desk)")
    };
    assert!(!off.wants_lossless());
}

fn hx(keyframe: bool, pts: i64) -> InputEvent {
    InputEvent::Compressed(CompressedVideo {
        header: VideoHeader {
            fourcc: *b"H264",
            width: 16,
            height: 16,
            frame_rate_n: 30,
            frame_rate_d: 1,
            aspect_ratio: 1.0,
            field_id: 0,
            stream: 1,
            timecode: pts,
            timestamp: 0,
            metadata: None,
        },
        codec: Codec::H264,
        keyframe,
        data: Vec::new(),
        extra: Vec::new(),
        pts,
        dts: pts,
        received: Instant::now(),
        present_at: None,
        present_site_us: None,
    })
}

#[test]
fn dropping_an_hx_frame_never_leaves_a_broken_sequence() {
    let q = Queue {
        q: Mutex::default(),
        ready: Condvar::new(),
        cap: 3,
        wait: Duration::from_millis(250),
        sound_cap: Duration::from_millis(500),
        keep: false,
        stats: Default::default(),
        via: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        media_lost: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
        list: Mutex::default(),
        roads: Mutex::default(),
    };
    // Keyframe 0, then P-frames 1 and 2: the queue is full.
    for (k, n) in [(true, 0), (false, 1), (false, 2)] {
        q.push(hx(k, n));
    }
    // P-frame 3 overflows it: keyframe 0 goes, so 1 and 2 (and 3) can't be decoded.
    q.push(hx(false, 3));
    let frames =
        q.q.lock_ok()
            .iter()
            .filter(|e| matches!(e, InputEvent::Compressed(_)))
            .count();
    assert_eq!(frames, 0, "no orphaned P-frames are delivered");
    assert!(
        q.hx_broken.load(Ordering::Relaxed),
        "the worker waits for a keyframe"
    );
    assert_eq!(q.stats.lock_ok().dropped, 4);
    // The next keyframe is delivered.
    q.push(hx(true, 4));
    assert!(matches!(q.q.lock_ok().back(), Some(InputEvent::Compressed(c)) if c.keyframe));
}

#[test]
fn dropping_an_hx_frame_keeps_frames_from_a_queued_keyframe() {
    let q = Queue {
        q: Mutex::default(),
        ready: Condvar::new(),
        cap: 4,
        wait: Duration::from_millis(250),
        sound_cap: Duration::from_millis(500),
        keep: false,
        stats: Default::default(),
        via: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        media_lost: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
        list: Mutex::default(),
        roads: Mutex::default(),
    };
    for (k, n) in [(true, 0), (false, 1), (true, 2), (false, 3)] {
        q.push(hx(k, n));
    }
    // Keyframe 0 goes, and P-frame 1 with it; keyframe 2 and what follows it stay whole.
    q.push(hx(false, 4));
    let kept: Vec<(bool, i64)> =
        q.q.lock_ok()
            .iter()
            .filter_map(|e| match e {
                InputEvent::Compressed(c) => Some((c.keyframe, c.pts)),
                _ => None,
            })
            .collect();
    assert_eq!(kept, [(true, 2), (false, 3), (false, 4)]);
    assert!(!q.hx_broken.load(Ordering::Relaxed), "nothing to wait for");
    assert_eq!(q.stats.lock_ok().dropped, 2);
}

/// For a file (`keep_media`): no sound and no compressed frame is dropped however far the
/// application is behind; only decoded pictures, past the cap of them (lab: a file
/// writer on one CPU lost 18–165 blocks of sound in 10 minutes).
#[test]
fn a_queue_kept_for_a_file_drops_no_sound() {
    let block = |n: i64| {
        InputEvent::Audio(AudioIn::new(
            AudioHeader {
                fourcc: crate::media::FOURCC_IDF3,
                samples: 48,
                channels: 1,
                sample_rate: 48_000,
                timecode: n * 10_000,
                timestamp: 0,
                metadata: None,
                account: None,
            },
            vec![vec![0.0; 48]],
            "test",
            Instant::now(),
        ))
    };
    let picture = |n: i64| {
        InputEvent::Video(VideoIn {
            color: Default::default(),
            header: VideoHeader {
                fourcc: *b"SHQ2",
                width: 16,
                height: 16,
                frame_rate_n: 30,
                frame_rate_d: 1,
                aspect_ratio: 1.0,
                field_id: 0,
                stream: 1,
                timecode: n,
                timestamp: 0,
                metadata: None,
            },
            picture: Picture {
                fourcc: crate::shq::Fourcc::Shq2,
                width: 16,
                height: 16,
                format: crate::shq::Format::New,
                quality: 90,
                short_dc: false,
                high_precision: false,
                planes: Vec::new(),
                precise: None,
                coefficients: None,
            },
            rgba: None,
            rgb: ColorConfig::default(),
            via: "test",
            received: Instant::now(),
            ready: Instant::now(),
            decode_cpu: Duration::ZERO,
            decoder: "",
            #[cfg(feature = "gpu")]
            gpu: None,
            present_at: None,
            present_site_us: None,
        })
    };
    let make = |keep, sound_ms| Queue {
        q: Mutex::default(),
        ready: Condvar::new(),
        cap: 2,
        wait: Duration::from_millis(250),
        sound_cap: Duration::from_millis(sound_ms),
        keep,
        stats: Default::default(),
        via: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        media_lost: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
        list: Mutex::default(),
        roads: Mutex::default(),
    };
    let fill = |q: &Queue| {
        for n in 0..10 {
            q.push(block(n));
            q.push(picture(n));
        }
        q.push(hx(true, 0));
        q.push(hx(false, 1));
        q.push(hx(false, 2));
    };
    let kept = make(true, 0);
    fill(&kept);
    let (mut sound, mut pictures, mut frames) = (Vec::new(), Vec::new(), 0);
    for e in kept.q.lock_ok().iter() {
        match e {
            InputEvent::Audio(a) => sound.push(a.header.timecode / 10_000),
            InputEvent::Video(v) => pictures.push(v.header.timecode),
            InputEvent::Compressed(_) => frames += 1,
            _ => {}
        }
    }
    assert_eq!(
        sound,
        (0..10).collect::<Vec<i64>>(),
        "every block of sound, in order"
    );
    assert_eq!(pictures, [8, 9], "the newest pictures, up to the cap");
    assert_eq!(frames, 3);
    let st = kept.stats.lock_ok();
    assert_eq!((st.dropped, st.video_dropped), (8, 8));
    assert!(!kept.hx_broken.load(Ordering::Relaxed));
    drop(st);
    // Live (the default): the pictures past the cap of them, and the sound past its time
    // (blocks of 1 ms here), each apart: neither pushes the other out.
    let waiting = |q: &Queue| {
        let (mut sound, mut video) = (Vec::new(), 0);
        for e in q.q.lock_ok().iter() {
            match e {
                InputEvent::Audio(a) => sound.push(a.header.timecode / 10_000),
                InputEvent::Video(_) | InputEvent::Compressed(_) => video += 1,
                _ => {}
            }
        }
        (sound, video)
    };
    let live = make(false, 500);
    fill(&live);
    let (sound, video) = waiting(&live);
    assert_eq!(sound, (0..10).collect::<Vec<i64>>(), "within its time");
    assert!(video <= 2, "{video}");
    let st = live.stats.lock_ok().clone();
    assert_eq!(st.dropped, st.video_dropped, "no sound dropped");
    let short = make(false, 4);
    fill(&short);
    assert_eq!(waiting(&short).0, [6, 7, 8, 9], "the newest 4 ms");
    let st = short.stats.lock_ok().clone();
    assert_eq!(st.dropped - st.video_dropped, 6, "counted");
}

/// A burst of small blocks, as after a hold-up on the network, waits whole and in order
/// for a live program, far past the number of pictures that may wait; room is made again as
/// blocks are read; and a program that reads nothing keeps the newest sound only.
#[test]
fn a_burst_of_small_blocks_comes_whole_and_in_order() {
    // (32 samples at 48 kHz: 750 blocks are 500 ms.)
    let block = |n: i64| {
        InputEvent::Audio(AudioIn::new(
            AudioHeader {
                fourcc: crate::media::FOURCC_IDF3,
                samples: 32,
                channels: 1,
                sample_rate: 48_000,
                timecode: n,
                timestamp: 0,
                metadata: None,
                account: None,
            },
            vec![vec![0.0; 32]],
            "test",
            Instant::now(),
        ))
    };
    let q = queue();
    let take = |most: usize| -> Vec<i64> {
        std::iter::from_fn(|| q.q.lock_ok().pop_front())
            .take(most)
            .filter_map(|e| match e {
                InputEvent::Audio(a) => Some(a.header.timecode),
                _ => None,
            })
            .collect()
    };
    for n in 0..300 {
        q.push(block(n));
    }
    assert_eq!(take(100), (0..100).collect::<Vec<i64>>());
    for n in 300..800 {
        q.push(block(n));
    }
    assert_eq!(take(usize::MAX), (100..800).collect::<Vec<i64>>());
    assert_eq!(q.stats.lock_ok().dropped, 0);
    assert_eq!(q.q.lock_ok().sound, Duration::ZERO);
    // Nobody reads.
    for n in 0..5000 {
        q.push(block(n));
    }
    let dropped = q.stats.lock_ok().dropped;
    let kept = take(usize::MAX);
    assert_eq!(kept.len() + dropped, 5000);
    assert!((740..=760).contains(&kept.len()), "{}", kept.len());
    assert_eq!(kept.last(), Some(&4999));
    assert!(kept.windows(2).all(|w| w[1] == w[0] + 1));
}

#[test]
fn fields_weave_only_when_they_match() {
    let field = |w: usize, h: usize, v: u8| Picture {
        fourcc: crate::shq::Fourcc::Shq2,
        width: w,
        height: h,
        format: crate::shq::Format::New,
        quality: 90,
        short_dc: false,
        high_precision: false,
        planes: vec![
            Plane {
                width: w,
                height: h,
                data: vec![v; w * h],
            },
            Plane {
                width: w.div_ceil(2),
                height: h,
                data: vec![v; w.div_ceil(2) * h],
            },
            Plane {
                width: w.div_ceil(2),
                height: h,
                data: vec![v; w.div_ceil(2) * h],
            },
        ],
        precise: None,
        coefficients: None,
    };
    let f = weave_fields(&field(4, 3, 1), &field(4, 2, 2)).expect("odd height: 3 + 2");
    assert_eq!((f.width, f.height), (4, 5));
    let rows: Vec<u8> = f.planes[0].data.chunks(4).map(|r| r[0]).collect();
    assert_eq!(rows, [1, 2, 1, 2, 1]);
    assert!(
        weave_fields(&field(4, 2, 1), &field(6, 2, 2)).is_none(),
        "widths differ"
    );
    assert!(
        weave_fields(&field(4, 2, 1), &field(4, 4, 2)).is_none(),
        "heights differ"
    );
    let mut bad = field(4, 2, 2);
    bad.planes[1].data.pop();
    assert!(
        weave_fields(&field(4, 2, 1), &bad).is_none(),
        "plane data short"
    );
}

/// Two 4:2:0 fields of odd height make a frame of its own plane sizes (their chroma has a
/// row more between them), and fraction bits are woven with the samples.
#[test]
fn fields_weave_to_the_frames_plane_sizes_and_keep_fraction_bits() {
    let field = |v: u8| {
        let sizes = Fourcc::Shq0.plane_sizes(4, 9);
        Picture {
            fourcc: Fourcc::Shq0,
            width: 4,
            height: 9,
            format: Format::New,
            quality: 90,
            short_dc: false,
            high_precision: true,
            planes: sizes
                .iter()
                .map(|&(width, height)| Plane {
                    width,
                    height,
                    data: vec![v; width * height],
                })
                .collect(),
            precise: Some(
                sizes
                    .iter()
                    .map(|&(width, height)| Plane16 {
                        width,
                        height,
                        data: vec![(u16::from(v) << 8) | 0x20; width * height],
                    })
                    .collect(),
            ),
            coefficients: None,
        }
    };
    let f = weave_fields(&field(1), &field(2)).expect("one frame");
    let sizes: Vec<_> = f.planes.iter().map(|p| (p.width, p.height)).collect();
    assert_eq!(sizes, Fourcc::Shq0.plane_sizes(4, 18));
    let precise = f.precise.expect("fraction bits");
    for (p, hp) in f.planes.iter().zip(&precise) {
        assert_eq!(p.data.len(), p.width * p.height);
        assert_eq!((hp.width, hp.height), (p.width, p.height));
        for (y, (row, hrow)) in p
            .data
            .chunks(p.width)
            .zip(hp.data.chunks(p.width))
            .enumerate()
        {
            let v = if y % 2 == 0 { 1 } else { 2 };
            assert!(row.iter().all(|&s| s == v), "line {y}");
            assert!(
                hrow.iter().all(|&s| s == (u16::from(v) << 8) | 0x20),
                "line {y}"
            );
        }
    }
}

/// A 64-wide 4:2:2 video message of flat luma `v`: field `id` (0: a whole picture) of
/// frame `n` at 25 frames a second, `height` lines, stamped as an NDI sender does. Only
/// the first message of a frame says its colours (BT.601).
fn video_message(id: u32, n: i64, height: usize, v: u8) -> Frame {
    let w = 64;
    let planes: Vec<Plane> = Fourcc::Shq2
        .plane_sizes(w, height)
        .into_iter()
        .zip([v, 128, 128])
        .map(|((width, height), v)| Plane {
            width,
            height,
            data: vec![v; width * height],
        })
        .collect();
    let payload = crate::shq::encode::encode(
        &crate::shq::encode::EncodeInput {
            fourcc: Fourcc::Shq2,
            width: w,
            height,
            planes: &planes,
            precise: None,
        },
        &crate::shq::encode::EncodeOptions {
            quality: 90,
            new_format: true,
            ..Default::default()
        },
    );
    let colours = crate::ext::ColorInfo {
        matrix: "bt_601".into(),
        ..Default::default()
    };
    let vh = VideoHeader {
        fourcc: *b"SHQ2",
        width: w as u32,
        height: height as u32,
        frame_rate_n: 25,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: id,
        stream: 1,
        timecode: n * 400_000 + if id == 2 { 200_000 } else { 0 },
        timestamp: 1_000 + n * 400_000,
        metadata: colours.ndi_color_info().filter(|_| id != 2),
    };
    Frame {
        kind: kind::VIDEO,
        scrambled: false,
        version: 0,
        ext: vh.encode(),
        payload,
    }
}

/// The pictures `w` hands over for `messages`.
fn pictures_of(w: &mut Worker, messages: Vec<Frame>) -> Vec<VideoIn> {
    for m in messages {
        w.on_video(m, "test", Instant::now());
    }
    w.collect_ahead(true);
    assert_eq!(errors(w), Vec::<String>::new());
    w.queue
        .q
        .lock_ok()
        .take_all()
        .into_iter()
        .filter_map(|e| match e {
            InputEvent::Video(v) => Some(v),
            _ => None,
        })
        .collect()
}

/// Every line of `v` has luma `even` or `odd`, by its number.
fn assert_lines(v: &VideoIn, even: u8, odd: u8) {
    for (y, row) in v.picture.planes[0].data.chunks(64).enumerate() {
        let want = if y % 2 == 0 { even } else { odd };
        assert!(
            row.iter().all(|s| s.abs_diff(want) <= 4),
            "line {y}: {row:?}, not {want}"
        );
    }
}

/// A picture of a source above 8 bits, as its payload says: luma 100 and three eighths.
fn deep_message(n: i64) -> Frame {
    let mut m = video_message(0, n, 16, 100);
    let deep: Vec<crate::shq::Plane16> = Fourcc::Shq2
        .plane_sizes(64, 16)
        .into_iter()
        .zip([803u16, 1024, 1024])
        .map(|((width, height), eighths)| crate::shq::Plane16 {
            width,
            height,
            data: vec![eighths << 5; width * height],
        })
        .collect();
    let planes: Vec<Plane> = deep.iter().map(crate::shq::Plane16::to_8bit).collect();
    m.payload = crate::shq::encode::encode(
        &crate::shq::encode::EncodeInput {
            fourcc: Fourcc::Shq2,
            width: 64,
            height: 16,
            planes: &planes,
            precise: Some(&deep),
        },
        &Default::default(),
    );
    m
}

/// An input that takes coefficients and wants more than 8 bits: known to be above 8 (from
/// its first picture), a source's pictures come as samples in 16 bits, or as coefficients to
/// be made so where the application says it does that.
#[test]
fn pictures_above_8_bits_come_as_coefficients_where_taken_so() {
    use crate::picture::Depth;
    let second = |precise: bool, precise_coefficients: bool| {
        let mut w = worker();
        w.cfg.coefficients = true;
        w.cfg.precise = precise;
        w.cfg.precise_coefficients = precise_coefficients;
        let first = pictures_of(&mut w, vec![deep_message(0)]).remove(0);
        let c = first.picture.coefficients.as_ref().expect("coefficients");
        assert_eq!((c.depth, c.bits), (Depth::Eight, 16));
        assert!(first.picture.high_precision, "told whatever is asked");
        assert_eq!((first.color.bits, first.desc().depth), (16, Depth::Eight));
        pictures_of(&mut w, vec![deep_message(1)]).remove(0)
    };
    let samples = second(true, false);
    assert!(samples.picture.coefficients.is_none());
    let want = samples.picture.precise.as_ref().expect("16 bits");
    assert!(want[0].data.iter().all(|&v| v == 803 << 5));

    let v = second(true, true);
    assert!(v.picture.precise.is_none() && v.picture.planes.is_empty());
    assert_eq!(v.desc(), samples.desc());
    assert_eq!((v.desc().depth, v.desc().bits), (Depth::Sixteen, 16));
    let c = v.picture.coefficients.as_ref().expect("coefficients");
    assert_eq!((c.depth, c.bits), (Depth::Sixteen, 16));
    let made = shq::reconstruct(c);
    assert!(made.precise.as_ref() == Some(want));
    assert!(made.planes == samples.picture.planes);

    // More than 8 bits not wanted: 8, as ever.
    let v = second(false, true);
    let c = v.picture.coefficients.as_ref().expect("coefficients");
    assert_eq!((c.depth, v.desc().depth), (Depth::Eight, Depth::Eight));
}

/// The two fields of an interlaced source come out as one whole frame, with the first
/// field's times and colours, its RGBA whole too.
#[test]
fn an_interlaced_source_gives_whole_frames() {
    let mut w = worker();
    w.cfg.rgba = Some(AlphaMode::Straight);
    let got = pictures_of(
        &mut w,
        vec![
            video_message(1, 0, 9, 60),
            video_message(2, 0, 9, 180),
            video_message(1, 1, 9, 80),
            video_message(2, 1, 9, 200),
        ],
    );
    assert_eq!(got.len(), 2);
    for (n, (v, (even, odd))) in got.iter().zip([(60, 180), (80, 200)]).enumerate() {
        assert_eq!((v.picture.width, v.picture.height), (64, 18));
        assert_eq!((v.header.width, v.header.height), (64, 18));
        assert_eq!(v.picture.planes[1].height, 18);
        assert!(v.header.interlaced());
        assert_eq!(v.header.field_id, VideoHeader::BOTH_FIELDS);
        let at = n as i64 * 400_000;
        assert_eq!((v.header.timecode, v.header.timestamp), (at, 1_000 + at));
        assert_eq!(v.color.matrix, "bt_601", "the first field's");
        assert_eq!(v.rgb.matrix, crate::color::Matrix::Bt601);
        assert_eq!(v.rgba.as_ref().map(Vec::len), Some(64 * 18 * 4));
        assert_lines(v, even, odd);
    }
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!((st.video, st.fields_unpaired), (2, 0));
    // Told to the source as the four messages they were.
    assert_eq!(st.video + w.video.more_fields, 4);
}

/// A field whose other one was lost is left out: no picture of half the height, and no
/// frame of two frames' fields. The frames around it are whole.
#[test]
fn a_lost_field_gives_no_half_height_picture() {
    let mut w = worker();
    let got = pictures_of(
        &mut w,
        vec![
            video_message(2, 0, 8, 180), // its first lost
            video_message(1, 1, 8, 60),  // its second lost
            video_message(1, 2, 8, 61),  // its second lost, and the next one's first
            video_message(2, 3, 8, 181),
            video_message(1, 4, 8, 70),
            video_message(2, 4, 8, 190),
            video_message(1, 5, 8, 62), // its second lost, the source progressive after
            video_message(0, 6, 16, 100),
            video_message(2, 5, 8, 182),
        ],
    );
    let shown: Vec<_> = got
        .iter()
        .map(|v| (v.header.timecode, v.picture.height, v.header.interlaced()))
        .collect();
    assert_eq!(shown, [(1_600_000, 16, true), (2_400_000, 16, false)]);
    assert_lines(&got[0], 70, 190);
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!((st.video, st.fields_unpaired), (2, 6));
}

/// A sender that stamps each field: paired by their timecodes, half a frame apart.
#[test]
fn fields_stamped_one_by_one_are_paired_by_timecode() {
    let mut w = worker();
    let mut second = video_message(2, 0, 8, 180);
    let mut vh = VideoHeader::parse(&second.ext).unwrap();
    vh.timestamp += 200_000;
    second.ext = vh.encode();
    let got = pictures_of(&mut w, vec![video_message(1, 0, 8, 60), second]);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].header.timestamp, 1_000);
    assert_lines(&got[0], 60, 180);
}

/// A first field doesn't wait across sessions for another source's second.
#[test]
fn a_waiting_field_goes_with_its_session() {
    let mut w = worker();
    assert!(pictures_of(&mut w, vec![video_message(1, 0, 8, 60)]).is_empty());
    w.end_session();
    assert!(pictures_of(&mut w, vec![video_message(2, 0, 8, 180)]).is_empty());
}

/// With `raw_fields`, the two fields as they came, each half the frame's height.
#[test]
fn raw_fields_gives_the_fields_one_by_one() {
    let mut w = worker();
    w.cfg.raw_fields = true;
    let got = pictures_of(
        &mut w,
        vec![
            video_message(1, 0, 8, 60),
            video_message(2, 0, 8, 180),
            video_message(2, 1, 8, 181), // alone: still handed over
        ],
    );
    let shown: Vec<_> = got
        .iter()
        .map(|v| (v.header.field_id, v.header.height, v.picture.height))
        .collect();
    assert_eq!(shown, [(1, 8, 8), (2, 8, 8), (2, 8, 8)]);
    assert_lines(&got[0], 60, 60);
    assert_lines(&got[1], 180, 180);
    assert_eq!(w.queue.stats.lock_ok().video, 3);
}

/// Progressive pictures are handed over as they came, decoded on the side as before.
#[test]
fn a_progressive_source_is_untouched() {
    let mut w = worker();
    let got = pictures_of(
        &mut w,
        vec![video_message(0, 0, 16, 60), video_message(0, 1, 16, 180)],
    );
    assert_eq!(got.len(), 2);
    for (n, v) in got.iter().enumerate() {
        assert_eq!((v.header.field_id, v.picture.height), (0, 16));
        assert!(!v.header.interlaced());
        assert_eq!(v.header.timecode, n as i64 * 400_000);
    }
    assert_lines(&got[1], 180, 180);
    assert_eq!(w.video.ahead.seq, 2, "both decoded on the side");
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!(
        (st.video, st.fields_unpaired, w.video.more_fields),
        (2, 0, 0)
    );
}

/// The size limit is the frame's: a field of more than half of it is refused.
#[test]
fn a_field_counts_as_half_its_frame_for_the_size_limit() {
    let mut w = worker();
    w.cfg.max_picture = shq::Limits {
        max_width: 64,
        max_height: 16,
        max_pixels: 64 * 16,
    };
    w.on_video(video_message(1, 0, 8, 60), "test", Instant::now());
    assert_eq!(errors(&w), Vec::<String>::new());
    w.on_video(video_message(1, 1, 9, 60), "test", Instant::now());
    assert_eq!(errors(&w).len(), 1);
}

#[test]
fn inputs_refuse_pictures_beyond_4k_by_default() {
    let limits = InputConfig::new("X").max_picture;
    let try_size = |width, height| {
        let p = shq::VideoParams {
            fourcc: *b"SHQ2",
            width,
            height,
            field_id: 0,
        };
        // A tiny payload: only the size check matters here.
        shq::decode(&p, &[150, 0, 0, 0], &limits)
    };
    for (w, h) in [
        (8192, 4320),
        (7680, 4320),
        (4097, 2160),
        (4096, 2161),
        (16, 8192),
    ] {
        assert!(
            matches!(try_size(w, h), Err(shq::DecodeError::TooLarge)),
            "{w}x{h}"
        );
    }
    for (w, h) in [(1920, 1080), (3840, 2160), (4096, 2160), (2160, 3840)] {
        assert!(
            !matches!(try_size(w, h), Err(shq::DecodeError::TooLarge)),
            "{w}x{h}"
        );
    }
}

pub(super) fn queue() -> Arc<Queue> {
    Arc::new(Queue {
        q: Mutex::default(),
        ready: Condvar::new(),
        cap: 8,
        wait: Duration::from_millis(250),
        sound_cap: Duration::from_millis(500),
        keep: false,
        stats: Default::default(),
        via: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        media_lost: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
        list: Mutex::default(),
        roads: Mutex::default(),
    })
}

#[test]
fn unread_text_events_are_bounded_and_states_kept() {
    let q = queue();
    q.push(InputEvent::State(ConnectionState::Connecting));
    for i in 0..1000 {
        q.push(InputEvent::Log(format!("line {i}")));
    }
    let big = "x".repeat(1 << 20);
    for _ in 0..10 {
        q.push(InputEvent::Metadata {
            kind: 3,
            xml: big.clone(),
        });
    }
    let ev = q.q.lock_ok();
    let texts: Vec<_> = ev.iter().filter_map(InputEvent::text_len).collect();
    assert!(texts.len() <= OTHER_KEPT);
    assert!(texts.iter().sum::<usize>() <= OTHER_BYTES_KEPT);
    assert!(matches!(ev[0], InputEvent::State(_)), "state events stay");
    assert!(
        matches!(ev.back(), Some(InputEvent::Metadata { .. })),
        "the newest stay"
    );
    assert_eq!(q.stats.lock_ok().events_dropped, 1010 - texts.len());
}

#[test]
fn sealed_multicast_messages_count_against_the_inbox_caps() {
    let q = queue();
    let (tx, rx) = mpsc::channel();
    let inbox = Inbox {
        tx,
        video_waiting: Arc::default(),
        audio_waiting: Arc::default(),
        video_lost: Arc::default(),
        queue: q.clone(),
    };
    let sealed = |stream: u8| Frame {
        kind: crate::mcast::MESSAGE_KIND,
        scrambled: false,
        version: 0,
        ext: Vec::new(),
        payload: vec![stream, 0, 0],
    };
    for i in 0..MAX_VIDEO_WAITING + 10 {
        inbox
            .send(Incoming::Media(
                MediaKind::Video,
                "multicast",
                Ok(sealed((i % 2) as u8)),
                0,
            ))
            .unwrap();
    }
    assert_eq!(
        inbox.video_waiting.load(Ordering::Relaxed),
        MAX_VIDEO_WAITING
    );
    for _ in 0..MAX_AUDIO_WAITING + 5 {
        inbox
            .send(Incoming::Media(
                MediaKind::Audio,
                "repair",
                Ok(sealed(2)),
                0,
            ))
            .unwrap();
    }
    assert_eq!(
        inbox.audio_waiting.load(Ordering::Relaxed),
        MAX_AUDIO_WAITING
    );
    assert_eq!(rx.try_iter().count(), MAX_VIDEO_WAITING + MAX_AUDIO_WAITING);
    assert_eq!(q.stats.lock_ok().late, 15);
}

#[test]
fn the_worker_inbox_holds_a_bounded_number_of_pictures() {
    let q = queue();
    let (tx, rx) = mpsc::channel();
    let inbox = Inbox {
        tx,
        video_waiting: Arc::default(),
        audio_waiting: Arc::default(),
        video_lost: Arc::default(),
        queue: q.clone(),
    };
    let picture = || Frame {
        kind: kind::VIDEO,
        scrambled: false,
        version: 0,
        ext: Vec::new(),
        payload: Vec::new(),
    };
    for _ in 0..MAX_VIDEO_WAITING + 10 {
        inbox
            .send(Incoming::Media(MediaKind::Video, "udp", Ok(picture()), 0))
            .unwrap();
    }
    inbox
        .send(Incoming::Media(
            MediaKind::Audio,
            "udp",
            Ok(Frame {
                kind: kind::AUDIO,
                ..picture()
            }),
            0,
        ))
        .unwrap();
    assert_eq!(
        rx.try_iter().count(),
        MAX_VIDEO_WAITING + 1,
        "audio still gets in"
    );
    assert_eq!(q.stats.lock_ok().late, 10);
}

/// A worker taking `transports`, driven directly by the tests below.
fn worker_with(transports: Vec<Transport>) -> Worker {
    let cfg = InputConfig {
        transports,
        ..InputConfig::new("HOST (Test)")
    };
    Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap()
}

fn worker() -> Worker {
    worker_with(Vec::new())
}

/// Whoever waits for an event returns when it is woken, once; one that waits is still given
/// out first.
#[test]
fn whoever_waits_for_an_event_can_be_woken() {
    let input = Input {
        queue: queue(),
        cmd: mpsc::channel().0,
        stop: Arc::default(),
        worker: None,
        _node: None,
    };
    let long = Duration::from_secs(20);
    let began = Instant::now();
    input.wake();
    assert!(input.recv(long).is_none());
    assert!(began.elapsed() < long / 2);
    assert!(input.recv(Duration::from_millis(1)).is_none());
    (input.queue.q.lock_ok()).push_back(InputEvent::Error("one".into()));
    input.wake();
    assert!(matches!(input.recv(long), Some(InputEvent::Error(_))));
    assert!(input.recv(long).is_none());
    assert!(began.elapsed() < long / 2);
}

/// A block says when it was read from the network, not when its turn came; and no later than
/// that. What is not known of a message is not said of the next.
#[test]
fn a_block_says_when_it_was_read() {
    let mut w = worker();
    let read = Instant::now();
    let handled = read + Duration::from_millis(80);
    w.read = Some(read);
    assert_eq!(w.read_at(handled), read);
    assert_eq!(w.read_at(handled), handled);
    w.read = Some(handled);
    assert_eq!(w.read_at(read), read);
}

/// Both ends of a TCP connection on this machine.
fn tcp_pair() -> (TcpStream, TcpStream) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (theirs, _) = l.accept().unwrap();
    (ours, theirs)
}

fn errors(w: &Worker) -> Vec<String> {
    w.queue
        .q
        .lock_ok()
        .iter()
        .filter_map(|e| match e {
            InputEvent::Error(m) => Some(m.clone()),
            _ => None,
        })
        .collect()
}

/// A link probe that completes while a route is followed leaves the routing source's
/// connection alone: moved to the link, it was closed a second later and
/// later routes were never heard.
#[test]
fn a_link_probe_never_moves_the_routing_sources_session() {
    let mut w = worker();
    let server =
        crate::link::LinkServer::bind(0, crate::link::LinkConfig::ephemeral(), None, |_| {})
            .unwrap();
    let router = SocketAddr::from(([127, 0, 0, 1], server.port()));
    let sink: Sink = Arc::new(|_, _, _| {});
    let link = crate::link::connect(
        router,
        &crate::link::LinkConfig::ephemeral(),
        None,
        Limits::default(),
        sink,
        Duration::from_secs(3),
    )
    .unwrap();
    // The router's connection is the active one, and routes this input now (§1.8).
    let (c, _peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    w.routing = Some(1);
    w.finding.last_addr = Some(router);
    w.on_upgrade(router, Ok(link));
    assert_eq!(w.active, 1);
    assert!(
        w.linking.retiring.is_none(),
        "the routing connection is not retired"
    );
    assert!(w.link.is_none());
    // A routed target's session may still move (here its attempt timed out, and counts).
    let target = SocketAddr::from(([127, 0, 0, 1], 9));
    let (t, _peer2) = tcp_pair();
    w.conns.insert(2, t);
    w.active = 2;
    w.finding.last_addr = Some(target);
    let timed_out = io::Error::new(io::ErrorKind::TimedOut, "no answer");
    w.on_upgrade(target, Err(timed_out));
    assert!(w.linking.suspect.contains_key(&target));
}

/// A silent link's source is sent something first: one that answers, however seldom it sends,
/// is never asked at its port nor lost. One that doesn't is asked there, once at a time, and
/// lost in the end.
#[test]
fn a_silent_source_is_spoken_to_then_asked_then_lost() {
    use super::session::{Patience, Quiet, Turn};
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let trip = Duration::from_millis(1);
    let mut q = Quiet::new(t0, Patience::from(None, None));
    assert_eq!(q.turn(at(0), false, || (5, trip)), Turn::Wait);
    assert_eq!(
        q.turn(at(50), false, || panic!("no look is due yet")),
        Turn::Wait
    );
    // A keep-alive a second, and an answer each time: also with a word of another run.
    for n in 0..5 {
        let since = n * 1000;
        assert_eq!(
            q.turn(at(since + 400), true, || (5 + 2 * n, trip)),
            Turn::Wait
        );
        assert_eq!(
            q.turn(at(since + 500), true, || (5 + 2 * n, trip)),
            Turn::Say
        );
        assert_eq!(
            q.turn(at(since + 600), true, || (6 + 2 * n, trip)),
            Turn::Heard
        );
        assert_eq!(
            q.turn(at(since + 1000), true, || (7 + 2 * n, trip)),
            Turn::Wait
        );
    }
    // Nothing more after 5 s.
    let mut turn = |ms: u64| q.turn(at(5000 + ms), false, || (15, trip));
    assert_eq!(turn(400), Turn::Wait);
    assert_eq!(turn(500), Turn::Say);
    assert_eq!(turn(700), Turn::Wait, "time to answer");
    assert_eq!(turn(800), Turn::Ask);
    assert_eq!(turn(900), Turn::Wait);
    assert_eq!(turn(1000), Turn::Say, "again");
    q.asking.store(true, Ordering::Relaxed);
    let mut turn = |ms: u64| q.turn(at(5000 + ms), false, || (15, trip));
    assert_eq!(turn(1500), Turn::Say);
    assert_eq!(turn(1800), Turn::Wait, "its port is being asked");
    q.asking.store(false, Ordering::Relaxed);
    let mut turn = |ms: u64| q.turn(at(5000 + ms), false, || (15, trip));
    assert_eq!(turn(1900), Turn::Ask);
    assert_eq!(turn(2900), Turn::Ask);
    assert_eq!(turn(3000), Turn::Gone);
}

/// Another run of the source's program ends the session as soon as this one had the time to
/// answer after it was announced and didn't. (The announcement may be the first thing to come
/// through after a stall of the network.)
#[test]
fn a_silent_source_announced_by_another_run_is_lost_at_once() {
    use super::session::{Patience, Quiet, Turn};
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let trip = Duration::from_millis(1);
    let mut q = Quiet::new(t0, Patience::from(None, None));
    assert_eq!(q.turn(at(0), true, || (1, trip)), Turn::Wait);
    assert_eq!(q.turn(at(500), true, || (1, trip)), Turn::Say);
    assert_eq!(q.turn(at(600), true, || (1, trip)), Turn::Say, "once more");
    assert_eq!(q.turn(at(800), true, || (1, trip)), Turn::Ask);
    assert_eq!(q.turn(at(900), true, || (1, trip)), Turn::Restarted);
}

/// While the port still answers for the run the session is with, another run's announcement
/// ends nothing: it is another sender of the same name. Heard again, that is forgotten.
#[test]
fn a_silent_source_that_answers_at_its_port_is_not_lost_to_an_announcement() {
    use super::session::{Patience, Quiet, Turn};
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let trip = Duration::from_millis(1);
    let mut q = Quiet::new(t0, Patience::from(None, None));
    assert_eq!(q.turn(at(0), false, || (1, trip)), Turn::Wait);
    q.answered(); // not silent yet: says nothing about a later silence
    assert_eq!(q.turn(at(500), false, || (1, trip)), Turn::Say);
    assert_eq!(q.turn(at(800), false, || (1, trip)), Turn::Ask);
    q.answered();
    assert_eq!(q.turn(at(900), true, || (1, trip)), Turn::Wait);
    assert_eq!(q.turn(at(1000), true, || (1, trip)), Turn::Say);
    assert_eq!(q.turn(at(1100), true, || (2, trip)), Turn::Heard);
    assert_eq!(q.turn(at(1600), true, || (2, trip)), Turn::Say);
    assert_eq!(q.turn(at(1700), true, || (2, trip)), Turn::Say);
    assert_eq!(q.turn(at(2000), true, || (2, trip)), Turn::Restarted);
}

/// A link with a round trip of 400 ms and a source with a still picture every 10 s: a
/// keep-alive a second, and its answer 400 ms after it was spoken to. It is never asked at
/// its port, never lost, also with a new word of another run. Gone, it is still lost.
#[test]
fn a_seldom_sending_source_far_away_has_the_time_to_answer() {
    use super::session::{Patience, Quiet, Turn};
    let t0 = Instant::now();
    let trip = Duration::from_millis(400);
    let mut q = Quiet::new(t0, Patience::from(None, None));
    let mut heard = 1;
    let mut answer = None;
    let mut heard_again = 0;
    for ms in (0..30_000_u64).step_by(50) {
        if ms.is_multiple_of(1000) || answer == Some(ms) {
            heard += 1;
        }
        match q.turn(t0 + Duration::from_millis(ms), true, || (heard, trip)) {
            Turn::Say if answer.is_none_or(|a| a < ms) => answer = Some(ms + 400),
            Turn::Say => {} // the answer to the first is on its way
            Turn::Heard => heard_again += 1,
            Turn::Wait => {}
            turn => panic!("{turn:?} at {ms} ms"),
        }
    }
    assert!(heard_again >= 25, "{heard_again}");
    let mut asked = None;
    for ms in (30_000..40_000).step_by(50) {
        match q.turn(t0 + Duration::from_millis(ms), false, || (heard, trip)) {
            Turn::Ask => asked = asked.or(Some(ms)),
            Turn::Gone => {
                assert!(asked.is_some_and(|a| a < ms), "asked before it is lost");
                assert!(ms <= 33_500, "lost at {ms} ms");
                return;
            }
            _ => {}
        }
    }
    panic!("never lost");
}

/// The two settings are held to their ranges, and leave time for an answer.
#[test]
fn the_patience_with_a_silent_source_is_a_setting() {
    use super::session::Patience;
    let ms = |ask, gone| {
        let p = Patience::from(ask, gone);
        (p.ask.as_millis(), p.gone.as_millis())
    };
    assert_eq!(ms(None, None), (500, 3000));
    assert_eq!(ms(Some("x"), Some("")), (500, 3000));
    assert_eq!(ms(Some(" 250 "), Some("4000")), (250, 4000));
    assert_eq!(ms(Some("1"), Some("1")), (100, 1000));
    assert_eq!(ms(Some("99999"), Some("99999")), (2000, 6000));
    assert_eq!(ms(Some("2000"), Some("1000")), (2000, 2600));
}

/// Two runs of a source's program, by their `x_idn_instance`.
const FIRST: &str = "aaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbb";

/// What the run `instance` of a source's program says first.
fn hello(instance: &str) -> Vec<u8> {
    let version = format!(
        r#"<ndi_version text="3" video="7" audio="5" sdk="6.3.2.0" platform="OPENSRC" x_idn_ext="resume/1 stats/1 link/1" x_idn_instance="{instance}"/>"#
    );
    Frame::text(kind::CONTROL, 0, &version).encode()
}

/// The links of the run `instance` of a source's program, on UDP `port` (0: any): each is
/// greeted, then sent nothing more (a source with nothing to show).
fn quiet_source(port: u16, instance: &'static str) -> crate::link::LinkServer {
    let held: Mutex<Vec<crate::link::Accepted>> = Mutex::default();
    crate::link::LinkServer::bind(
        port,
        crate::link::LinkConfig::ephemeral(),
        None,
        move |mut a| {
            let _ = a.control.write_all(&hello(instance));
            held.lock_ok().push(a);
        },
    )
    .unwrap()
}

/// What a [`Way`] does with the datagrams.
const PASSES: usize = 0;
const CUT: usize = 1;
const LOSES_A_THIRD: usize = 2;

/// A source's port as its receivers know it: UDP on the way to its link server, and on TCP
/// what `says` holds, said to each that connects (`None`: the connection is taken, nothing
/// is said). [`Way::kill`]: the UDP port is free and the link server no longer reached, as if
/// its program had been killed.
struct Way {
    port: u16,
    does: Arc<AtomicUsize>,
    says: Arc<Mutex<Option<&'static str>>>,
    /// How many connections its TCP port has taken.
    taken: Arc<AtomicUsize>,
    stop: [Arc<AtomicBool>; 2],
    threads: [Option<JoinHandle<()>>; 2],
}

impl Way {
    fn to(server: &crate::link::LinkServer) -> Way {
        let port = idn_common::testing::test_port();
        let source = SocketAddr::from(([127, 0, 0, 1], server.port()));
        let does = Arc::new(AtomicUsize::new(PASSES));
        let says = Arc::new(Mutex::new(Some(FIRST)));
        let stop: [Arc<AtomicBool>; 2] = Default::default();
        let udp = std::net::UdpSocket::bind(("127.0.0.1", port)).unwrap();
        udp.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let (how, stopped) = (does.clone(), stop[0].clone());
        let relaying = std::thread::spawn(move || {
            let (mut input, mut buf, mut n) = (None, vec![0u8; 65_536], 0u64);
            while !stopped.load(Ordering::Relaxed) {
                let Ok((len, from)) = udp.recv_from(&mut buf) else {
                    continue;
                };
                let to = if from == source {
                    input
                } else {
                    input = Some(from);
                    Some(source)
                };
                n += 1;
                let lost = match how.load(Ordering::Relaxed) {
                    CUT => true,
                    LOSES_A_THIRD => n.is_multiple_of(3),
                    _ => false,
                };
                if let (Some(to), false) = (to, lost) {
                    let _ = udp.send_to(&buf[..len], to);
                }
            }
        });
        let tcp = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        tcp.set_nonblocking(true).unwrap();
        let taken = Arc::new(AtomicUsize::new(0));
        let (word, count, stopped) = (says.clone(), taken.clone(), stop[1].clone());
        let saying = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stopped.load(Ordering::Relaxed) {
                if let Ok((mut s, _)) = tcp.accept() {
                    if let Some(instance) = *word.lock_ok() {
                        let _ = s.write_all(&hello(instance));
                    }
                    held.push(s);
                    count.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Way {
            port,
            does,
            says,
            taken,
            stop,
            threads: [Some(relaying), Some(saying)],
        }
    }

    /// Waits until the input has asked the TCP port of the source it is connected to, and knows
    /// its answer.
    fn known_to_answer(&self) {
        idn_common::testing::wait_for("the port asked", Duration::from_secs(10), || {
            self.taken.load(Ordering::Relaxed) > 0
        });
        // (One it took as the input connected says nothing yet: the input asks a second into
        // the session.)
        std::thread::sleep(Duration::from_millis(1500));
    }

    /// No TCP connection is taken from now on: refused.
    fn refuse_tcp(&mut self) {
        self.end(1);
    }

    /// The program is killed; what answers at its TCP port from now on says `then`.
    fn kill(&mut self, then: Option<&'static str>) {
        *self.says.lock_ok() = then;
        self.end(0);
    }

    fn end(&mut self, n: usize) {
        self.stop[n].store(true, Ordering::Relaxed);
        if let Some(t) = self.threads[n].take() {
            let _ = t.join();
        }
    }
}

impl Drop for Way {
    fn drop(&mut self) {
        self.end(0);
        self.end(1);
    }
}

/// An input of `source` over the link, connected, the source's `ndi_version` heard.
fn linked_input(source: &str, discovery_server: Option<String>) -> Input {
    let input = Input::open(InputConfig {
        transports: vec![Transport::Link],
        link: Some(crate::link::LinkConfig::ephemeral()),
        discovery_server,
        monitoring: false,
        ..InputConfig::new(source)
    })
    .unwrap();
    let within = Duration::from_secs(10);
    assert!(
        next_state(&input, within, |s| matches!(
            s,
            ConnectionState::Connected(_)
        ))
        .is_some()
    );
    idn_common::testing::wait_for("the source's version", within, || {
        let s = input.stats();
        s.link_mode.is_some() && s.extensions.iter().any(|e| e == "resume/1")
    });
    input
}

/// The next state of `input` that `wanted` takes, within `wait`.
fn next_state(
    input: &Input,
    wait: Duration,
    wanted: impl Fn(&ConnectionState) -> bool,
) -> Option<ConnectionState> {
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if let Some(InputEvent::State(s)) = input.recv(Duration::from_millis(50))
            && wanted(&s)
        {
            return Some(s);
        }
    }
    None
}

/// A source killed and started again on the same port, before anybody could find the port
/// closed: the new run says so there, and the input is with it well before the dead link's
/// idle timeout of 6 s. (The source is given by its address: nothing is announced.)
#[test]
fn a_source_started_again_on_its_port_is_back_soon() {
    let first = quiet_source(0, FIRST);
    let mut way = Way::to(&first);
    let input = linked_input(&format!("127.0.0.1:{}", way.port), None);
    way.known_to_answer();
    let killed = Instant::now();
    way.kill(Some(SECOND));
    let _second = quiet_source(way.port, SECOND);
    let within = Duration::from_secs(4);
    match next_state(&input, within, |s| matches!(s, ConnectionState::Lost(_))) {
        Some(ConnectionState::Lost(why)) => assert!(why.contains("started again"), "{why}"),
        _ => panic!("not lost within {within:?}"),
    }
    let left = within.saturating_sub(killed.elapsed());
    let back = next_state(&input, left, |s| matches!(s, ConnectionState::Connected(_)));
    assert!(back.is_some(), "not back within {within:?}");
}

/// A source that is announced nowhere (it is given by its address) and gone for good: its
/// port, known to answer, refuses, and that alone ends the session well before the 3 s of a
/// silent link.
#[test]
fn a_source_never_announced_is_lost_by_its_port() {
    let source = quiet_source(0, FIRST);
    let mut way = Way::to(&source);
    let input = linked_input(&format!("127.0.0.1:{}", way.port), None);
    way.known_to_answer();
    way.refuse_tcp();
    way.kill(None);
    match next_state(&input, Duration::from_secs(5), |s| {
        matches!(s, ConnectionState::Lost(_))
    }) {
        Some(ConnectionState::Lost(why)) => assert!(why.contains("nothing listens"), "{why}"),
        _ => panic!("not lost within 5 s"),
    }
}

/// The name of the sources the tests below announce.
const NAMED: &str = "ANOTHERRUN (Cam)";

/// Announces [`NAMED`] at `port`, as the run `instance` of its program, to the list at `list`.
fn announce(
    list: SocketAddr,
    port: u16,
    instance: &str,
) -> crate::discovery::ds::SourceRegistration {
    let source = crate::discovery::responder::Published {
        name: NAMED.into(),
        port,
        groups: vec!["public".into()],
        routing: false,
        idn_ext: Some(format!("resume/1 link/1 idnrun/{}", &instance[..8])),
    };
    crate::discovery::ds::SourceRegistration::start(list, &source)
}

/// A source killed and started again on another port at once. Its old port, known to answer,
/// refuses: the dead session ends then, and the announcement is followed at once. Where
/// something that says nothing takes the connections there, that takes the 3 s of a silent
/// link: the announcement may have been there all along.
#[test]
fn a_source_announced_by_another_run_is_followed_to_its_new_port() {
    for (refuses, within) in [(true, 4), (false, 5)] {
        let list = crate::discovery::DiscoveryServer::start(0).unwrap();
        let at = SocketAddr::from(([127, 0, 0, 1], list.port()));
        let first = quiet_source(0, FIRST);
        let mut way = Way::to(&first);
        let signed_up = announce(at, way.port, FIRST);
        let input = linked_input(NAMED, Some(at.to_string()));
        way.known_to_answer();
        way.kill(None);
        if refuses {
            way.refuse_tcp();
        }
        drop(signed_up);
        let second = quiet_source(0, SECOND);
        let _signed_up = announce(at, second.port(), SECOND);
        let within = Duration::from_secs(within);
        let back = next_state(
            &input,
            within,
            |s| matches!(s, ConnectionState::Connected(a) if a.port() == second.port()),
        );
        assert!(back.is_some(), "not back within {within:?}");
    }
}

/// A stall of the network ends no session because another run is announced under the source's
/// name: neither one left over from before the session, nor another sender's that came during
/// it.
#[test]
fn a_stalled_source_is_not_left_for_another_of_its_name() {
    let list = crate::discovery::DiscoveryServer::start(0).unwrap();
    let at = SocketAddr::from(([127, 0, 0, 1], list.port()));
    let source = quiet_source(0, FIRST);
    let way = Way::to(&source);
    let stalls = |input: &Input| {
        for ms in [900, 1500] {
            way.does.store(CUT, Ordering::Relaxed);
            let lost = |s: &ConnectionState| !matches!(s, ConnectionState::Connected(_));
            let first = next_state(input, Duration::from_millis(ms), lost);
            way.does.store(PASSES, Ordering::Relaxed);
            let then = next_state(input, Duration::from_millis(1500), lost);
            assert!(first.is_none() && then.is_none(), "{first:?} {then:?}");
        }
    };
    // Left over: the run before this one, on the same port.
    let left_over = announce(at, way.port, "cccccccccccccccc");
    let input = linked_input(NAMED, Some(at.to_string()));
    way.known_to_answer();
    stalls(&input);
    drop(left_over);
    // Another sender of that name.
    let other = quiet_source(0, SECOND);
    let _other = announce(at, other.port(), SECOND);
    std::thread::sleep(Duration::from_millis(500));
    stalls(&input);
}

/// Where TCP never answered at the source's port (a firewall that passes the link's UDP and
/// refuses TCP), a refusal says nothing: a stall is ridden out as anywhere else. Gone for
/// good, the source is lost by its silence.
#[test]
fn a_refusal_where_tcp_never_answered_ends_nothing() {
    let source = quiet_source(0, FIRST);
    let mut way = Way::to(&source);
    way.refuse_tcp();
    let input = linked_input(&format!("127.0.0.1:{}", way.port), None);
    let lost = |s: &ConnectionState| matches!(s, ConnectionState::Lost(_));
    // (Its port is asked once by then, the source heard.)
    assert!(next_state(&input, Duration::from_millis(1500), lost).is_none());
    way.does.store(CUT, Ordering::Relaxed);
    assert!(next_state(&input, Duration::from_millis(1500), lost).is_none());
    way.does.store(PASSES, Ordering::Relaxed);
    assert!(next_state(&input, Duration::from_millis(1500), lost).is_none());
    way.kill(None);
    match next_state(&input, Duration::from_secs(5), lost) {
        Some(ConnectionState::Lost(why)) => assert!(why.contains("no answer"), "{why}"),
        _ => panic!("not lost within 5 s"),
    }
}

/// A link cut for a moment, or losing a third of its datagrams both ways, keeps its session,
/// also with a source that has nothing to send.
#[test]
fn a_link_that_stalls_or_loses_datagrams_is_kept() {
    let source = quiet_source(0, FIRST);
    let way = Way::to(&source);
    let input = linked_input(&format!("127.0.0.1:{}", way.port), None);
    for (does, ms) in [(CUT, 1500), (PASSES, 700), (LOSES_A_THIRD, 2000)] {
        way.does.store(does, Ordering::Relaxed);
        let lost = next_state(&input, Duration::from_millis(ms), |s| {
            matches!(s, ConnectionState::Lost(_))
        });
        assert!(lost.is_none(), "{lost:?}");
    }
}

/// A lost source announced by another run is connected to at once, with none of the waits
/// left from before. The announcement left over from the lost one isn't followed, nor a
/// second time the one of a source that closes our connections.
#[test]
fn a_new_announcement_is_followed_at_once_and_an_old_one_is_not() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let says = |instance: &str, fresh| announced::Announced {
        addr,
        run: Some(instance[..8].to_owned()),
        link: false,
        listed: true,
        fresh,
        new: fresh,
    };
    let lost = || {
        let mut w = worker();
        w.finding.ever_connected = true;
        w.finding.last_addr = Some(addr);
        w.finding.resume_from = Some(FIRST.into());
        w.finding.quick_drops = 4;
        w
    };
    let later = Some(Instant::now() + Duration::from_secs(30));

    let (mut w, mut retry_at) = (lost(), later);
    w.finding.news = Some(says(SECOND, false));
    w.tick(&mut retry_at);
    assert_eq!(w.conns.len(), 1);
    assert_eq!((retry_at, w.finding.quick_drops), (None, 0));
    // It closes the connection before any media.
    w.end_session();
    w.finding.quick_drops = 1;
    w.finding.news = Some(says(SECOND, true));
    w.tick(&mut retry_at);
    assert!(w.conns.is_empty(), "the usual looks, with their waits");

    let (mut w, mut retry_at) = (lost(), later);
    w.finding.news = Some(says(FIRST, false));
    w.tick(&mut retry_at);
    assert!(w.conns.is_empty(), "left over from the lost one");
    assert_eq!(retry_at, later);

    // Nor one left over from a run before that, unless it has just been announced.
    let (mut w, mut retry_at) = (lost(), later);
    w.finding.quick_drops = 0;
    w.finding.met(SECOND);
    w.finding.met(FIRST);
    w.finding.news = Some(says(SECOND, false));
    w.tick(&mut retry_at);
    assert!(w.conns.is_empty(), "left over from an older one");
    w.finding.news = Some(says(SECOND, true));
    w.tick(&mut retry_at);
    assert_eq!(w.conns.len(), 1);
}

/// A source whose program is gone without a goodbye (its link silent) is lost well before the
/// link's idle timeout of 6 s; one that is heard is left alone, its port refusing or not.
#[test]
fn a_source_gone_without_a_goodbye_is_lost_soon() {
    use std::net::UdpSocket;
    let held: Arc<Mutex<Vec<crate::link::Accepted>>> = Arc::default();
    let keep = held.clone();
    let server =
        crate::link::LinkServer::bind(0, crate::link::LinkConfig::ephemeral(), None, move |a| {
            keep.lock_ok().push(a)
        })
        .unwrap();
    // The way to the source: once it stops, the source is silent. Nothing listens on TCP at
    // its port.
    let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
    relay
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let at = relay.local_addr().unwrap();
    let source = SocketAddr::from(([127, 0, 0, 1], server.port()));
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let relaying = std::thread::spawn(move || {
        let (mut input, mut buf) = (None, vec![0u8; 65_536]);
        while !stopped.load(Ordering::Relaxed) {
            let Ok((n, from)) = relay.recv_from(&mut buf) else {
                continue;
            };
            let to = if from == source {
                input
            } else {
                input = Some(from);
                Some(source)
            };
            if let Some(to) = to {
                let _ = relay.send_to(&buf[..n], to);
            }
        }
    });
    let input = Input::open(InputConfig {
        transports: vec![Transport::Link],
        link: Some(crate::link::LinkConfig::ephemeral()),
        ..InputConfig::new(&at.to_string())
    })
    .unwrap();
    // The first state that `wanted` takes, within `wait`.
    let state = |wait: Duration, wanted: fn(&ConnectionState) -> bool| {
        let end = Instant::now() + wait;
        while Instant::now() < end {
            if let Some(InputEvent::State(s)) = input.recv(Duration::from_millis(50))
                && wanted(&s)
            {
                return Some(s);
            }
        }
        None
    };
    let lost = |s: &ConnectionState| matches!(s, ConnectionState::Lost(_));
    assert!(
        state(Duration::from_secs(10), |s| matches!(
            s,
            ConnectionState::Connected(_)
        ))
        .is_some()
    );
    assert!(state(Duration::from_millis(2500), lost).is_none());
    stop.store(true, Ordering::Relaxed);
    relaying.join().unwrap();
    match state(Duration::from_secs(5), lost) {
        Some(ConnectionState::Lost(why)) => assert!(why.contains("no answer"), "{why}"),
        _ => panic!("not lost within 5 s"),
    }
}

/// Told that the program sending the source ended, the input gives its session up at once;
/// without a session there is nothing to lose.
#[test]
fn a_source_said_to_have_ended_is_lost_at_once() {
    let mut w = worker();
    let mut retry_at = None;
    w.on_command(Command::SourceEnded, &mut retry_at);
    assert!(w.pending_lost.is_none());
    let (c, _peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    w.on_command(Command::SourceEnded, &mut retry_at);
    assert!(w.pending_lost.is_some() && w.conns.is_empty());
}

/// The control connection gives up on data left unacknowledged: the
/// input's own reports kept keepalive from probing a source that vanished.
#[cfg(target_os = "linux")]
#[test]
fn the_control_connection_gives_up_on_unacknowledged_data() {
    let mut w = worker();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let (_peer, _) = l.accept().unwrap();
    w.start_session(addr, sock, None).unwrap();
    let s = socket2::SockRef::from(&w.conns[&w.active]);
    assert_eq!(s.tcp_user_timeout().unwrap(), Some(CONTROL_USER_TIMEOUT));
}

/// An announcement of groups that can't be joined on the interface the tests set.
const UNJOINABLE: &str = concat!(
    r#"<ndi_multicast_v2><stream type="vmchq" address="239.255.0.1:0" id="1"/>"#,
    r#"<stream type="vmclq" address="239.255.0.2:0" id="2"/>"#,
    r#"<stream type="amc" address="239.255.0.3:0" id="3"/></ndi_multicast_v2>"#
);

/// A worker taking multicast on an interface this machine doesn't have, in a session.
fn unjoinable_worker() -> (Worker, TcpStream) {
    let mut w = worker_with(vec![Transport::Multicast]);
    w.cfg.interface = Some(Ipv4Addr::new(192, 0, 2, 1)); // TEST-NET-1
    let (c, peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    (w, peer)
}

/// The `ndi_enabled_streams` a new session of `w` asks for.
fn enabled_streams(w: &mut Worker) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let (peer, _) = l.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    w.start_session(addr, sock, None).unwrap();
    let mut r = io::BufReader::new(peer);
    std::iter::from_fn(|| read_frame(&mut r, &Limits::default()).ok().flatten())
        .map(|f| String::from_utf8_lossy(&f.payload).into_owned())
        .find(|x| x.starts_with("<ndi_enabled_streams"))
        .expect("the stream request")
}

/// A multicast join that fails ends the session with an error, and the next sessions ask
/// for unicast: the sender sent to the groups only, and the input stayed
/// connected with nothing.
#[test]
fn a_failed_multicast_join_ends_the_session_and_the_next_asks_for_unicast() {
    let (mut w, _peer) = unjoinable_worker();
    let first = enabled_streams(&mut w);
    assert!(first.contains("video_multicast_v2"), "{first}");
    w.join_multicast(UNJOINABLE);
    assert!(w.pending_lost.is_some(), "the session is lost");
    assert!(w.conns.is_empty(), "and ended, so the reconnect starts");
    let errors = errors(&w);
    assert!(
        errors.iter().any(|e| e.contains("multicast join failed")),
        "{errors:?}"
    );
    let next = enabled_streams(&mut w);
    assert!(!next.contains("multicast"), "{next}");
}

/// Groups joined that nothing comes from (the source sends them on another network) count as
/// failed after a while: the session ends with an error and the next asks for unicast. Not
/// while the source says it sends nothing the input takes, nor once something came.
#[test]
fn silent_multicast_groups_end_the_session_and_the_next_asks_for_unicast() {
    // (A group and a port nobody sends to.)
    let port = std::net::UdpSocket::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let announced = format!(
        r#"<ndi_multicast_v2><stream type="vmchq" address="239.255.77.1:{port}" id="1"/></ndi_multicast_v2>"#
    );
    let joined = || {
        let mut w = worker_with(vec![Transport::Multicast]);
        let (c, peer) = tcp_pair();
        w.conns.insert(1, c);
        w.active = 1;
        w.join_multicast(&announced);
        w.multicast.is_some().then_some((w, peer))
    };
    let Some((mut w, _peer)) = joined() else {
        idn_common::testing::skip("network", "no multicast on this machine");
        return;
    };
    let long_ago = || Instant::now().checked_sub(MULTICAST_SILENT);
    w.look_after_groups();
    assert!(w.pending_lost.is_none(), "it has its time");
    w.mc_joined.as_mut().unwrap().silent = long_ago();
    w.group_sent(0, Some(0));
    w.look_after_groups();
    assert!(w.pending_lost.is_none(), "the source sends nothing");
    w.mc_joined.as_mut().unwrap().silent = long_ago();
    w.group_sent(25, Some(0));
    w.look_after_groups();
    assert!(w.pending_lost.is_some() && w.conns.is_empty());
    let errors = errors(&w);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("nothing came by multicast")),
        "{errors:?}"
    );
    let next = enabled_streams(&mut w);
    assert!(!next.contains("multicast"), "{next}");

    // Sound alone, to an input that takes pictures too and to one that doesn't (which misses
    // no pictures: with those alone sent it waits on).
    for pictures in [true, false] {
        let (mut w, _peer) = joined().unwrap();
        w.cfg.receive_video = pictures;
        w.mc_joined.as_mut().unwrap().silent = long_ago();
        w.group_sent(if pictures { 0 } else { 25 }, Some(0));
        w.look_after_groups();
        assert!(w.pending_lost.is_none(), "nothing sent that it takes");
        w.mc_joined.as_mut().unwrap().silent = long_ago();
        w.group_sent(0, Some(50));
        w.look_after_groups();
        assert!(w.pending_lost.is_some() && w.conns.is_empty(), "{pictures}");
    }

    let (mut w, _peer) = joined().unwrap();
    w.mc_joined.as_mut().unwrap().silent = long_ago();
    w.group_heard("control");
    w.look_after_groups();
    assert!(w.pending_lost.is_none(), "it still comes another way");
    w.group_heard("multicast");
    assert!(w.mc_joined.as_ref().unwrap().silent.is_none());
    w.look_after_groups();
    assert!(w.pending_lost.is_none() && w.conns.len() == 1);
}

/// Silent groups, then nothing without them either: it is the source that sends nothing. From
/// one that says what it sends, the input goes back to multicast and stays there; once it says
/// it sends, be it sound alone, its groups are judged again. With media coming by unicast, or a
/// source that doesn't say, it stays with unicast.
#[test]
fn a_source_that_sends_nothing_is_received_by_multicast_again() {
    let in_session = |w: &mut Worker| {
        let (c, peer) = tcp_pair();
        w.conns.insert(1, c);
        w.active = 1;
        peer
    };
    let Some(long_ago) = Instant::now().checked_sub(MULTICAST_SILENT) else {
        return;
    };
    let given_up = || {
        let mut w = worker_with(vec![Transport::Multicast]);
        w.mc_failed = Some(Instant::now());
        w.mc_doubt = multicast::Doubt::Trying;
        w
    };
    let tells = || crate::ext::Active::negotiate(Some("stats/1"));
    let mut w = given_up();
    let _peer = in_session(&mut w);
    w.ext = tells();
    w.started = Instant::now();
    w.look_after_groups();
    assert!(w.pending_lost.is_none(), "it has its time");
    w.started = long_ago;
    w.look_after_groups();
    assert!(w.pending_lost.take().is_some() && w.conns.is_empty());
    assert!(w.mc_failed.is_none() && w.mc_doubt == multicast::Doubt::Source);
    let next = enabled_streams(&mut w);
    assert!(next.contains("video_multicast_v2"), "{next}");
    // (A group nobody sends to.)
    w.join_multicast(concat!(
        r#"<ndi_multicast_v2><stream type="vmchq" address="239.255.77.2:29999" id="1"/>"#,
        "</ndi_multicast_v2>"
    ));
    if w.mc_joined.is_some() {
        w.ext = tells();
        w.mc_joined.as_mut().unwrap().silent = Some(long_ago);
        w.look_after_groups();
        assert!(w.pending_lost.is_none(), "not judged again");
        w.group_sent(0, Some(25));
        w.look_after_groups();
        assert!(w.pending_lost.is_none(), "its time from the first sound on");
        w.mc_joined.as_mut().unwrap().silent = Some(long_ago);
        w.look_after_groups();
        assert!(w.pending_lost.is_some() && w.mc_doubt == multicast::Doubt::Trying);
    } else {
        idn_common::testing::skip("network", "no multicast on this machine");
    }

    let mut w = given_up();
    let _peer = in_session(&mut w);
    w.ext = tells();
    w.started = long_ago;
    w.group_heard("tcp");
    w.look_after_groups();
    assert!(w.pending_lost.is_none() && w.mc_failed.is_some());

    let mut w = given_up();
    let _peer = in_session(&mut w);
    w.started = long_ago;
    w.look_after_groups();
    assert!(w.pending_lost.is_none() && w.conns.len() == 1);
    assert!(w.mc_failed.is_some() && w.mc_doubt == multicast::Doubt::Trying);
}

/// A rejoin for another quality that fails keeps the groups joined.
#[test]
fn a_failed_rejoin_for_another_quality_keeps_the_groups_joined() {
    let (mut w, _peer) = unjoinable_worker();
    // An endpoint standing for the groups joined at full quality.
    let u = trx::UdpUnicast::start(
        0,
        0,
        Limits::default(),
        trx::Allowed::default(),
        w.intake.sink.clone(),
        Arc::default(),
        false,
    )
    .unwrap();
    w.multicast = Some(u.endpoint);
    w.mc_announcement = Some(UNJOINABLE.to_owned());
    w.video.quality = "low";
    w.join_multicast(UNJOINABLE);
    assert!(w.multicast.is_some(), "the groups joined stay");
    assert!(w.pending_lost.is_none());
    assert_eq!(w.conns.len(), 1);
}

/// With a decoder that reorders pictures (B-frames), each picture finds its own header
///: the later access units' headers were thrown away, and with them one
/// picture in three.
#[test]
fn reordered_pictures_find_their_own_headers() {
    let mut w = worker();
    let header = |pts: i64| VideoHeader {
        fourcc: *b"H264",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: 0,
        stream: 1,
        timecode: pts,
        timestamp: pts,
        metadata: None,
    };
    // Decoded as I0 P3 B1 B2 P6 ...
    for pts in [0, 3, 1, 2, 6] {
        w.codec_meta
            .push_back((pts, header(pts), "quic", Instant::now()));
    }
    let plane = |n: usize| Plane {
        width: n,
        height: n,
        data: vec![128; n * n],
    };
    // ... shown as I0 B1 B2 P3.
    for pts in [0, 1, 2, 3] {
        let p = crate::codec::Decoded {
            width: 2,
            height: 2,
            planes: vec![plane(2), plane(1), plane(1)],
            full_range: None,
            matrix: None,
            pts: Some(pts),
            ..Default::default()
        };
        w.decoded(Codec::H264, Ok(Ok(Some(p))), None);
    }
    let shown: Vec<i64> = w
        .queue
        .q
        .lock_ok()
        .iter()
        .filter_map(|e| match e {
            InputEvent::Video(v) => Some(v.header.timecode),
            _ => None,
        })
        .collect();
    assert_eq!(shown, [0, 1, 2, 3]);
    let left: Vec<i64> = w.codec_meta.iter().map(|m| m.0).collect();
    assert_eq!(left, [6], "P6's header waits for its picture");
}

/// A secure QUIC stream with a wrong media token is said and ends nothing: another
/// machine of the site could end the session whenever it liked.
#[test]
fn a_wrong_secure_quic_token_leaves_the_session() {
    let mut w = worker();
    let (c, _peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    let epoch = w.intake.media_epoch.load(Ordering::Relaxed);
    let lost = w.handle(Incoming::Media(
        MediaKind::Video,
        crate::squic::WRONG_TOKEN,
        Err(FrameError::BadText),
        epoch,
    ));
    assert!(lost.is_none());
    assert_eq!((w.conns.len(), w.active), (1, 1));
    let said = |e: &InputEvent| matches!(e, InputEvent::Error(m) if m.contains("wrong session"));
    assert!(w.queue.q.lock_ok().iter().any(said));
}

/// Only the session's sender's QUIC connection is watched for going silent:
/// any host's idle connection ended the session.
#[test]
fn only_the_senders_quic_connection_ends_the_session_when_idle() {
    let mut w = worker();
    let epoch = w.intake.media_epoch.load(Ordering::Relaxed);
    *w.intake.sender_ip.lock_ok() = Some(([10, 0, 0, 1].into(), epoch));
    let (c, _peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    let idle = |a| Incoming::Quic(QEvent::Closed(a, "idle timeout".into()));
    let stranger = SocketAddr::from(([10, 0, 0, 2], 5000));
    assert!(
        w.handle(Incoming::Quic(QEvent::Connected(stranger)))
            .is_none()
    );
    assert_eq!(w.quic_peer, None);
    assert!(
        w.handle(idle(stranger)).is_none(),
        "a stranger's idle connection"
    );
    assert_eq!(w.conns.len(), 1);
    let sender = SocketAddr::from(([10, 0, 0, 1], 6000));
    assert!(
        w.handle(Incoming::Quic(QEvent::Connected(sender)))
            .is_none()
    );
    assert_eq!(w.quic_peer, Some(sender));
    assert!(w.handle(idle(sender)).is_some(), "the sender's went silent");
    assert!(w.conns.is_empty());
}

/// Which ways a session takes media by: any in the clear, only its own when encrypted. The
/// fallback to the control connection is said once.
#[test]
fn an_encrypted_session_takes_media_by_its_own_ways_only() {
    let taken = |w: &mut Worker| {
        [
            "control",
            "squic",
            "quic",
            "udp",
            "tcp",
            "multicast",
            "link",
        ]
        .into_iter()
        .filter(|via| w.takes_media_by(via))
        .collect::<Vec<_>>()
    };
    let mut w = worker();
    assert_eq!(taken(&mut w).len(), 7, "in the clear, whatever the way");
    w.secure = true;
    assert_eq!(taken(&mut w), ["control", "squic"]);
    assert!(errors(&w).is_empty(), "secure QUIC was not offered");
    w.squic_offered = true;
    assert_eq!(taken(&mut w), ["control", "squic"]);
    assert_eq!(taken(&mut w), ["control", "squic"]);
    assert_eq!(errors(&w).len(), 1, "the fallback is said once");
    assert!(w.queue.stats.lock_ok().secure_fallback);
}

/// The worker's wait is 50 ms, or up to the moment a held multicast message is due.
#[test]
fn the_worker_wakes_up_for_a_held_message() {
    let mut w = worker();
    assert_eq!(w.longest_wait(), Duration::from_millis(50));
    let msg = || Frame {
        kind: kind::VIDEO,
        scrambled: false,
        version: 0,
        ext: Vec::new(),
        payload: Vec::new(),
    };
    w.mc_seq[0].push(1, msg(), Duration::from_millis(10));
    // 2 lost: 3 waits for it.
    w.mc_seq[0].push(3, msg(), Duration::from_millis(10));
    assert!(w.longest_wait() <= Duration::from_millis(10));
}

/// In a wall, the worker looks often enough while a source is connected for a short stop of
/// the program to be seen; with none it has nothing to look for.
#[test]
fn a_walls_worker_looks_often_while_a_source_is_connected() {
    use crate::sync::{LOOK_SOON, Receiver, SyncConfig, SyncDelay};
    let mut w = worker();
    w.sync = Some(Receiver::new(SyncConfig::new("g", SyncDelay::Auto)));
    assert_eq!(w.longest_wait(), Duration::from_millis(50));
    let (ours, _theirs) = tcp_pair();
    w.conns.insert(1, ours);
    assert_eq!(w.longest_wait(), LOOK_SOON);
    w.sync = None;
    assert_eq!(w.longest_wait(), Duration::from_millis(50));
}

/// Where the source's sound leaves the connection for the rings (§E.26), the rings' blocks
/// wait for the last one it sent over the connection, and not for ever (they overtook it).
#[test]
fn ring_sound_waits_for_the_connections_last_block() {
    let with_rings = || {
        let ring =
            crate::machine::Ring::create("idn-test-s", 4096, crate::machine::AUDIO_SLOTS).unwrap();
        for seq in 1..=3u64 {
            let tc = seq as i64 * 100;
            assert!(crate::machine::put_sound(
                &ring,
                seq,
                48_000,
                tc,
                tc,
                &[vec![0.5f32; 32]],
                None,
                None
            ));
        }
        let mut w = worker();
        w.session.machine = Some(MachineIn {
            control: String::new(),
            generation: "1".into(),
            epoch: 1,
            #[cfg(feature = "gpu")]
            host: None,
            pic: None,
            sound: Some(ring),
            from: (None, None),
            seen: (0, 2),
            held: None,
            behind: false,
            copying: None,
            stop: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "gpu")]
            gpu: None,
        });
        w
    };
    let heard = |w: &Worker| -> Vec<i64> {
        let q = w.queue.q.lock_ok();
        q.iter()
            .filter_map(|e| match e {
                InputEvent::Audio(a) => Some(a.header.timecode),
                _ => None,
            })
            .collect()
    };
    let from = |w: &mut Worker, after: &str| {
        let xml = format!(r#"<x_idn_machine_from gen="1" sound="2"{after}/>"#);
        w.on_machine_from(&control::parse_element(&xml).unwrap());
    };
    // The connection's last block (100) isn't in: held, a later one too, then all in order.
    let mut w = with_rings();
    from(&mut w, r#" sound_after="100""#);
    assert!(w.longest_wait() <= RING_SOUND_WAIT);
    // (Longer here: a busy test machine.)
    let held = w.session.machine.as_mut().unwrap().held.as_mut().unwrap();
    held.until += Duration::from_secs(60);
    w.machine_item(1, true, 3);
    w.release_ring_sound(false);
    assert_eq!(heard(&w), [] as [i64; 0]);
    w.session.source.last_audio = Some(AudioHeader {
        fourcc: crate::media::FOURCC_IDF3,
        samples: 32,
        channels: 1,
        sample_rate: 48_000,
        timecode: 100,
        timestamp: 100,
        metadata: None,
        account: None,
    });
    w.release_ring_sound(false);
    assert_eq!(heard(&w), [200, 300]);
    // It never comes: not waited for longer than that.
    let mut w = with_rings();
    from(&mut w, r#" sound_after="100""#);
    std::thread::sleep(RING_SOUND_WAIT);
    w.release_ring_sound(false);
    assert_eq!(heard(&w), [200]);
    // A source that doesn't say: at once.
    let mut w = with_rings();
    from(&mut w, "");
    assert_eq!(heard(&w), [200]);
}

/// A worker that takes pictures from a source's ring on this machine, from the first one on.
fn worker_on_a_picture_ring(skip_late: bool) -> Worker {
    let mut w = worker();
    w.cfg.skip_late = skip_late;
    let need = crate::machine::PIC_HEAD + 16 * 8 * 2;
    let ring = crate::machine::Ring::create("idn-test-p", need, crate::machine::PIC_SLOTS);
    w.session.machine = Some(MachineIn {
        control: String::new(),
        generation: "1".into(),
        epoch: 1,
        #[cfg(feature = "gpu")]
        host: None,
        pic: Some(ring.unwrap()),
        sound: None,
        from: (Some(1), None),
        seen: (0, 0),
        held: None,
        behind: false,
        copying: None,
        stop: Arc::new(AtomicBool::new(false)),
        #[cfg(feature = "gpu")]
        gpu: None,
    });
    w
}

/// The source writes picture `seq` into that ring.
fn write_picture(w: &Worker, seq: u64) {
    let plane = |width: usize| Plane {
        width,
        height: 8,
        data: vec![128; width * 8],
    };
    let parts = crate::machine::Parts {
        fourcc: Fourcc::Shq2,
        width: 16,
        height: 8,
        frame_rate: (60, 1),
        timecode: seq as i64,
        timestamp: seq as i64,
        planes: &[plane(16), plane(8), plane(8)],
        precise: None,
        high_precision: false,
        metadata: None,
        gpu: None,
        gpu_depth: crate::picture::Depth::Eight,
        gpu_only: false,
    };
    let ring = w.session.machine.as_ref().unwrap().pic.as_ref().unwrap();
    assert!(crate::machine::put_picture(ring, seq, &parts));
}

/// 600 pictures, one every `every` ms, each taking `copy` ms to copy out of the ring: how many
/// were handed over, and the longest time in ms without one. (On pretend time: what the source
/// writes while one is copied is in the ring before that copy is asked for, which finds its
/// slot written over just the same.)
fn taken_from_the_ring(skip_late: bool, every: u64, copy: u64) -> (usize, u64) {
    const PICTURES: u64 = 600;
    let mut w = worker_on_a_picture_ring(skip_late);
    let (mut waiting, mut told, mut written) = (VecDeque::new(), 0, 0);
    let (mut now, mut last, mut longest) = (every, every, 0);
    loop {
        while told < PICTURES && (told + 1) * every <= now {
            told += 1;
            waiting.push_back(told);
        }
        let Some(seq) = waiting.pop_front() else {
            if told == PICTURES {
                break;
            }
            now = (told + 1) * every;
            continue;
        };
        w.tx.video_waiting.store(waiting.len(), Ordering::Relaxed);
        while written < PICTURES && (written + 1) * every <= now + copy {
            written += 1;
            write_picture(&w, written);
        }
        let before = w.queue.stats.lock_ok().clone();
        w.machine_item(1, false, seq);
        let after = w.queue.stats.lock_ok().clone();
        // (One passed over, or gone before its copy began, takes no time.)
        let there = (seq + crate::machine::PIC_SLOTS as u64) * every > now;
        if after.ring.passed == before.ring.passed && there {
            now += copy;
        }
        if after.video > before.video {
            longest = longest.max(now - last);
            last = now;
        }
    }
    longest = longest.max(now - last);
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!(
        st.video + st.ring.gone + st.ring.passed,
        PICTURES as usize,
        "each counted once: {st:?}"
    );
    (st.video, longest)
}

/// Copies out of a source's ring that take longer than the source takes from picture to
/// picture: as many pictures are shown as there is time to copy, and none for no longer than a
/// few of them take, whether late ones are skipped or not.
#[test]
fn a_ring_too_fast_to_copy_still_shows_pictures() {
    for skip_late in [false, true] {
        // In time: every one.
        assert_eq!(taken_from_the_ring(skip_late, 26, 20).0, 600);
        for (copy, least, gap) in [(28, 480, 120), (60, 100, 250), (75, 90, 320)] {
            let (shown, longest) = taken_from_the_ring(skip_late, 26, copy);
            assert!(
                shown >= least && longest <= gap,
                "skip_late {skip_late}, {copy} ms: {shown} shown, {longest} ms without one"
            );
        }
    }
}

/// A picture copied out of a source's ring is handed over though a newer one came while it
/// was copied; only before the copy is it passed over for that one.
#[test]
fn a_picture_copied_from_the_ring_is_shown() {
    let mut w = worker_on_a_picture_ring(true);
    write_picture(&w, 1);
    let ring = w.session.machine.as_ref().unwrap().pic.as_ref().unwrap();
    let copied = crate::machine::get_picture(ring, 1, false).expect("there");
    w.tx.video_waiting.store(1, Ordering::Relaxed);
    w.machine_picture(1, copied);
    assert_eq!(w.queue.stats.lock_ok().video, 1);
    write_picture(&w, 2);
    w.machine_item(1, false, 2);
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!((st.video, st.late, st.ring.passed), (1, 1, 1));
}

/// Pictures the watcher never told of, the ring being past them as it looked, are counted as
/// gone; not those before the source's pictures left the connection.
#[test]
fn pictures_gone_before_anyone_looked_are_counted() {
    let mut w = worker_on_a_picture_ring(false);
    w.session.machine.as_mut().unwrap().from.0 = Some(4);
    (1..=9).for_each(|seq| write_picture(&w, seq));
    w.machine_item(1, false, 2);
    assert_eq!(w.queue.stats.lock_ok().ring, RingFigures::default());
    w.machine_item(1, false, 6);
    w.machine_item(1, false, 9);
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!((st.video, st.ring.gone), (2, 4), "4, 5, 7 and 8");
    assert_eq!((st.dropped, st.video_dropped), (4, 4));
}

/// A worker that takes sound from a source's ring on this machine, from block `from` on, as
/// the source has just written block `last`.
fn worker_on_a_sound_ring(from: u64, last: u64) -> Worker {
    let mut w = worker();
    let slots = crate::machine::AUDIO_SLOTS;
    let ring = crate::machine::Ring::create("idn-test-g", 4096, slots).unwrap();
    for seq in 1..=last {
        let (tc, sound) = (seq as i64, [vec![0.5f32; 32]]);
        let put = crate::machine::put_sound(&ring, seq, 48_000, tc, tc, &sound, None, None);
        assert!(put);
    }
    w.session.machine = Some(MachineIn {
        control: String::new(),
        generation: "1".into(),
        epoch: 1,
        #[cfg(feature = "gpu")]
        host: None,
        pic: None,
        sound: Some(ring),
        from: (None, Some(from)),
        seen: (0, 0),
        held: None,
        behind: false,
        copying: None,
        stop: Arc::new(AtomicBool::new(false)),
        #[cfg(feature = "gpu")]
        gpu: None,
    });
    w
}

/// Blocks of sound the watcher never told of, the ring being past them as it looked, are
/// counted as dropped, once: not those before the source's sound left the connection, and no
/// other time where the rings' first sound is held.
#[test]
fn sound_gone_before_anyone_looked_is_counted() {
    let counted = |w: &Worker| {
        let st = w.queue.stats.lock_ok().clone();
        assert_eq!((st.video_dropped, st.ring), (0, RingFigures::default()));
        (st.audio, st.dropped)
    };
    let mut w = worker_on_a_sound_ring(4, 100);
    w.machine_item(1, true, 2);
    assert_eq!(counted(&w), (0, 0));
    w.machine_item(1, true, 40);
    w.machine_item(1, true, 41);
    w.machine_item(1, true, 50);
    assert_eq!(counted(&w), (3, 36 + 8), "4 to 39, and 42 to 49");
    // Held until the connection's last block is in, then handed over.
    let mut w = worker_on_a_sound_ring(40, 100);
    w.session.machine.as_mut().unwrap().held = Some(HeldSound {
        after: 7,
        until: Instant::now() + Duration::from_secs(60),
        blocks: Vec::new(),
    });
    w.machine_item(1, true, 40);
    w.machine_item(1, true, 45);
    assert_eq!(counted(&w), (0, 4));
    w.release_ring_sound(true);
    assert_eq!(counted(&w), (2, 4));
    // Told only now where the sound left the connection: the ring is past the first ones.
    let mut w = worker_on_a_sound_ring(0, 100);
    let m = w.session.machine.as_mut().unwrap();
    (m.from, m.seen) = ((None, None), (0, 100));
    let xml = r#"<x_idn_machine_from gen="1" sound="30"/>"#;
    w.on_machine_from(&control::parse_element(xml).unwrap());
    assert_eq!(counted(&w), (64, 7), "30 to 36");
}

/// An input held up for 300 ms loses none of the source's sound in blocks of 32 samples: the
/// ring holds 500 ms, and the offer says with how many slots.
#[test]
fn sound_written_while_the_input_is_held_up_is_all_there() {
    use crate::machine::{Control, Ring, offer_xml, put_sound, sound_slots};
    const BLOCKS: u64 = 450;
    let source = Control::create().unwrap();
    let ring = Ring::create("idn-test-t", 4096, sound_slots(32, 48_000)).unwrap();
    let offer = offer_xml(1, &source, None, Some(&ring), "");
    let mut w = worker();
    let (ours, _theirs) = tcp_pair();
    w.conns.insert(1, ours);
    w.active = 1;
    w.on_text(&Frame::text(kind::CONTROL, 0, &offer), Some(1));
    let from = r#"<x_idn_machine_from gen="1" sound="1"/>"#;
    w.on_machine_from(&control::parse_element(from).unwrap());
    // All of them while nobody here looks.
    for seq in 1..=BLOCKS {
        let (tc, sound) = (seq as i64, [vec![0.5f32; 32]]);
        let put = put_sound(&ring, seq, 48_000, tc, tc, &sound, None, None);
        assert!(put);
    }
    source.publish(true, BLOCKS);
    loop {
        let (_, m) = (w.rx.came_in)
            .recv_timeout(Duration::from_secs(10))
            .expect("told by the watcher");
        if let Incoming::Machine(epoch, true, seq) = m {
            w.machine_item(epoch, true, seq);
            if seq == BLOCKS {
                break;
            }
        }
    }
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!((st.audio, st.dropped), (BLOCKS as usize, 0));
}

/// A sound ring offered without the number of its slots, or with one no ring has, is refused:
/// its blocks couldn't be found. Beside no sound ring the number counts for nothing, and how
/// many blocks the watcher tells of at once stays limited.
#[test]
fn a_sound_ring_is_taken_only_with_its_slots() {
    use crate::machine::{AUDIO_SLOTS, Control, Ring, offer_xml};
    const NEWEST: u64 = 5_000;
    let source = Control::create().unwrap();
    let ring = Ring::create("idn-test-u", 4096, AUDIO_SLOTS).unwrap();
    let offer = offer_xml(1, &source, None, Some(&ring), "");
    let replaced = |offer: &str, attribute: String, by: &str| {
        assert!(offer.contains(&attribute), "{offer}");
        offer.replace(&attribute, by)
    };
    let slots = |by: &str| replaced(&offer, format!(r#" audio_slots="{AUDIO_SLOTS}""#), by);
    let wrong = slots(r#" audio_slots="4000000000""#);
    let no_ring = replaced(&wrong, format!(r#" audio_ring="{}""#, ring.name()), "");
    for (offer, taken) in [
        (&offer, true),
        (&slots(""), false),
        (&slots(r#" audio_slots="0""#), false),
        (&wrong, false),
        (&no_ring, true),
    ] {
        let mut w = worker();
        let (ours, mut theirs) = tcp_pair();
        theirs
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        w.conns.insert(1, ours);
        w.active = 1;
        w.on_text(&Frame::text(kind::CONTROL, 0, offer), Some(1));
        assert_eq!(w.session.machine.is_some(), taken, "{offer}");
        let answer = read_frame(&mut theirs, &Limits::default());
        let answer = answer.unwrap().expect("an answer");
        let said = control::parse_element(answer.text_payload().unwrap()).unwrap();
        let want = ["x_idn_machine_no", "x_idn_machine_ok"][usize::from(taken)];
        assert_eq!(said.name, want, "{offer}");
        if offer == &no_ring {
            source.publish(true, NEWEST);
            let (_, m) = (w.rx.came_in)
                .recv_timeout(Duration::from_secs(10))
                .expect("told by the watcher");
            let Incoming::Machine(_, true, first) = m else {
                panic!("not a block's number");
            };
            assert_eq!(first, NEWEST + 1 - AUDIO_SLOTS as u64);
        }
    }
}

/// A source's rings that nothing here can watch are refused, as ones that can't be opened are:
/// taken, its sound would leave the connection and nobody read it.
#[test]
fn rings_without_a_watcher_are_refused() {
    let source = crate::machine::Control::create().unwrap();
    let slots = crate::machine::AUDIO_SLOTS;
    let ring = crate::machine::Ring::create("idn-test-w", 4096, slots).unwrap();
    let offer = crate::machine::offer_xml(1, &source, None, Some(&ring), "");
    for watched in [true, false] {
        let mut w = worker();
        let (ours, mut theirs) = tcp_pair();
        theirs
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        w.conns.insert(1, ours);
        w.active = 1;
        NO_THREAD.set(!watched);
        w.on_text(&Frame::text(kind::CONTROL, 0, &offer), Some(1));
        assert_eq!(w.session.machine.is_some(), watched);
        let answer = read_frame(&mut theirs, &Limits::default());
        let answer = answer.unwrap().expect("an answer");
        let said = answer.text_payload().unwrap();
        let name = control::parse_element(said).unwrap().name;
        let want = if watched {
            "x_idn_machine_ok"
        } else {
            "x_idn_machine_no"
        };
        assert_eq!(name, want);
    }
}

/// A picture of the ring that finds the worker's inbox full is counted once: as gone, by the
/// next one's number.
#[test]
fn a_ring_picture_a_full_inbox_refuses_is_counted_once() {
    let mut w = worker_on_a_picture_ring(false);
    (1..=3).for_each(|seq| write_picture(&w, seq));
    w.machine_item(1, false, 1);
    w.tx.video_waiting
        .store(MAX_VIDEO_WAITING, Ordering::Relaxed);
    w.tx.send(Incoming::Machine(1, false, 2)).unwrap();
    assert!(w.rx.came_in.try_recv().is_err(), "refused");
    w.tx.video_waiting.store(0, Ordering::Relaxed);
    w.machine_item(1, false, 3);
    let st = w.queue.stats.lock_ok().clone();
    assert_eq!((st.video, st.late, st.ring.gone), (2, 0, 1));
}

/// Multicast messages held for a lost one go with their session: they
/// were released into the next source's session as its first pictures.
#[test]
fn held_multicast_messages_go_with_their_session() {
    let mut w = worker();
    let held = |w: &Worker| w.mc_seq.iter().filter_map(|q| q.next_deadline()).count();
    let hold = |w: &mut Worker| {
        let msg = || Frame {
            kind: kind::VIDEO,
            scrambled: false,
            version: 0,
            ext: Vec::new(),
            payload: Vec::new(),
        };
        let wait = Duration::from_secs(1);
        w.mc_seq[0].push(1, msg(), wait);
        // 2 lost: 3 waits for it.
        w.mc_seq[0].push(3, msg(), wait);
        assert_eq!(held(&*w), 1);
    };
    hold(&mut w);
    w.end_session();
    assert_eq!(held(&w), 0, "dropped as the session ends");
    hold(&mut w);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let (_peer, _) = l.accept().unwrap();
    w.start_session(addr, sock, None).unwrap();
    assert_eq!(held(&w), 0, "dropped as the next session starts");
}

/// A picture comes in by `via` with the time stamp `ts`, `ms` after `start`; whether it is
/// handed over.
fn shown_at(w: &mut Worker, ts: i64, via: &'static str, start: Instant, ms: u64) -> bool {
    let plane = |n: usize| Plane {
        width: n,
        height: 2,
        data: vec![16; n * 2],
    };
    let picture = Picture {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 2,
        height: 2,
        format: crate::shq::Format::New,
        quality: 90,
        short_dc: false,
        high_precision: false,
        planes: vec![plane(2), plane(1), plane(1)],
        precise: None,
        coefficients: None,
    };
    let vh = VideoHeader {
        fourcc: *b"SHQ2",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: 0,
        stream: 1,
        timecode: 0,
        timestamp: ts,
        metadata: None,
    };
    let received = start + Duration::from_millis(ms);
    let (color, rgb) = (Default::default(), Default::default());
    w.deliver(vh, picture, None, color, rgb, via, received);
    let events = w.queue.q.lock_ok().take_all();
    events
        .into_iter()
        .any(|e| matches!(e, InputEvent::Video(_)))
}

/// After a change of way the pictures overtaken go, for 2 s at most: a source whose time stamps
/// stand still is shown again then, one that leaves them unset at once.
#[test]
fn a_change_of_way_never_loses_the_pictures_for_good() {
    let start = Instant::now();
    for unset in [0, i64::MAX] {
        let mut w = worker();
        assert!(shown_at(&mut w, unset, "tcp", start, 0));
        assert!(shown_at(&mut w, unset, "machine", start, 33), "{unset}");
        assert!(shown_at(&mut w, unset, "machine", start, 66), "{unset}");
    }
    const AT: i64 = 50_000_000;
    let mut w = worker();
    assert!(shown_at(&mut w, AT, "tcp", start, 0));
    assert!(shown_at(&mut w, AT, "tcp", start, 33), "the same way");
    assert!(!shown_at(&mut w, AT, "machine", start, 1_000));
    assert!(!shown_at(&mut w, AT, "machine", start, 2_900));
    assert!(shown_at(&mut w, AT, "machine", start, 3_000));
    assert!(shown_at(&mut w, AT, "machine", start, 3_033));
    // The time counts anew after a picture handed over.
    assert!(!shown_at(&mut w, AT, "tcp", start, 9_000));
    assert!(shown_at(&mut w, AT + 1, "tcp", start, 9_033));
    assert!(!shown_at(&mut w, AT, "machine", start, 11_500));
}

/// Time stamps as far apart as they can be are a clock set back, not a picture overtaken (the
/// difference overflowed).
#[test]
fn absurd_time_stamps_are_compared_without_overflow() {
    let mut w = worker();
    let start = Instant::now();
    assert!(shown_at(&mut w, i64::MAX, "tcp", start, 0));
    assert!(shown_at(&mut w, i64::MIN, "machine", start, 33));
    assert!(shown_at(&mut w, i64::MAX, "tcp", start, 66));
}

/// What is held for its moment is handed over while the input tries to connect, on each of the
/// waits: for a link and TCP, and for a source that says nothing as the encryption is settled.
#[test]
fn held_frames_go_out_while_the_input_connects() {
    use crate::sync::{Receiver, SyncConfig, SyncDelay};
    let hold = |w: &mut Worker| {
        w.sync = Some(Receiver::new(SyncConfig::new("g", SyncDelay::Millis(200))));
        let held = InputEvent::Error("held".into());
        w.present(held, true, 0, None, 0, Instant::now());
        assert!(!errors(w).contains(&"held".to_owned()));
    };
    let shown = |w: &Worker| errors(w).contains(&"held".to_owned());

    // (Nothing but the wait's own hand-over ends it early.)
    let mut w = worker();
    hold(&mut w);
    let handed = w.queue.clone();
    let out = w.meanwhile(move || {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            let q = handed.q.lock_ok();
            if q.iter().any(|e| matches!(e, InputEvent::Error(_))) {
                return true;
            }
            drop(q);
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    });
    assert!(out, "while it worked");

    // A port that takes the link's packets and answers none; nothing listens for TCP.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let cfg = InputConfig {
        transports: vec![Transport::Link],
        link: Some(crate::link::LinkConfig::ephemeral()),
        ..InputConfig::new("HOST (Test)")
    };
    let mut w = Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap();
    hold(&mut w);
    let r = w.connect_control(silent.local_addr().unwrap(), Duration::from_secs(1));
    assert!(r.is_err() && shown(&w));

    // A source that takes the connection and doesn't say its version.
    let source = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = worker();
    w.cfg.secure = Some(crate::secure::SecureConfig::new("the site's words").unwrap());
    hold(&mut w);
    w.open_session(source.local_addr().unwrap()).unwrap();
    assert!(shown(&w));
}

/// A picture of an ended session still decoding on the side isn't handed over:
/// it set the never-back-in-time mark from the last sender's clock, and the
/// next sender's pictures were dropped for up to 2 s.
#[test]
fn a_picture_decoded_for_an_ended_session_is_not_handed_over() {
    let mut w = worker();
    let plane = |n: usize| Plane {
        width: n,
        height: 2,
        data: vec![16; n * 2],
    };
    let picture = Picture {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 2,
        height: 2,
        format: crate::shq::Format::New,
        quality: 90,
        short_dc: false,
        high_precision: false,
        planes: vec![plane(2), plane(1), plane(1)],
        precise: None,
        coefficients: None,
    };
    let vh = VideoHeader {
        fourcc: *b"SHQ2",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: 0,
        stream: 1,
        timecode: 0,
        timestamp: 50_000_000,
        metadata: None,
    };
    let epoch = w.intake.media_epoch.load(Ordering::Relaxed);
    w.video.ahead.in_flight.push_back((
        0,
        AheadPicture {
            vh,
            color: Default::default(),
            rgb: Default::default(),
            via: "quic",
            received: Instant::now(),
            bytes: 0,
            b0: None,
            epoch,
        },
    ));
    w.video.ahead.done.insert(
        0,
        AheadDone {
            picture: Ok(Ok(picture)),
            rgba: None,
            secs: 0.0,
            cpu: Duration::ZERO,
        },
    );
    w.end_session();
    w.hand_over_ahead();
    assert!(w.video.ahead.in_flight.is_empty());
    assert_eq!(w.delivered, None);
}

/// What `w` asks for (`ndi_enabled_streams`) of a source it connects to; the session then
/// ends.
fn streams_asked(w: &mut Worker) -> crate::control::Element {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let (mut peer, _) = l.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    w.start_session(addr, sock, None).unwrap();
    let asked = loop {
        let f = crate::frame::read_frame(&mut peer, &Default::default())
            .unwrap()
            .expect("the streams it asks for");
        let e = f
            .text_payload()
            .ok()
            .and_then(crate::control::parse_element);
        if let Some(e) = e.filter(|e| e.name == "ndi_enabled_streams") {
            break e;
        }
    };
    w.end_session();
    asked
}

/// An input says that it decodes 10-bit video (`x_idn_codec_bits`) only when its decoder does
/// in every codec it asks for that has it, and when it decodes at all.
#[test]
fn an_input_says_whether_it_decodes_10_bits() {
    use crate::codec::{CodecInput, CodecUse, DecoderFactory, VideoDecoder};
    /// Decodes all three codecs, these in 10 bits.
    struct TenBits(Vec<Codec>);
    impl DecoderFactory for TenBits {
        fn codecs(&self) -> Vec<Codec> {
            vec![Codec::H264, Codec::Hevc, Codec::Av1]
        }
        fn open(&self, _: Codec) -> io::Result<Box<dyn VideoDecoder>> {
            Err(io::Error::other("not in this test"))
        }
        fn decodes_ten_bits(&self, codec: Codec) -> bool {
            self.0.contains(&codec)
        }
    }
    let said = |ten: &[Codec], prefer: &[Codec], pass_through: bool| {
        let mut c = CodecInput::new(Arc::new(TenBits(ten.to_vec())), CodecUse::Prefer);
        c.prefer = prefer.to_vec();
        c.pass_through = pass_through;
        let mut w = worker();
        w.cfg.codec = Some(c);
        let asked = streams_asked(&mut w);
        assert!(asked.attr("x_idn_codec").is_some());
        asked.attr("x_idn_codec_bits").map(str::to_owned)
    };
    let ten = Some("10".to_owned());
    let both = [Codec::Hevc, Codec::Av1];
    assert_eq!(said(&both, &[], false), ten);
    assert_eq!(said(&both[..1], &[Codec::Hevc, Codec::H264], false), ten);
    assert_eq!(said(&both[..1], &[], false), None, "AV1 in 8 bits only");
    assert_eq!(said(&[], &[], false), None, "a decoder that says nothing");
    assert_eq!(said(&both, &[Codec::H264], false), None, "H.264 only");
    assert_eq!(said(&both, &[], true), None, "handed on undecoded");
    // No decoder: nothing said of compressed video at all.
    let asked = streams_asked(&mut worker());
    assert_eq!(asked.attr("x_idn_codec_bits"), None);
}

/// An input that wants pictures above 8 bits says so (`x_idn_precise`, §E.7) on every
/// connection; one that doesn't never does.
#[test]
fn every_session_says_whether_more_than_8_bits_are_wanted() {
    let hdr = Some(crate::color::Transfer::Pq);
    for (precise, precise_hdr, says) in
        [(true, None, true), (false, hdr, true), (false, None, false)]
    {
        let cfg = InputConfig {
            precise,
            precise_hdr,
            ..InputConfig::new("HOST (Test)")
        };
        let mut w = Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap();
        // The first session, then the one after a reconnect.
        for session in 0..2 {
            assert_eq!(
                streams_asked(&mut w).attr("x_idn_precise"),
                says.then_some("1"),
                "session {session}"
            );
        }
    }
}

/// A session's end and a routing source's next target both let the open decoder's pictures
/// go: one a few pictures behind handed the old source's over as the new one's.
#[test]
fn pictures_still_in_the_decoder_go_with_their_source() {
    let mut w = worker();
    let header = VideoHeader {
        fourcc: *b"H264",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: 0,
        stream: 1,
        timecode: 0,
        timestamp: 0,
        metadata: None,
    };
    let given = |w: &mut Worker| {
        w.codec_meta
            .push_back((0, header.clone(), "quic", Instant::now()));
        w.hx_need_key = false;
    };
    let plane = |n: usize| Plane {
        width: n,
        height: n,
        data: vec![128; n * n],
    };
    // The picture of that access unit comes out: is it handed over?
    let shown = |w: &mut Worker| {
        let p = crate::codec::Decoded {
            width: 2,
            height: 2,
            planes: vec![plane(2), plane(1), plane(1)],
            full_range: None,
            matrix: None,
            pts: Some(0),
            ..Default::default()
        };
        w.decoded(Codec::H264, Ok(Ok(Some(p))), None);
        let mut q = w.queue.q.lock_ok();
        q.take_all()
            .iter()
            .any(|e| matches!(e, InputEvent::Video(_)))
    };
    given(&mut w);
    assert!(shown(&mut w), "while its session runs");
    given(&mut w);
    w.end_session();
    assert!(w.hx_need_key, "the next decoder starts on a keyframe");
    assert!(!shown(&mut w), "its session ended");

    // Routed on to another source (§1.8).
    let (c, _router) = tcp_pair();
    w.conns.insert(1, c);
    (w.active, w.next_conn) = (1, 1);
    given(&mut w);
    let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let xml = format!(
        r#"<ndi_routing name="HOST (Next)" ip="{}"/>"#,
        target.local_addr().unwrap()
    );
    let f = Frame::text(kind::METADATA, 0, &xml);
    assert!(w.handle(Incoming::Tcp(1, Ok(Some(f)))).is_none());
    assert_eq!(w.routing, Some(1), "it follows the route");
    assert!(w.hx_need_key);
    assert!(!shown(&mut w), "the last target's");
}

/// Messages lost on the way are in the input's figures, and in what its report to the
/// source counts from: since the connection started (§E.5).
#[test]
fn messages_lost_on_the_way_are_counted() {
    let mut w = worker();
    w.queue.media_lost.add(MediaKind::Video, 3);
    w.queue.media_lost.add(MediaKind::Audio, 2);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    w.start_session(addr, TcpStream::connect(addr).unwrap(), None)
        .unwrap();
    let (mut source, _) = l.accept().unwrap();
    // An HX picture held back, and one more of each lost, one of them come but unreadable.
    w.stat(|s| s.hx_discarded += 1);
    w.queue.media_lost.add(MediaKind::Audio, 1);
    let epoch = w.intake.media_epoch.load(Ordering::Relaxed);
    let bad = Incoming::Media(MediaKind::Video, "udp", Err(FrameError::BadText), epoch);
    assert!(w.handle(bad).is_none());
    let st = w.queue.stats_now();
    assert_eq!((st.video_lost, st.audio_lost), (4, 3));
    w.ext = crate::ext::Active::negotiate_with(Some("stats/1"), false);
    w.report.last_report = Instant::now() - Duration::from_secs(2);
    w.tick(&mut None);
    source
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let report = loop {
        let f = read_frame(&mut source, &Limits::default())
            .unwrap()
            .unwrap();
        let text = f.text_payload().unwrap();
        if let Some(e) = parse_element(text).filter(|e| e.name == "x_idn_stats") {
            break crate::ext::ReceiverReport::parse(&e);
        }
    };
    assert_eq!((report.v_lost, report.v_held, report.a_lost), (2, 1, 1));
}

/// Stand-in decoders: the GPU's fails a unit that starts with `x`, or every one (`cant`),
/// at once or (`late`) when next asked for a picture; software's decodes everything.
struct Decoders {
    cant: bool,
    late: bool,
    /// The GPU's goes on in software by itself, and says so.
    refuses: bool,
    /// Software's fails everything too.
    software_cant: bool,
    opened: Arc<Mutex<Vec<&'static str>>>,
}

struct StandIn {
    fails_all: bool,
    fails_damaged: bool,
    late: bool,
    owed: bool,
    refused: bool,
}

impl crate::codec::VideoDecoder for StandIn {
    fn gpu_refused(&self) -> bool {
        self.refused
    }

    fn decode(
        &mut self,
        data: &[u8],
        _keyframe: bool,
        pts: i64,
    ) -> io::Result<Option<crate::codec::Decoded>> {
        if self.fails_all || (self.fails_damaged && data[0] == b'x') {
            if self.late {
                self.owed = true;
                return Ok(None);
            }
            return Err(io::Error::other("no such profile"));
        }
        let plane = |n: usize| Plane {
            width: n,
            height: n,
            data: vec![128; n * n],
        };
        Ok(Some(crate::codec::Decoded {
            width: 2,
            height: 2,
            planes: vec![plane(2), plane(1), plane(1)],
            full_range: None,
            matrix: None,
            pts: Some(pts),
            ..Default::default()
        }))
    }

    fn poll(&mut self) -> io::Result<Option<crate::codec::Decoded>> {
        if std::mem::take(&mut self.owed) {
            return Err(io::Error::other("no such profile"));
        }
        Ok(None)
    }
}

impl crate::codec::DecoderFactory for Decoders {
    fn codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn open(&self, _: Codec) -> io::Result<Box<dyn crate::codec::VideoDecoder>> {
        self.opened.lock_ok().push("gpu");
        Ok(Box::new(StandIn {
            fails_all: self.cant,
            fails_damaged: true,
            late: self.late,
            owed: false,
            refused: self.refuses,
        }))
    }

    fn open_software(&self, _: Codec) -> io::Result<Box<dyn crate::codec::VideoDecoder>> {
        self.opened.lock_ok().push("software");
        Ok(Box::new(StandIn {
            fails_all: self.software_cant,
            fails_damaged: false,
            late: false,
            owed: false,
            refused: false,
        }))
    }
}

/// An input with [`Decoders`], and what they opened.
fn worker_decoding(cant: bool, late: bool) -> (Worker, Arc<Mutex<Vec<&'static str>>>) {
    worker_opening(Decoders {
        cant,
        late,
        refuses: false,
        software_cant: false,
        opened: Default::default(),
    })
}

fn worker_opening(decoders: Decoders) -> (Worker, Arc<Mutex<Vec<&'static str>>>) {
    let mut w = worker();
    let opened = decoders.opened.clone();
    w.cfg.codec = Some(crate::codec::CodecInput::new(
        Arc::new(decoders),
        crate::codec::CodecUse::Prefer,
    ));
    (w, opened)
}

/// An H.264 keyframe message comes in, number `n`; whether a picture is handed over.
fn keyframe_shown(w: &mut Worker, n: i64, data: &[u8]) -> bool {
    keyframe_events(w, n, data)
        .iter()
        .any(|e| matches!(e, InputEvent::Video(_)))
}

/// An H.264 keyframe message comes in, number `n`; what is handed over.
fn keyframe_events(w: &mut Worker, n: i64, data: &[u8]) -> Vec<InputEvent> {
    let header = VideoHeader {
        fourcc: *b"H264",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: 0,
        stream: 1,
        timecode: n,
        timestamp: n,
        metadata: None,
    };
    let packet = hx::CompressedPacket {
        fourcc: *b"H264",
        pts: n,
        dts: n,
        counter: n as u64,
        flags: hx::FLAG_KEYFRAME,
        data,
        extra: &[],
    };
    let f = Frame {
        kind: kind::VIDEO,
        scrambled: false,
        version: 2,
        ext: header.encode(),
        payload: packet.encode(),
    };
    w.on_video(f, "quic", Instant::now());
    w.poll_decoder();
    let mut q = w.queue.q.lock_ok();
    q.take_all().into_iter().collect()
}

/// A decoder of 10-bit video: what it was asked for each access unit, and what it says of the
/// video's colours. Its luma is [`TEN`] (in 16 bits), its chroma none.
struct TenBit {
    says: crate::codec::Decoded,
    /// Whether it can keep the depth.
    can: bool,
    /// It keeps it, asked or not.
    always: bool,
    deep: bool,
    asked: Arc<Mutex<Vec<bool>>>,
}

/// A 10-bit luma sample in 16 bits: 64.5 in 8, rounded up.
const TEN: u16 = 258 << 6;

impl crate::codec::VideoDecoder for TenBit {
    fn keep_depth(&mut self, wanted: bool) -> bool {
        self.asked.lock_ok().push(wanted);
        self.deep = self.can && wanted;
        self.can
    }

    fn decode(
        &mut self,
        _data: &[u8],
        _keyframe: bool,
        pts: i64,
    ) -> io::Result<Option<crate::codec::Decoded>> {
        let sizes = [(2, 2), (1, 1), (1, 1)];
        let sixteen = |((width, height), v): ((usize, usize), u16)| shq::Plane16 {
            width,
            height,
            data: vec![v; width * height],
        };
        let deep: Vec<shq::Plane16> = sizes
            .into_iter()
            .zip([TEN, 512 << 6, 512 << 6])
            .map(sixteen)
            .collect();
        let d = crate::codec::Decoded {
            width: 2,
            height: 2,
            pts: Some(pts),
            ..self.says.clone()
        };
        Ok(Some(if self.deep || self.always {
            crate::codec::Decoded {
                planes: crate::picture::sizes_only(&sizes),
                precise: Some(deep),
                ..d
            }
        } else {
            // (Cut, not rounded, to be told from the input's own.)
            let cut = |p: &shq::Plane16| Plane {
                width: p.width,
                height: p.height,
                data: p.data.iter().map(|v| (v >> 8) as u8).collect(),
            };
            crate::codec::Decoded {
                planes: deep.iter().map(cut).collect(),
                ..d
            }
        }))
    }
}

/// Opens [`TenBit`]s.
struct TenBits {
    says: crate::codec::Decoded,
    can: bool,
    always: bool,
    asked: Arc<Mutex<Vec<bool>>>,
}

impl crate::codec::DecoderFactory for TenBits {
    fn codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn open(&self, _: Codec) -> io::Result<Box<dyn crate::codec::VideoDecoder>> {
        Ok(Box::new(TenBit {
            says: self.says.clone(),
            can: self.can,
            always: self.always,
            deep: false,
            asked: self.asked.clone(),
        }))
    }
}

/// An input with a [`TenBits`] that can keep the depth, of video that says `says`; and what
/// the decoder was asked.
fn worker_of_ten_bits(says: crate::codec::Decoded) -> (Worker, Arc<Mutex<Vec<bool>>>) {
    worker_with_decoder(TenBits {
        says,
        can: true,
        always: false,
        asked: Arc::default(),
    })
}

fn worker_with_decoder(decoders: TenBits) -> (Worker, Arc<Mutex<Vec<bool>>>) {
    let mut w = worker();
    let asked = decoders.asked.clone();
    w.cfg.codec = Some(crate::codec::CodecInput::new(
        Arc::new(decoders),
        crate::codec::CodecUse::Prefer,
    ));
    (w, asked)
}

/// The picture of keyframe `n`.
fn keyframe_picture(w: &mut Worker, n: i64) -> VideoIn {
    let events = keyframe_events(w, n, b"k");
    let picture = events.into_iter().find_map(|e| match e {
        InputEvent::Video(v) => Some(v),
        _ => None,
    });
    picture.expect("a picture")
}

/// What a video in PQ and BT.2020 says.
fn says_pq() -> crate::codec::Decoded {
    crate::codec::Decoded {
        full_range: Some(false),
        matrix: Some("bt_2020"),
        transfer: Some(crate::color::Transfer::Pq),
        primaries: Some(crate::color::Primaries::Bt2020),
        ..Default::default()
    }
}

/// An input that didn't ask for more than 8 bits gets the decoder's own 8-bit pictures of
/// 10-bit video, and nothing else with them; so does one that asked a decoder that can't.
#[test]
fn compressed_video_comes_in_8_bits_unless_more_was_asked_for() {
    for can in [true, false] {
        let (mut w, asked) = worker_with_decoder(TenBits {
            says: Default::default(),
            can,
            always: false,
            asked: Arc::default(),
        });
        w.cfg.precise = !can;
        for n in 1..=2 {
            let v = keyframe_picture(&mut w, n);
            assert_eq!(v.picture.planes[0].data, [64; 4], "the decoder's");
            assert!(v.picture.precise.is_none() && !v.picture.high_precision);
            let usual = crate::ext::ColorInfo {
                matrix: "bt_601".into(), // (a picture of few lines)
                ..Default::default()
            };
            assert_eq!(v.color, usual);
            assert_eq!(v.desc().depth, crate::picture::Depth::Eight);
        }
        assert_eq!(*asked.lock_ok(), [!can; 2]);
    }
}

/// One that asked for it gets the video's own depth, beside its rounding to 8 bits unless it
/// said that it needs none; 8 bits are made for RGBA either way.
#[test]
fn compressed_video_keeps_its_depth_for_who_asks() {
    let of = |precise_only: bool, rgba: Option<AlphaMode>| {
        let (mut w, asked) = worker_of_ten_bits(Default::default());
        w.cfg.precise = true;
        w.cfg.precise_only = precise_only;
        w.cfg.rgba = rgba;
        let v = keyframe_picture(&mut w, 1);
        assert_eq!(*asked.lock_ok(), [true]);
        let deep = v.picture.precise.as_ref().expect("16 bits");
        assert_eq!(deep[0].data, [TEN; 4]);
        assert_eq!(v.picture.fourcc, shq::Fourcc::Shq0);
        assert!(v.picture.high_precision);
        assert_eq!(v.color.bits, 10);
        let desc = v.desc();
        assert_eq!(
            (desc.depth, desc.bits),
            (crate::picture::Depth::Sixteen, 10)
        );
        let size = |p: &Plane| (p.width, p.height);
        let sizes: Vec<_> = v.picture.planes.iter().map(size).collect();
        assert_eq!(sizes, [(2, 2), (1, 1), (1, 1)]);
        v
    };
    let v = of(false, None);
    assert_eq!(v.picture.planes[0].data, [65; 4], "rounded");
    assert_eq!(v.picture.planes[1].data, [128]);
    let v = of(true, None);
    assert!(v.picture.planes.iter().all(|p| p.data.is_empty()));
    let v = of(true, Some(AlphaMode::Opaque));
    assert_eq!(v.picture.planes[0].data, [65; 4]);
    assert_eq!(v.rgba.map(|r| r.len()), Some(16));
}

/// `precise_hdr` goes by the video's own transfer where the source says nothing of colour:
/// its first picture comes in 8 bits, the next ones with their depth. Another transfer, and a
/// source whose own words are others, stay in 8 bits.
#[test]
fn an_hdr_video_is_known_by_its_own_transfer() {
    use crate::color::{Primaries, Transfer};
    let (mut w, asked) = worker_of_ten_bits(says_pq());
    w.cfg.precise_hdr = Some(Transfer::Pq);
    let first = keyframe_picture(&mut w, 1);
    assert!(first.picture.precise.is_none());
    assert_eq!(first.color.transfer, "bt_2100_pq");
    assert_eq!(first.color.primaries, "bt_2020");
    assert_eq!(first.rgb.transfer, Transfer::Pq);
    assert_eq!(first.rgb.primaries, Primaries::Bt2020);
    assert_eq!(first.color.bits, 8);
    let second = keyframe_picture(&mut w, 2);
    assert!(second.picture.precise.is_some());
    assert_eq!(second.color.bits, 10);
    assert_eq!(*asked.lock_ok(), [false, true]);

    let (mut w, asked) = worker_of_ten_bits(says_pq());
    w.cfg.precise_hdr = Some(Transfer::Hlg);
    for n in 1..=2 {
        assert!(keyframe_picture(&mut w, n).picture.precise.is_none());
    }
    assert_eq!(*asked.lock_ok(), [false; 2]);

    // An IDN source's own words (it sent some) say SDR.
    let (mut w, asked) = worker_of_ten_bits(says_pq());
    w.cfg.precise_hdr = Some(Transfer::Pq);
    w.session.color = Some(Default::default());
    for n in 1..=2 {
        let v = keyframe_picture(&mut w, n);
        assert_eq!(v.color, crate::ext::ColorInfo::default());
    }
    assert_eq!(*asked.lock_ok(), [false; 2]);
}

/// A frame's own `ndi_color_info` wins over what the video says of transfer and primaries.
#[test]
fn a_frames_colour_words_win_over_the_videos() {
    let (mut w, _) = worker_of_ten_bits(says_pq());
    let mut header = keyframe_picture(&mut w, 1).header;
    header.metadata = Some(
        r#"<ndi_color_info primaries="bt_709" transfer="bt_709" matrix="bt_709"/>"#.to_owned(),
    );
    let said = DecColor {
        transfer: says_pq().transfer,
        primaries: says_pq().primaries,
        deep: true,
        ..Default::default()
    };
    let (color, conv) = w.picture_color(&header, 1080, Some(said));
    let words = crate::ext::ColorInfo {
        bits: 10,
        ..Default::default()
    };
    assert_eq!(color, words);
    assert_eq!(conv, ColorConfig::default());
}

/// A decoder that gives more than 8 bits unasked (its pictures still on their way since they
/// were wanted): 8 bits are handed over.
#[test]
fn a_deep_picture_nobody_wants_is_rounded() {
    let (mut w, _) = worker_with_decoder(TenBits {
        says: Default::default(),
        can: true,
        always: true,
        asked: Arc::default(),
    });
    // (Said only of a picture above 8 bits: this input has none.)
    w.cfg.precise_only = true;
    let v = keyframe_picture(&mut w, 1);
    assert_eq!(v.picture.planes[0].data, [65; 4]);
    assert!(v.picture.precise.is_none() && !v.picture.high_precision);
    assert_eq!(v.color.bits, 8);
}

/// A picture the decoder kept on the GPU in 16 bits a sample is handed over as it is, its
/// description in the video's colours; nothing of it is made in memory.
#[cfg(feature = "gpu")]
#[test]
fn a_deep_picture_on_the_gpu_is_handed_over_as_it_is() {
    use crate::gpu::{GpuPicture, open_device, slot_layout};
    use crate::picture::{Depth, PictureDesc, sizes_only};

    /// Every access unit's picture is this one.
    #[derive(Clone)]
    struct Kept(GpuPicture);
    impl crate::codec::VideoDecoder for Kept {
        fn decode(
            &mut self,
            _data: &[u8],
            _keyframe: bool,
            pts: i64,
        ) -> io::Result<Option<crate::codec::Decoded>> {
            Ok(Some(crate::codec::Decoded {
                width: 64,
                height: 36,
                planes: sizes_only(&[(64, 36), (32, 18), (32, 18)]),
                pts: Some(pts),
                ..says_pq()
            }))
        }

        fn take_gpu(&mut self) -> Option<GpuPicture> {
            Some(self.0.clone())
        }
    }
    impl crate::codec::DecoderFactory for Kept {
        fn codecs(&self) -> Vec<Codec> {
            vec![Codec::H264]
        }
        fn open(&self, _: Codec) -> io::Result<Box<dyn crate::codec::VideoDecoder>> {
            Ok(Box::new(self.clone()))
        }
    }

    let Some(hand) = open_device("test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let desc = PictureDesc::sixteen(shq::Fourcc::Shq0, 64, 36, 10);
    let (at, size) = slot_layout(&desc.plane_sizes(), Depth::Sixteen);
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let mut w = worker();
    w.cfg.precise = true;
    w.cfg.codec = Some(crate::codec::CodecInput::new(
        Arc::new(Kept(GpuPicture::new(Arc::new(buffer), at, desc))),
        crate::codec::CodecUse::Prefer,
    ));
    let v = keyframe_picture(&mut w, 1);
    assert!(v.picture.precise.is_none() && v.picture.high_precision);
    assert!(v.picture.planes.iter().all(|p| p.data.is_empty()));
    assert_eq!(
        (v.color.bits, v.color.transfer.as_str()),
        (10, "bt_2100_pq")
    );
    assert_eq!(v.gpu.as_ref().map(|g| g.desc), Some(desc.with_color(v.rgb)));
    assert_eq!(v.desc().color.transfer, crate::color::Transfer::Pq);

    // One that isn't handed over (older than the last, which came another way) leaves nothing
    // for the next, which may not be on the GPU.
    w.session.delivered = Some((100, "another way"));
    assert!(!keyframe_shown(&mut w, 2, b"k"));
    assert!(w.session.source.next_gpu.is_none());
}

/// A pipelined decoder whose picture is ready after its access unit, and says so.
struct Waking {
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    done: Option<i64>,
}

impl crate::codec::VideoDecoder for Waking {
    fn decode(
        &mut self,
        _data: &[u8],
        _keyframe: bool,
        pts: i64,
    ) -> io::Result<Option<crate::codec::Decoded>> {
        self.done = Some(pts);
        if let Some(wake) = &self.wake {
            wake();
        }
        Ok(None)
    }

    fn poll(&mut self) -> io::Result<Option<crate::codec::Decoded>> {
        let plane = |n: usize| Plane {
            width: n,
            height: n,
            data: vec![128; n * n],
        };
        Ok(self.done.take().map(|pts| crate::codec::Decoded {
            width: 2,
            height: 2,
            planes: vec![plane(2), plane(1), plane(1)],
            full_range: None,
            matrix: None,
            pts: Some(pts),
            ..Default::default()
        }))
    }

    fn wake_by(&mut self, wake: Arc<dyn Fn() + Send + Sync>) -> bool {
        self.wake = Some(wake);
        true
    }
}

struct WakingDecoders;

impl crate::codec::DecoderFactory for WakingDecoders {
    fn codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn open(&self, _: Codec) -> io::Result<Box<dyn crate::codec::VideoDecoder>> {
        Ok(Box::new(Waking {
            wake: None,
            done: None,
        }))
    }
}

/// A decoder that says when a picture is ready wakes the input's thread for it: nothing is
/// looked at every few milliseconds then, as it is for one that doesn't say.
#[test]
fn a_decoder_that_wakes_the_input_is_not_polled() {
    let mut w = worker();
    w.cfg.codec = Some(crate::codec::CodecInput::new(
        Arc::new(WakingDecoders),
        crate::codec::CodecUse::Prefer,
    ));
    let events = keyframe_events(&mut w, 1, b"k");
    let header = events.iter().find_map(|e| match e {
        InputEvent::Video(v) => Some(v.header.clone()),
        _ => None,
    });
    let woken = |m: &(Instant, Incoming)| matches!(m.1, Incoming::Decoded);
    assert_eq!(w.rx.came_in.try_iter().filter(woken).count(), 1);
    // An access unit whose picture is still to come.
    let unit = (2, header.expect("a picture"), "quic", Instant::now());
    w.codec_meta.push_back(unit);
    assert!(w.video.decoder_wakes);
    assert!(w.longest_wait() > Duration::from_millis(5));
    w.video.decoder_wakes = false;
    assert_eq!(w.longest_wait(), Duration::from_millis(5));
}

/// Pictures the application left unread for longer than they may wait go when the next
/// comes, few as they are, and are counted; until then they stay, and the state says how
/// long the oldest has waited.
#[test]
fn pictures_unread_for_too_long_go_for_the_next() {
    let (mut w, _) = worker_decoding(false, false);
    let mut picture = |n: i64| {
        keyframe_events(&mut w, n, b"k")
            .into_iter()
            .find(|e| matches!(e, InputEvent::Video(_)))
            .expect("a picture")
    };
    let q = queue();
    q.push(picture(1));
    q.push(picture(2));
    let second = Duration::from_secs(1);
    for e in q.q.lock_ok().events.iter_mut() {
        if let InputEvent::Video(v) = e {
            v.ready = v.ready.checked_sub(second).unwrap();
        }
    }
    let st = q.stats_now();
    assert_eq!((st.pictures.waiting, st.video_dropped), (2, 0));
    assert!(st.pictures.oldest >= second);
    q.push(picture(3));
    let st = q.stats_now();
    assert_eq!(
        (st.pictures.waiting, st.video_dropped, st.dropped),
        (1, 2, 2)
    );
    assert!(st.pictures.ready.is_some());
    let Some(InputEvent::Video(v)) = q.q.lock_ok().take(Instant::now()) else {
        panic!("the newest stays");
    };
    assert_eq!(v.header.timecode, 3);
}

/// Each message comes to the worker with the moment it arrived: how long it waited for the
/// worker is part of its picture's age.
#[test]
fn a_message_comes_with_its_arrival() {
    let w = worker();
    let before = Instant::now();
    w.tx.send(Incoming::Decoded).unwrap();
    let after = Instant::now();
    let (at, _) = w.rx.came_in.try_recv().unwrap();
    assert!(before <= at && at <= after);
}

/// The worker takes a block of sound before the pictures that wait in front of it, and counts
/// each out of its own kind.
#[test]
fn the_worker_takes_sound_before_the_pictures_in_front_of_it() {
    let mut w = worker();
    let message = |kind| Frame {
        kind,
        scrambled: false,
        version: 0,
        ext: Vec::new(),
        payload: Vec::new(),
    };
    for (way, kind) in [
        (MediaKind::Video, kind::VIDEO),
        (MediaKind::Video, kind::VIDEO),
        (MediaKind::Audio, kind::AUDIO),
    ] {
        let m = Incoming::Media(way, "udp", Ok(message(kind)), 0);
        w.tx.send(m).unwrap();
    }
    let mut taken = || match w.next_message(&mut None) {
        worker::Next::Message(Incoming::Media(_, _, Ok(f), _)) => {
            let left = [&w.tx.video_waiting, &w.tx.audio_waiting];
            (f.kind, left.map(|n| n.load(Ordering::Relaxed)))
        }
        _ => panic!("a message waits"),
    };
    assert_eq!(taken(), (kind::AUDIO, [2, 0]));
    assert_eq!(taken(), (kind::VIDEO, [1, 0]));
    assert_eq!(taken(), (kind::VIDEO, [0, 0]));
}

/// Sound taken on a thread of its own: each call gets its own kind, in order, whatever came
/// before it, and what is left is the other's.
#[test]
fn sound_and_the_rest_are_taken_apart() {
    let q = queue();
    q.push(InputEvent::Log("one".into()));
    q.push(sound_block(1));
    q.push(InputEvent::Log("two".into()));
    q.push(sound_block(2));
    let mut waiting = q.q.lock_ok();
    let mut sound = || waiting.take_of(Instant::now(), Wanted::Sound);
    for n in [1, 2] {
        let Some(InputEvent::Audio(a)) = sound() else {
            panic!("a block waits");
        };
        assert_eq!(a.header.timecode, n);
    }
    assert!(sound().is_none());
    assert_eq!(waiting.sound, Duration::ZERO);
    assert_eq!(waiting.len(), 2);
}

/// Two threads wait on one input, one for sound and one for the rest: each returns for what is
/// its own, the other waits on, and a wake is for both.
#[test]
fn each_of_two_that_wait_gets_what_is_its_own() {
    let input = Input {
        queue: queue(),
        cmd: mpsc::channel().0,
        stop: Arc::default(),
        worker: None,
        _node: None,
    };
    let long = Duration::from_secs(20);
    let began = Instant::now();
    std::thread::scope(|threads| {
        let (to, sound) = mpsc::channel();
        threads.spawn({
            let input = &input;
            move || (0..2).for_each(|_| to.send(input.recv_sound(long)).unwrap())
        });
        let (to, rest) = mpsc::channel();
        threads.spawn({
            let input = &input;
            move || (0..2).for_each(|_| to.send(input.recv_but_sound(long)).unwrap())
        });
        input.queue.push(sound_block(1));
        assert!(matches!(sound.recv(), Ok(Some(InputEvent::Audio(_)))));
        assert!(rest.try_recv().is_err(), "nothing for the other");
        input.queue.push(hx(true, 1));
        assert!(matches!(rest.recv(), Ok(Some(InputEvent::Compressed(_)))));
        assert!(sound.try_recv().is_err(), "nothing for the other");
        input.wake();
        assert!(matches!(sound.recv(), Ok(None)));
        assert!(matches!(rest.recv(), Ok(None)));
    });
    assert!(began.elapsed() < long / 2);
}

fn sound_block(timecode: i64) -> InputEvent {
    let header = AudioHeader {
        fourcc: crate::media::FOURCC_IDF3,
        samples: 32,
        channels: 1,
        sample_rate: 48_000,
        timecode,
        timestamp: timecode,
        metadata: None,
        account: None,
    };
    let channels = vec![vec![0.0; 32]];
    InputEvent::Audio(AudioIn::new(header, channels, "udp", Instant::now()))
}

/// A video the GPU can't decode reaches software at its third keyframe, though each error
/// closes the decoder; it stays there until another source follows.
#[test]
fn a_video_the_gpu_cant_decode_moves_to_software() {
    let (mut w, opened) = worker_decoding(true, false);
    assert!(!keyframe_shown(&mut w, 1, b"k"));
    assert!(!keyframe_shown(&mut w, 2, b"k"));
    assert!(keyframe_shown(&mut w, 3, b"k"), "that keyframe, decoded");
    assert!(keyframe_shown(&mut w, 4, b"k"));
    assert_eq!(*opened.lock_ok(), ["gpu", "gpu", "gpu", "software"]);
    // A decoder opened again for the same source: software at once.
    w.decoder = None;
    assert!(keyframe_shown(&mut w, 5, b"k"));
    assert_eq!(opened.lock_ok().last(), Some(&"software"));
    w.forget_source();
    assert!(!keyframe_shown(&mut w, 6, b"k"));
    assert_eq!(opened.lock_ok().last(), Some(&"gpu"), "another source");

    // The errors come after the keyframes (a pipelined decoder): the next one is shown.
    let (mut w, opened) = worker_decoding(true, true);
    for n in 1..=3 {
        assert!(!keyframe_shown(&mut w, n, b"k"));
    }
    assert!(keyframe_shown(&mut w, 4, b"k"));
    assert_eq!(*opened.lock_ok(), ["gpu", "gpu", "gpu", "software"]);
}

/// Damaged keyframes with a picture between them leave the video on the GPU.
#[test]
fn damaged_keyframes_leave_the_video_on_the_gpu() {
    let (mut w, opened) = worker_decoding(false, false);
    for n in 0..4 {
        assert!(!keyframe_shown(&mut w, 3 * n, b"x"));
        assert!(!keyframe_shown(&mut w, 3 * n + 1, b"x"));
        assert!(keyframe_shown(&mut w, 3 * n + 2, b"k"));
    }
    assert!(opened.lock_ok().iter().all(|o| *o == "gpu"));
}

/// A video software can't decode either is said once, not at every keyframe; its errors go on
/// being counted, and the decoder isn't opened again and again.
#[test]
fn a_video_nothing_decodes_is_said_once() {
    let (mut w, opened) = worker_opening(Decoders {
        cant: true,
        late: false,
        refuses: false,
        software_cant: true,
        opened: Default::default(),
    });
    let mut said = Vec::new();
    for n in 1..=9 {
        for e in keyframe_events(&mut w, n, b"k") {
            if let InputEvent::Error(m) = e {
                said.push((n, m));
            }
        }
    }
    let when: Vec<i64> = said.iter().map(|(n, _)| *n).collect();
    assert_eq!(when, [1, 2, 3, 4, 5], "{said:?}");
    let (last, before) = said.split_last().unwrap();
    assert!(last.1.contains("can't be decoded here (no such profile)"));
    assert!(before.iter().all(|(_, m)| m.contains("decode failed")));
    // (The third keyframe failed on the GPU and in software.)
    assert_eq!(w.queue.stats.lock_ok().video_errors, 10);
    assert_eq!(
        *opened.lock_ok(),
        ["gpu", "gpu", "gpu", "software", "software", "software"]
    );
}

/// A GPU decoder that went on in software by itself: after a damaged picture the next
/// decoder is software's at once.
#[test]
fn a_decoder_that_left_the_gpu_isnt_followed_by_the_gpu() {
    let (mut w, opened) = worker_opening(Decoders {
        cant: false,
        late: false,
        refuses: true,
        software_cant: false,
        opened: Default::default(),
    });
    assert!(keyframe_shown(&mut w, 1, b"k"));
    assert!(!keyframe_shown(&mut w, 2, b"x"));
    assert!(keyframe_shown(&mut w, 3, b"k"));
    assert_eq!(*opened.lock_ok(), ["gpu", "software"]);
}

struct Silent;

impl crate::codec::AudioDecoder for Silent {
    fn decode(&mut self, _: &[u8]) -> io::Result<Vec<Vec<f32>>> {
        Ok(Vec::new())
    }
}

/// A worker in a session that has used everything it keeps of one (but shared memory and
/// the GPU, which need a source on this machine).
fn worker_in_a_used_session() -> Worker {
    let header = |field_id: u32| VideoHeader {
        fourcc: *b"SHQ2",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id,
        stream: 1,
        timecode: 0,
        timestamp: 0,
        metadata: None,
    };
    let picture = || Picture {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 2,
        height: 2,
        format: crate::shq::Format::New,
        quality: 90,
        short_dc: false,
        high_precision: false,
        planes: Vec::new(),
        precise: None,
        coefficients: None,
    };
    let message = || Frame {
        kind: kind::VIDEO,
        scrambled: false,
        version: 0,
        ext: Vec::new(),
        payload: Vec::new(),
    };
    let cfg = InputConfig {
        transports: Vec::new(),
        picture_rate: Some((30, 1)),
        sync: Some(crate::sync::SyncConfig::new(
            "g",
            crate::sync::SyncDelay::Auto,
        )),
        ..InputConfig::new("HOST (Test)")
    };
    let mut w = Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap();
    // An endpoint standing for multicast groups.
    let groups = trx::UdpUnicast::start(
        0,
        0,
        Limits::default(),
        trx::Allowed::default(),
        w.intake.sink.clone(),
        Arc::default(),
        false,
    )
    .unwrap();
    let s = &mut w.session;
    s.started = Instant::now() - Duration::from_secs(5);
    s.media = true;
    s.ext = crate::ext::Active::negotiate_with(Some("stats/1 resume/1"), false);
    s.peer_instance = Some("A".into());
    s.bye = Some(crate::ext::Departure::Shutdown);
    s.color = Some(Default::default());
    (s.secure, s.squic_offered, s.fallback_reported) = (true, true, true);
    s.quic_peer = Some(([10, 0, 0, 1], 6000).into());
    s.multicast = Some(groups.endpoint);
    s.mc_announcement = Some(UNJOINABLE.into());
    s.mc_keys = Some(crate::mcast::Keyring::new(Arc::default()));
    for number in [1, 3] {
        s.mc_seq[0].push(number, message(), Duration::from_secs(9));
    }
    (s.link_late_seen, s.link_peer_key) = (5, Some("key".into()));
    s.report_base = [1; 8];
    s.channels_requested = Some(vec![0]);
    (s.size_requested, s.every_requested) = (Some((640, 360)), Some(2));
    s.delivered = Some((1, "quic"));
    s.overtaken = Some(Instant::now());
    s.trip = Some(Trip::measured(1_000));
    s.first_field = Some(FirstField {
        vh: header(1),
        picture: picture(),
        cpu: Duration::ZERO,
    });
    s.ahead_next = Some((message(), header(0), "quic", Instant::now()));
    let decoders = Decoders {
        cant: false,
        late: false,
        refuses: false,
        software_cant: false,
        opened: Arc::default(),
    };
    let decoder = crate::codec::DecoderFactory::open(&decoders, Codec::H264).unwrap();
    let s = &mut s.source;
    s.decoder = Some((Codec::H264, decoder));
    s.codec_meta
        .push_back((0, header(0), "quic", Instant::now()));
    s.dec_color = Some(DecColor {
        full_range: Some(true),
        ..Default::default()
    });
    s.dec_color_logged = s.dec_color;
    (s.hx_need_key, s.hx_wait) = (false, None);
    (s.dec_time, s.dec_n) = (1.0, 9);
    (s.decode_cpu, s.next_decoder) = (Duration::from_secs(1), "cpu");
    (s.regions_peer, s.reference) = (true, Some(picture()));
    s.refresh_asked = Some(Instant::now());
    (s.hdr_seen, s.hdr_match, s.skip_second_field) = (true, true, true);
    for n in 0..32 {
        s.thin.as_mut().unwrap().arrived(n * 166_667);
    }
    s.aac.decode(&[1], b"x", |_| Ok(Box::new(Silent))).unwrap();
    s.last_video = Some(header(0));
    s.last_audio = Some(AudioHeader {
        fourcc: AudioHeader::FOWT,
        samples: 0,
        channels: 0,
        sample_rate: 48_000,
        timecode: 0,
        timestamp: 0,
        metadata: None,
        account: None,
    });
    s.last_via = "quic";
    w
}

/// Nothing in `s` is a last source's. (Every field named: one added is looked at here too.)
fn assert_nothing_of_a_source(s: &Source) {
    let Source {
        decoder,
        // (Its fields are its own: the codec decides whether it starts afresh.)
        decoding: _,
        codec_meta,
        dec_color,
        dec_color_logged,
        hx_need_key,
        hx_wait,
        dec_time,
        dec_n,
        decode_cpu,
        next_decoder,
        #[cfg(feature = "gpu")]
        next_gpu,
        regions_peer,
        reference,
        refresh_asked,
        hdr_seen,
        hdr_match,
        skip_second_field,
        thin,
        aac,
        // (Kept for the monitoring from a session's end to the next one's start.)
        last_video: _,
        last_audio: _,
        last_via: _,
    } = s;
    assert!(decoder.is_none() && codec_meta.is_empty() && !aac.is_open_for(&[1]));
    assert_eq!((*dec_color, *dec_color_logged), (None, None));
    assert_eq!((*hx_need_key, *hx_wait), (true, Some(HX_WAIT_NEW)));
    assert_eq!((*dec_time, *dec_n), (0.0, 0));
    assert_eq!((*decode_cpu, *next_decoder), (Duration::ZERO, ""));
    #[cfg(feature = "gpu")]
    assert!(next_gpu.is_none());
    assert!(!regions_peer && reference.is_none() && refresh_asked.is_none());
    assert!(!hdr_seen && !hdr_match && !skip_second_field);
    let fresh = crate::thin::Thin::new((30, 1));
    assert_eq!(format!("{thin:?}"), format!("{fresh:?}"));
}

/// Nothing in `s` is a last session's, but what is said to stay until the next one starts.
fn assert_nothing_of_a_session(s: &Session) {
    let Session {
        started: _,
        media: _,
        ext: _,
        peer_instance,
        bye: _,
        color,
        secure,
        squic_offered,
        fallback_reported,
        quic_peer,
        multicast,
        mc_joined,
        mc_announcement,
        mc_keys,
        mc_seq,
        link,
        quiet,
        link_late_seen,
        link_peer_key,
        machine,
        small,
        trip,
        report_base,
        channels_requested,
        size_requested,
        every_requested,
        delivered,
        overtaken,
        first_field,
        ahead_next,
        roads,
        source: _,
    } = s;
    assert!(!roads.two() && !roads.is_second(0));
    assert!(peer_instance.is_none() && color.is_none());
    assert!(!secure && !squic_offered && !fallback_reported);
    assert!(quic_peer.is_none() && multicast.is_none() && mc_announcement.is_none());
    assert!(mc_joined.is_none());
    assert!(mc_keys.is_none() && mc_seq.iter().all(|q| q.next_deadline().is_none()));
    assert!(quiet.heard == 0 && !quiet.asking.load(Ordering::Relaxed));
    assert!(link.is_none() && *link_late_seen == 0 && link_peer_key.is_none());
    assert!(machine.is_none() && small.is_empty() && trip.is_none());
    assert_eq!(*report_base, [0; 8]);
    assert_eq!(*channels_requested, None);
    assert_eq!((*size_requested, *every_requested), (None, None));
    assert_eq!((*delivered, *overtaken), (None, None));
    assert!(first_field.is_none() && ahead_next.is_none());
}

/// A connection for a session, and the source's end of it.
fn control_connection() -> (SocketAddr, TcpStream, TcpStream) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    (addr, sock, l.accept().unwrap().0)
}

/// A session's end leaves nothing of it but what its loss is judged by and what the
/// monitoring last saw; the next session doesn't have these either.
#[test]
fn a_new_session_has_nothing_of_the_last_one() {
    let mut w = worker_in_a_used_session();
    w.end_session();
    assert_nothing_of_a_session(&w.session);
    assert_nothing_of_a_source(&w.session.source);
    let s = &w.session;
    assert!(s.media && s.started.elapsed() >= Duration::from_secs(5));
    assert!(s.ext.has("resume"));
    assert_eq!(s.bye, Some(crate::ext::Departure::Shutdown));
    assert!(s.source.last_video.is_some() && s.source.last_audio.is_some());
    assert_eq!(s.source.last_via, "quic");
    assert_eq!(w.finding.resume_from.as_deref(), Some("A"));

    let started_new = |w: &Worker| {
        let s = &w.session;
        assert!(!s.media && s.started.elapsed() < Duration::from_secs(5));
        assert!(s.ext.names().is_empty());
        assert_eq!(s.bye, None);
        assert!(s.source.last_video.is_none() && s.source.last_audio.is_none());
        assert_eq!(s.source.last_via, "inline");
        assert_nothing_of_a_session(s);
        assert_nothing_of_a_source(&s.source);
        assert_eq!(w.finding.resume_from.as_deref(), Some("A"));
    };
    let (addr, sock, _source) = control_connection();
    w.start_session(addr, sock, None).unwrap();
    started_new(&w);
    // One that starts while another runs (a route names its next target).
    let mut w = worker_in_a_used_session();
    let (addr, sock, _source) = control_connection();
    w.start_session(addr, sock, None).unwrap();
    started_new(&w);
}

/// A session that only moves to the link keeps what is known of its source, and nothing
/// of the session.
#[test]
fn a_session_moved_to_the_link_keeps_its_source() {
    let mut w = worker_in_a_used_session();
    w.replace_session(Session::new(w.cfg.picture_rate), true);
    assert_nothing_of_a_session(&w.session);
    let s = &w.session.source;
    assert!(s.decoder.is_some() && s.codec_meta.len() == 1 && s.aac.is_open_for(&[1]));
    assert!(!s.hx_need_key && s.regions_peer && s.reference.is_some() && s.hdr_seen);
    assert_eq!((s.dec_n, s.last_via), (9, "quic"));
}

/// A control message on a media transport is not the session's: whoever knows the input's
/// ids could otherwise send it to a source of their own. The same one on the control
/// connection is followed.
#[test]
fn a_control_message_on_a_media_transport_is_not_heard() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let xml = format!(
        r#"<ndi_routing name="OTHER (X)" ip="{}" version="embedded_v4"/>"#,
        l.local_addr().unwrap()
    );
    for kind in [kind::CONTROL, kind::METADATA] {
        let frame = || Frame::text(kind, 0, &xml);
        let mut w = worker();
        let (c, _peer) = tcp_pair();
        w.conns.insert(1, c);
        w.active = 1;
        let epoch = w.intake.media_epoch.load(Ordering::Relaxed);
        for via in ["quic", "udp", "tcp", "multicast"] {
            let m = Incoming::Media(MediaKind::Video, via, Ok(frame()), epoch);
            assert!(w.handle(m).is_none());
            assert_eq!((w.routing, w.active), (None, 1), "{via}");
        }
        let m = Incoming::Quic(QEvent::Message(MediaKind::Audio, frame()));
        assert!(w.handle(m).is_none());
        assert_eq!((w.routing, w.active), (None, 1));
        assert_eq!(w.queue.stats.lock_ok().metadata, 0);
        let _ = w.handle(Incoming::Tcp(1, Ok(Some(frame()))));
        assert_eq!(w.routing, Some(1));
    }
}

/// Sound at a rate no sound card has (everything after converts from it: from 1 Hz, a
/// block of a few samples becomes hundreds of megabytes) is refused, and said.
#[test]
fn sound_at_an_impossible_rate_is_refused() {
    let mut w = worker();
    let block = |sample_rate: u32| Frame {
        kind: kind::AUDIO,
        scrambled: true,
        version: 1,
        ext: AudioHeader {
            fourcc: *b"fowt",
            samples: 2,
            channels: 1,
            sample_rate,
            timecode: 0,
            timestamp: 0,
            metadata: None,
            account: None,
        }
        .encode(),
        // One channel of scale 1.0, two samples.
        payload: vec![0, 0, 0x80, 0x3f, 0xff, 0x7f, 0, 0],
    };
    for (n, rate) in [0, 1, 7_999, 384_001, u32::MAX].into_iter().enumerate() {
        w.on_audio(block(rate), "quic", Instant::now());
        assert_eq!(w.queue.stats.lock_ok().audio_errors, n + 1, "{rate}");
        assert!(errors(&w)[n].contains(&format!("{rate} Hz")), "{rate}");
    }
    assert_eq!(w.queue.stats.lock_ok().audio, 0);
    for rate in [8_000, 384_000] {
        w.on_audio(block(rate), "quic", Instant::now());
    }
    let s = w.queue.stats.lock_ok();
    assert_eq!((s.audio, s.audio_errors), (2, 5));
}

/// A block's account is handed over with it, over the connection and from this machine's
/// ring; a block without one says none.
#[test]
fn a_blocks_account_is_handed_over() {
    use idn_sound::time::{Account, Clock};
    let account = Account::taken(96_000, 48_000, Clock::Site(7)).after(1_000);
    let mut w = worker();
    for account in [Some(account), None] {
        let f = Frame {
            kind: kind::AUDIO,
            scrambled: true,
            version: 1,
            ext: AudioHeader {
                fourcc: AudioHeader::FOWT,
                samples: 2,
                channels: 1,
                sample_rate: 48_000,
                timecode: 0,
                timestamp: 0,
                metadata: None,
                account,
            }
            .encode(),
            // One channel of scale 1.0, two samples.
            payload: vec![0, 0, 0x80, 0x3f, 0xff, 0x7f, 0, 0],
        };
        w.on_audio(f, "quic", Instant::now());
        w.machine_sound(crate::machine::Sound {
            sample_rate: 48_000,
            timecode: 0,
            timestamp: 0,
            channels: vec![vec![0.5; 2]],
            metadata: None,
            account,
        });
    }
    let q = w.queue.q.lock_ok();
    let got: Vec<_> = q
        .iter()
        .filter_map(|e| match e {
            InputEvent::Audio(a) => Some((a.via, a.account)),
            _ => None,
        })
        .collect();
    assert_eq!(
        got,
        [
            ("quic", Some(account)),
            ("machine", Some(account)),
            ("quic", None),
            ("machine", None)
        ]
    );
}

/// An input that looks its source up in a list says whether the list answers; one given an
/// address has no use for it.
#[test]
fn an_input_says_whether_its_list_answers() {
    for (target, address) in [
        ("10.0.0.5", true),
        ("10.0.0.5:5961", true),
        ("cam-1.local:5961", true),
        ("::1", true),
        ("HOST (Cam)", false),
        ("HOST (Cam 1:2)", false),
    ] {
        assert_eq!(by_address(target), address, "{target}");
    }
    let server = crate::discovery::DiscoveryServer::start(0).unwrap();
    let open = |source: &str| {
        Input::open(InputConfig {
            discovery_server: Some(format!("127.0.0.1:{}", server.port())),
            ..InputConfig::new(source)
        })
        .unwrap()
    };
    let (named, addressed) = (open("NOBODY (Here)"), open("127.0.0.1:9"));
    let within = Duration::from_secs(15);
    idn_common::testing::wait_for("the list to answer", within, || {
        named.list_answers() == Some(true)
    });
    drop(server);
    idn_common::testing::wait_for("the list to be gone", within, || {
        named.list_answers() == Some(false)
    });
    assert_eq!(addressed.list_answers(), None);
}

/// While the list doesn't answer, a source is looked for where it was last reached; the
/// list's own answer counts for more: a source that moved is found where it is now, one that
/// is gone isn't looked for any more.
#[test]
fn a_source_is_tried_where_it_last_was_while_the_list_is_away() {
    use crate::discovery::{DiscoveryServer, ds::SourceRegistration, responder::Published};
    const NAME: &str = "LASTPLACE (Cam)";
    let server = DiscoveryServer::start(0).unwrap();
    let port = server.port();
    let sv = format!("127.0.0.1:{port}");
    let at: SocketAddr = sv.parse().unwrap();
    let sign_up = |port| {
        let source = Published {
            name: NAME.into(),
            port,
            groups: vec!["public".into()],
            routing: false,
            idn_ext: None,
        };
        SourceRegistration::start(at, &source)
    };
    let look = || resolve_or_last("lastplace (cam)", None, Some(&sv), Duration::from_secs(2));
    let within = Duration::from_secs(15);
    let listed_at = |port: u16| {
        idn_common::testing::wait_for("the source in the list", within, || {
            look().is_ok_and(|f| {
                f.addr.port() == port && f.expect.is_none() && f.list.as_ref() == Some(&sv)
            })
        });
    };
    let first = sign_up(15_981);
    listed_at(15_981);
    // Listed, never reached: nothing is known of it once the list is gone.
    drop(server);
    assert!(look().is_err());
    let reached = known::Reached {
        addr: SocketAddr::from(([127, 0, 0, 1], 15_981)),
        announced: NAME.into(),
        link: Some(true),
    };
    known::remember(&sv, NAME, reached.clone());
    let last = look().unwrap();
    assert_eq!((last.addr, last.link), (reached.addr, reached.link));
    assert_eq!(last.expect.as_deref(), Some(NAME));
    // It moves, and the list is back.
    drop(first);
    let moved = sign_up(15_982);
    let server = DiscoveryServer::start(port).unwrap();
    listed_at(15_982);
    // Gone from a list that answers.
    known::remember(&sv, NAME, reached);
    drop(moved);
    idn_common::testing::wait_for("the source to be gone", within, || look().is_err());
    assert_eq!(known::last(&sv, NAME), None);
    drop(server);
    assert!(look().is_err(), "the list said it is gone");
}

/// At its last address, which the list didn't confirm, the source must say the name it had:
/// another one there, or one that says nothing, ends the session, and isn't tried again.
#[test]
fn only_the_same_source_is_taken_at_the_last_address() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    // (A list of this test's own; "HOST (Test)" is the worker's source.)
    let list = "192.0.2.9:5959";
    let at_last_address = || {
        let at = known::Reached {
            addr,
            announced: "HOST (Test)".into(),
            link: None,
        };
        known::remember(list, "HOST (Test)", at);
        let mut w = worker();
        let found = Found {
            addr,
            how: String::new(),
            link: None,
            list: Some(list.into()),
            expect: Some("HOST (Test)".into()),
            by: Some(FoundBy::Site),
            stranger: false,
        };
        assert!(w.on_resolved(Ok(found), &mut None));
        assert_eq!(w.conns.len(), 1);
        w
    };
    let says = |w: &mut Worker, name: &str| {
        let f = Frame::text(kind::CONTROL, 0, &control::ndi_identify(name));
        let active = w.active;
        w.handle(Incoming::Tcp(active, Ok(Some(f))))
    };

    let mut w = at_last_address();
    assert_eq!(says(&mut w, "HOST (Test)"), None);
    w.tick(&mut None);
    assert!(w.pending_lost.is_none() && w.conns.len() == 1);
    assert!(w.finding.expect_name.is_none());
    assert_eq!(known::last(list, "HOST (Test)").map(|k| k.addr), Some(addr));

    let mut w = at_last_address();
    assert!(
        says(&mut w, "HOST (Other)").is_some(),
        "the session is lost"
    );
    assert!(w.conns.is_empty());
    assert_eq!(known::last(list, "HOST (Test)"), None);

    let mut w = at_last_address();
    w.tick(&mut None);
    assert!(w.pending_lost.is_none(), "not yet");
    w.finding.expect_name.as_mut().unwrap().until = Instant::now();
    w.tick(&mut None);
    assert!(w.pending_lost.is_some() && w.conns.is_empty());
    assert_eq!(known::last(list, "HOST (Test)"), None);
}

/// A source the list named is remembered where it was reached, once it says its name; where
/// it routed this input to, or an address given directly, isn't.
#[test]
fn a_source_reached_by_name_is_remembered() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let list = "192.0.2.10:5959";
    let says = |w: &mut Worker| {
        let f = Frame::text(kind::CONTROL, 0, &control::ndi_identify("HOST (Test)"));
        let active = w.active;
        assert!(w.handle(Incoming::Tcp(active, Ok(Some(f)))).is_none());
        known::last(list, "HOST (Test)").map(|k| k.addr)
    };
    let found = |list: Option<&str>| Found {
        addr,
        how: String::new(),
        link: None,
        list: list.map(str::to_owned),
        expect: None,
        by: None,
        stranger: false,
    };
    let mut w = worker();
    assert!(w.on_resolved(Ok(found(None)), &mut None));
    assert_eq!(says(&mut w), None, "not from a list");
    let mut w = worker();
    assert!(w.on_resolved(Ok(found(Some(list))), &mut None));
    assert_eq!(known::last(list, "HOST (Test)"), None, "no name said yet");
    w.finding.last_addr = Some(SocketAddr::from(([127, 0, 0, 1], 9)));
    assert_eq!(says(&mut w), None, "a routed target");
    w.finding.last_addr = Some(addr);
    assert_eq!(says(&mut w), Some(addr));
}

/// A look-up of `source` in `list`, the fallback to the local network on, and what was found
/// at `port` by `by`.
fn look_of(list: &str, source: &str) -> Look {
    Look {
        source: source.into(),
        iface: None,
        list: Some(list.into()),
        fallback: true,
        stranger: false,
    }
}

fn found_by(by: FoundBy, port: u16) -> Found {
    Found {
        addr: SocketAddr::from(([127, 0, 0, 1], port)),
        how: String::new(),
        link: None,
        list: None,
        expect: None,
        by: Some(by),
        stranger: false,
    }
}

fn not_there() -> NotFound {
    let e = io::Error::new(io::ErrorKind::NotFound, "no source named X on the list");
    NotFound::Missing(e)
}

fn no_answer() -> NotFound {
    let e = io::Error::new(io::ErrorKind::TimedOut, "the list doesn't answer");
    NotFound::NoAnswer(e)
}

/// A name the site's list doesn't have is taken from the local network, as a stranger; while
/// that is off, the answer is the list's own.
#[test]
fn a_name_the_list_lacks_is_looked_for_on_the_network() {
    let mut look = look_of("192.0.2.20:5959", "CAMERA (Main)");
    let heard = || Ok(found_by(FoundBy::LocalNetwork, 15_990));
    let f = look.after_the_list(Err(not_there()), heard).unwrap();
    assert_eq!((f.by, f.stranger), (Some(FoundBy::LocalNetwork), true));
    assert_eq!(f.addr.port(), 15_990);
    // On neither: the list's answer, and that the network was asked too.
    let nobody = || Err(io::Error::from(io::ErrorKind::NotFound));
    let e = look.after_the_list(Err(not_there()), nobody).err().unwrap();
    assert_eq!(
        e.to_string(),
        "no source named X on the list, nor on the local network"
    );
    look.fallback = false;
    let asked = || -> io::Result<Found> { panic!("the network is asked though that is off") };
    let e = look.after_the_list(Err(not_there()), asked).err().unwrap();
    assert_eq!(e.to_string(), "no source named X on the list");
    // No list (no site): the local network was the one asked, and nobody is a stranger.
    look.fallback = true;
    look.list = None;
    let f = found_by(FoundBy::LocalNetwork, 15_991);
    let asked = || -> io::Result<Found> { panic!("the network is asked twice") };
    assert!(!look.after_the_list(Ok(f), asked).unwrap().stranger);
}

/// The network isn't asked, so nothing heard there can be taken first, for a name the list
/// has or had, for an address, nor while the list doesn't answer (but for a source that was
/// found there before).
#[test]
fn the_network_is_not_asked_for_what_may_be_the_sites() {
    let asked = || -> io::Result<Found> { panic!("the local network is asked") };
    let list = "192.0.2.21:5959";
    let mut look = look_of(list, "HOST (Site's)");
    let f = look
        .after_the_list(Ok(found_by(FoundBy::Site, 15_992)), asked)
        .unwrap();
    assert_eq!((f.by, f.stranger), (Some(FoundBy::Site), false));
    let e = look.after_the_list(Err(no_answer()), asked).err().unwrap();
    assert_eq!(e.to_string(), "the list doesn't answer");
    look.stranger = true;
    let heard = || Ok(found_by(FoundBy::LocalNetwork, 15_993));
    let f = look.after_the_list(Err(no_answer()), heard).unwrap();
    assert!(f.stranger, "found there before");
    // The site had it: it is off, or the list was just started again.
    known::note_the_sites(list, "host (site's)");
    assert!(look.after_the_list(Err(not_there()), asked).is_err());
    assert!(look.after_the_list(Err(no_answer()), asked).is_err());
    let look = look_of(list, "10.0.0.5:5961");
    assert!(look.after_the_list(Err(not_there()), asked).is_err());
}

/// A list that answers is believed for the names it has, and remembered as having had them.
#[test]
fn a_name_on_the_list_is_the_sites_for_good() {
    use crate::discovery::{DiscoveryServer, ds::SourceRegistration, responder::Published};
    const NAME: &str = "SITESOWN (Cam)";
    let server = DiscoveryServer::start(0).unwrap();
    let sv = format!("127.0.0.1:{}", server.port());
    let source = Published {
        name: NAME.into(),
        port: 15_994,
        groups: vec!["public".into()],
        routing: false,
        idn_ext: None,
    };
    let signed_up = SourceRegistration::start(sv.parse::<SocketAddr>().unwrap(), &source);
    let mut look = look_of(&sv, "sitesown (cam)");
    look.fallback = false;
    let within = Duration::from_secs(15);
    idn_common::testing::wait_for("the source in the list", within, || {
        look.now(Duration::from_secs(2))
            .is_ok_and(|f| f.by == Some(FoundBy::Site) && !f.stranger)
    });
    drop(signed_up);
    assert!(known::is_the_sites(&sv, NAME));
    assert!(!known::is_the_sites(&sv, "SITESOWN (Other)"));
}

/// The setting reaches the input that runs through any clone of it.
#[test]
fn the_fallback_is_switched_while_an_input_runs() {
    let on = MdnsFallback::new(true);
    let mut cfg = InputConfig::new("HOST (Test)");
    cfg.mdns_fallback = on.clone();
    let w = Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap();
    assert!(w.look().fallback);
    on.set(false);
    assert!(!w.look().fallback);
}

/// A stranger to the site that is lost and announces itself again on the local network is not
/// taken for the site's: it isn't connected to from that, and the next look finds a stranger as
/// before. Announced by the site's list, it is the site's and followed at once.
#[test]
fn a_stranger_announced_again_stays_a_stranger() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let lost = |secure| {
        let cfg = InputConfig {
            discovery_server: Some("192.0.2.22:5959".into()),
            secure,
            ..InputConfig::new("HOST (Test)")
        };
        let mut w = Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap();
        w.note_found(&Found {
            addr,
            stranger: true,
            ..found_by(FoundBy::LocalNetwork, 0)
        });
        w.finding.ever_connected = true;
        w.finding.last_addr = Some(addr);
        w
    };
    let announced = |listed| announced::Announced {
        addr,
        run: None,
        link: false,
        listed,
        fresh: true,
        new: true,
    };
    let is = |w: &Worker| {
        let by = w.queue.stats.lock_ok().found_by;
        (by, w.finding.stranger)
    };
    let a_stranger = (Some(FoundBy::LocalNetwork), true);
    let later = Some(Instant::now() + Duration::from_secs(30));

    let words = crate::secure::SecureConfig::new("the site's words").unwrap();
    let (mut w, mut retry_at) = (lost(Some(words)), later);
    w.finding.news = Some(announced(false));
    w.tick(&mut retry_at);
    assert!(w.conns.is_empty() && retry_at == later, "the usual looks");
    assert_eq!(is(&w), a_stranger);
    let heard = || Ok(found_by(FoundBy::LocalNetwork, addr.port()));
    let found = w.look().after_the_list(Err(not_there()), heard).unwrap();
    w.note_found(&found);
    assert_eq!(is(&w), a_stranger);

    let (mut w, mut retry_at) = (lost(None), later);
    w.finding.news = Some(announced(true));
    w.tick(&mut retry_at);
    assert_eq!((w.conns.len(), retry_at), (1, None));
    assert_eq!(is(&w), (Some(FoundBy::Site), false));
}

/// A source the site doesn't know is offered nothing of the site's, and no link: what it is
/// told is what an input with no encryption says. It shows where it was found, and the log
/// says so once; found on the list at a later look, it is the site's.
#[test]
fn a_stranger_is_offered_nothing_of_the_sites() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let cfg = InputConfig {
        secure: Some(crate::secure::SecureConfig::new("the site's words").unwrap()),
        link: Some(crate::link::LinkConfig::ephemeral()),
        ..InputConfig::new("HOST (Test)")
    };
    let mut w = Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap();
    let offers = |w: &Worker| {
        let v = w.version_said();
        let version = control::parse_element(&v).unwrap();
        let has = |a: &str| version.attr(a).is_some();
        let key = has("x_idn_keyid") || has("x_idn_ca") || has("x_idn_fp");
        let ext = version.attr("x_idn_ext").unwrap_or_default().to_owned();
        (key || ext.contains("secure/"), ext.contains("link/"))
    };
    assert_eq!(offers(&w), (true, true));
    let at = |by, stranger| Found {
        addr,
        stranger,
        ..found_by(by, 0)
    };
    let said = |w: &Worker| {
        let q = w.queue.q.lock_ok();
        q.iter()
            .filter(
                |e| matches!(e, InputEvent::Log(m) if m.contains("taken from the local network")),
            )
            .count()
    };
    assert!(!w.note_found(&at(FoundBy::LocalNetwork, true)));
    assert!(w.note_found(&at(FoundBy::LocalNetwork, true)));
    assert_eq!(said(&w), 1, "once");
    assert_eq!(offers(&w), (false, false));
    let shown = |w: &Worker| w.queue.stats.lock_ok().found_by;
    assert_eq!(shown(&w), Some(FoundBy::LocalNetwork));
    assert!(w.look().stranger);
    w.note_found(&at(FoundBy::Site, false));
    assert_eq!(offers(&w), (true, true));
    assert_eq!(shown(&w), Some(FoundBy::Site));
}

/// UDP's short form (§E.33) is read from a source that listed it, until the next session starts;
/// never from one that didn't.
#[test]
fn short_packets_are_read_from_a_source_that_listed_them() {
    let mut w = worker_with(vec![Transport::Udp]);
    let reads = |w: &Worker| {
        let short = w.intake.udp_short.as_ref().unwrap();
        short.load(Ordering::Relaxed)
    };
    assert!(!reads(&w), "before its source says anything");
    for (ext, listed) in [
        (r#" x_idn_ext="stats/1 udp-short/1""#, true),
        (r#" x_idn_ext="stats/1""#, false),
        (r#" x_idn_ext="udp-short/1""#, true),
        ("", false),
    ] {
        let version = format!(r#"<ndi_version text="3" video="7" audio="5"{ext}/>"#);
        w.on_text(&Frame::text(kind::CONTROL, 0, &version), None);
        assert_eq!(reads(&w), listed, "{ext}");
    }
    w.intake.source_sends_short(true);
    w.intake.new_session();
    assert!(!reads(&w), "the next session's source");
}
