use super::*;
use idn_common::pcm::Pcm;
use idn_voice_audio::Decoder;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Music-like sound: three tones (440, 1250 and 3300 Hz), so a sample's shift shows.
fn music(n: usize, rate: u32, sign: f32) -> Vec<f32> {
    let tau = 2.0 * std::f64::consts::PI;
    (0..n)
        .map(|i| {
            let t = i as f64 / f64::from(rate);
            let v = 0.15 * (tau * 440.0 * t).sin()
                + 0.1 * (tau * 1250.0 * t).sin()
                + 0.05 * (tau * 3300.0 * t).sin();
            sign * v as f32
        })
        .collect()
}

/// A float WAV of `planes` (one or two) at `rate`.
fn wav(path: &Path, rate: u32, planes: &[Vec<f32>]) {
    let n = planes[0].len();
    let ch = planes.len();
    let mut b = idn_common::wav::header(Pcm::F32, ch as u16, rate, (n * ch * 4) as u64);
    for i in 0..n {
        for p in planes {
            b.extend_from_slice(&p[i].to_le_bytes());
        }
    }
    std::fs::write(path, b).unwrap();
}

/// The waveform data of a mono track's samples, as the desk writes it.
fn peaks_file(path: &Path, rate: u32, samples: &[f32]) {
    let head = idn_dsp::peaks::Head {
        rate,
        per: 256,
        frames: samples.len() as u64,
    };
    let mut b = head.bytes().to_vec();
    let mut p = idn_dsp::peaks::Pairs::new(256);
    p.push(samples, &mut b);
    if let Some((lo, hi)) = p.finish() {
        b.extend_from_slice(&[lo as u8, hi as u8]);
    }
    std::fs::write(path, b).unwrap();
}

/// A library with recording `Recordings/Rec`: a mono track (`01 Vox`, with its waveform
/// data) and a stereo one (`02 Keys`: the same sound left, upside down right) of
/// `frames` frames at 48 kHz, two markers, and a third track whose file isn't there.
/// Segments of a second. (Its folder, the server, the recording's id.)
fn library(
    name: &str,
    frames: usize,
) -> (idn_common::testing::TempDir, Arc<LibraryServer>, String) {
    let base = idn_common::testing::TempDir::new(name);
    let lib = base.join("library");
    let dir = lib.join(crate::recording::FOLDER).join("Rec");
    std::fs::create_dir_all(&dir).unwrap();
    let vox = music(frames, 48_000, 1.0);
    wav(&dir.join("01 Vox.wav"), 48_000, std::slice::from_ref(&vox));
    peaks_file(&dir.join("01 Vox.peaks"), 48_000, &vox);
    wav(
        &dir.join("02 Keys.wav"),
        48_000,
        &[vox.clone(), music(frames, 48_000, -1.0)],
    );
    let session = json!({"rate": 48_000, "started": "x", "tracks": [
        {"channel": 1, "name": "Vox", "input": 1, "file": "01 Vox.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
        {"channel": 3, "name": "Gone", "input": 3, "file": "03 Gone.wav"},
    ]});
    std::fs::write(dir.join(crate::recording::SESSION), session.to_string()).unwrap();
    let markers = json!({"rate": 48_000, "next_id": 3, "markers": [
        {"id": 1, "at_samples": 0, "at_s": 0.0, "name": "Start"},
        {"id": 2, "at_samples": 72_000, "at_s": 1.5, "name": "Song", "kind": "song"},
    ]});
    std::fs::write(dir.join(crate::recording::MARKERS), markers.to_string()).unwrap();
    let s = LibraryServer::open(&lib, "Lib").unwrap();
    s.set_play_settings(PlaySettings {
        segment_ms: 1000,
        ..Default::default()
    })
    .unwrap();
    s.rescan();
    let id = s.id_of("Recordings/Rec").unwrap();
    (base, s, id)
}

/// A segment decoded as a browser does: its pre-skip dropped, ended at its last page's
/// granule position. (The stream read back, and its planes.)
fn decode(b: &[u8]) -> (ogg::Read, Vec<Vec<f32>>) {
    let r = ogg::read(b).unwrap();
    let stereo = r.channels == 2;
    let mut dec = Decoder::new(stereo).unwrap();
    let mut out = vec![Vec::new(); usize::from(r.channels)];
    let (mut l, mut rr) = (Vec::new(), Vec::new());
    for p in &r.packets {
        dec.decode_stereo(Some(p.as_slice()), false, 0, &mut l, &mut rr)
            .unwrap();
        out[0].extend_from_slice(&l);
        if stereo {
            out[1].extend_from_slice(&rr);
        }
    }
    let skip = usize::from(r.pre_skip);
    let keep = (r.end - u64::from(r.pre_skip)) as usize;
    for o in &mut out {
        assert!(o.len() >= skip + keep, "the packets hold the end");
        o.drain(..skip);
        o.truncate(keep);
    }
    (r, out)
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// The mix of tracks one of which holds samples that are no numbers (another program's
/// float file): silence of that track there, the others as they are.
#[test]
fn a_broken_track_leaves_the_mix_the_others() {
    let (base, s, id) = library("lib-play-broken", 48_000);
    let dir = base
        .join("library")
        .join(crate::recording::FOLDER)
        .join("Rec");
    let mut bad = music(48_000, 48_000, 1.0);
    bad[20_000..20_100].fill(f32::NAN);
    bad[30_000] = f32::INFINITY;
    wav(&dir.join("01 Vox.wav"), 48_000, &[bad]);
    s.rescan();
    let (sess, _) = s.play_session(&id).unwrap();
    let mix = sess.sound(Pick::Mix, 0, 48_000, 2).unwrap();
    let good = music(48_000, 48_000, 1.0);
    for (i, g) in good.iter().enumerate() {
        // (Both tracks: twice the sound left, none right. The second alone: once, and
        // upside down.)
        let broken = (20_000..20_100).contains(&i) || i == 30_000;
        let want = if broken { [*g, -*g] } else { [2.0 * g, 0.0] };
        for (m, w) in mix.iter().zip(want) {
            assert!((m[i] - w).abs() < 1e-5, "{i}: {} for {w}", m[i]);
        }
    }
}

/// The lag (in samples, −8…8) at which `got` matches `src` from sample `from` best (silence
/// outside `src`), and the error there; the first and last 100 samples left out.
fn best_lag(got: &[f32], src: &[f32], from: usize) -> (i64, f32) {
    let at = |i: i64| {
        usize::try_from(i)
            .ok()
            .and_then(|i| src.get(i))
            .copied()
            .unwrap_or(0.0)
    };
    let mut best = (0, f32::MAX);
    for lag in -8i64..=8 {
        let err: Vec<f32> = (100..got.len() - 100)
            .map(|i| got[i] - at(from as i64 + i as i64 + lag))
            .collect();
        let e = rms(&err);
        if e < best.1 {
            best = (lag, e);
        }
    }
    best
}

/// A segment is one Ogg Opus stream of its own that decodes by itself to exactly its
/// stretch of the track, sample-aligned with it: its pre-skip the encoder's look-ahead
/// and the pre-roll, its end trimmed by the last page's granule position; the last one
/// ends at the recording's end.
#[test]
fn a_segment_decodes_by_itself_to_exactly_its_stretch() {
    let (_base, s, id) = library("lib-play-segment", 168_000);
    let (sess, _) = s.play_session(&id).unwrap();
    assert_eq!((sess.duration_ms, sess.segments()), (3500, 4));
    let vox = music(168_000, 48_000, 1.0);
    for index in [0u64, 1, 3] {
        let b = make_segment(&sess, Pick::Track(0), index).unwrap();
        let (r, out) = decode(&b);
        assert_eq!(r.channels, 1);
        assert!(r.ended, "the last page ends the stream");
        let look = u64::from(r.pre_skip) - 80 * 48;
        assert!((100..=1000).contains(&look), "look-ahead {look}");
        let len = if index == 3 { 24_000 } else { 48_000 };
        assert_eq!(r.end - u64::from(r.pre_skip), len, "segment {index}");
        assert_eq!(out[0].len() as u64, len);
        // The track's own stretch, sample-aligned, within the codec's tolerance.
        let (lag, err) = best_lag(&out[0], &vox, index as usize * 48_000);
        assert_eq!(lag, 0, "segment {index}: shifted by {lag} samples");
        assert!(err < 0.04, "segment {index}: error {err}");
        // Its pages: the head, the tags, then the sound flagged at its end.
        assert_eq!(r.pages[0].0 & 0x02, 0x02);
        assert_eq!(r.pages.last().unwrap().1, r.end);
    }
}

/// Every track and the mix are cut on one grid: a segment of each holds the same
/// stretch (the stereo track's left the mono track's, its right that upside down), and
/// the mix (no mixdown: the tracks summed) is twice the sound left and silence right.
#[test]
fn tracks_and_the_mix_are_cut_on_one_grid() {
    let (_base, s, id) = library("lib-play-grid", 120_000);
    let (sess, _) = s.play_session(&id).unwrap();
    assert!(matches!(sess.mix, Mix::Sum));
    assert_eq!(sess.missing, vec!["Gone".to_owned()]);
    let (_, vox) = decode(&make_segment(&sess, Pick::Track(0), 1).unwrap());
    let (r, keys) = decode(&make_segment(&sess, Pick::Track(1), 1).unwrap());
    let (m, mix) = decode(&make_segment(&sess, Pick::Mix, 1).unwrap());
    assert_eq!((r.channels, m.channels), (2, 2));
    assert_eq!(vox[0].len(), 48_000);
    assert_eq!(
        (keys[0].len(), keys[1].len(), mix[0].len()),
        (48_000, 48_000, 48_000)
    );
    let src = music(120_000, 48_000, 1.0);
    let want = &src[48_000..96_000];
    let close = |a: &[f32], b: &[f32], scale: f32| {
        let e: Vec<f32> = a.iter().zip(b).map(|(x, y)| x - y * scale).collect();
        rms(&e)
    };
    assert!(close(&keys[0], want, 1.0) < 0.1, "keys left");
    assert!(close(&keys[1], want, -1.0) < 0.1, "keys right");
    assert!(close(&mix[0], want, 2.0) < 0.15, "mix left");
    assert!(rms(&mix[1]) < 0.05, "mix right: {}", rms(&mix[1]));
    // (The two tracks decoded alike where they hold the same sound.)
    assert!(close(&keys[0], &vox[0], 1.0) < 0.1);
}

/// The conversion to 48 kHz works out each sample from its place: a stretch read alone
/// is the same as within a longer read (segments join without a seam), and a 44.1 kHz
/// tone comes out as that tone at 48 kHz.
#[test]
fn another_rate_is_converted_sample_exactly() {
    let base = idn_common::testing::TempDir::new("lib-play-rate");
    let f = base.join("a.wav");
    let tone: Vec<f32> = (0..44_100)
        .map(|i| 0.5 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 44_100.0).sin() as f32)
        .collect();
    wav(&f, 44_100, std::slice::from_ref(&tone));
    let src = Source::new(vec![source::part(Bytes::File(f)).unwrap()]).unwrap();
    assert_eq!((src.rate, src.frames, src.channels), (44_100, 44_100, 1));
    let long = src.read48(-500, 20_000, 1).unwrap();
    let part = src.read48(7_123, 3_000, 2).unwrap();
    assert_eq!(&long[0][7_623..10_623], &part[0][..]);
    assert_eq!(part[0], part[1], "a mono track on both sides");
    let want: Vec<f32> = (7_123..10_123)
        .map(|i| 0.5 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin() as f32)
        .collect();
    let e: Vec<f32> = part[0].iter().zip(&want).map(|(a, b)| a - b).collect();
    assert!(rms(&e) < 0.01, "{}", rms(&e));
    // Before the start and past the end: silence.
    assert!(long[0][..400].iter().all(|v| v.abs() < 1e-6));
    let past = src.read48(48_100, 100, 1).unwrap();
    assert!(past[0].iter().all(|v| *v == 0.0));
}

/// Two asks for one segment code it once; it is kept on the disk and served from there
/// after; at most `encodes` are coded at once; one not coded within the wait is "busy".
#[test]
fn a_segment_is_coded_once_and_kept() {
    let base = idn_common::testing::TempDir::new("lib-play-cache");
    let cache = Arc::new(Cache::new(
        base.join("cache"),
        Limits {
            bytes: 1 << 30,
            days: 30,
        },
        1,
    ));
    let made = Arc::new(AtomicUsize::new(0));
    let slow = |made: Arc<AtomicUsize>, ms: u64| {
        move || {
            made.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(ms));
            Ok::<_, String>(b"segment".to_vec())
        }
    };
    let asks: Vec<_> = (0..4)
        .map(|_| {
            let (c, m) = (cache.clone(), made.clone());
            std::thread::spawn(move || {
                c.get("v-0-1", Duration::from_secs(10), slow(m, 300))
                    .unwrap()
            })
        })
        .collect();
    for a in asks {
        assert_eq!(a.join().unwrap().as_slice(), b"segment");
    }
    assert_eq!(made.load(Ordering::SeqCst), 1, "coded once");
    assert!(base.join("cache/v-0-1.opus").is_file());
    let again = cache
        .get("v-0-1", Duration::from_secs(1), slow(made.clone(), 0))
        .unwrap();
    assert_eq!(again.as_slice(), b"segment");
    assert_eq!(made.load(Ordering::SeqCst), 1, "served as kept");
    // One coding at a time: the second waits for the first.
    let busy = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let counted = |k: usize| {
        let (busy, most) = (busy.clone(), most.clone());
        let c = cache.clone();
        std::thread::spawn(move || {
            c.get(
                &format!("v-0-{}", 10 + k),
                Duration::from_secs(10),
                move || {
                    let n = busy.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(100));
                    busy.fetch_sub(1, Ordering::SeqCst);
                    Ok(vec![k as u8])
                },
            )
            .unwrap()
        })
    };
    let (a, b) = (counted(0), counted(1));
    a.join().unwrap();
    b.join().unwrap();
    assert_eq!(most.load(Ordering::SeqCst), 1);
    assert!(cache.pool.threads() <= 1);
    // Not made within the wait: busy (then made all the same, for the next ask).
    let r = cache.get("v-0-20", Duration::from_millis(20), slow(made.clone(), 300));
    assert_eq!(r.unwrap_err(), Miss::Busy);
    // A coding that fails is said, and not kept.
    let r = cache.get("v-0-30", Duration::from_secs(5), || Err("bad".to_owned()));
    assert_eq!(r.unwrap_err(), Miss::Failed("bad".into()));
    assert!(!base.join("cache/v-0-30.opus").exists());
    // Over its size: the least lately used go first.
    cache.set_limits(
        Limits {
            bytes: 10,
            days: 30,
        },
        1,
    );
    for k in 0..4 {
        cache
            .get(&format!("w-{k}"), Duration::from_secs(5), move || {
                Ok(vec![0; 4])
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    let left: u64 = std::fs::read_dir(base.join("cache"))
        .unwrap()
        .flatten()
        .map(|e| e.metadata().unwrap().len())
        .sum();
    assert!(left <= 10, "{left} bytes kept");
    assert!(base.join("cache/w-3.opus").is_file(), "the newest kept");
    cache.pool.stop();
}

/// The waveform data reduced to a density: each value the widest of the pairs its time
/// touches, silence past the data; a track's and the mix's (the widest of the tracks')
/// as the player takes them.
#[test]
fn peaks_are_reduced_to_the_density_asked() {
    // 48 kHz, 256 samples a pair: 187.5 pairs a second; at 100 a second each value covers
    // 1.875 pairs.
    let pairs: Vec<u8> = (0..10i8).flat_map(|k| [(-k) as u8, k as u8]).collect();
    let out = reduce_peaks(&pairs, 48_000, 256, 100, 7);
    let got: Vec<(i8, i8)> = out.chunks(2).map(|p| (p[0] as i8, p[1] as i8)).collect();
    // Value k covers pairs floor(k·1.875) up to ceil((k+1)·1.875).
    assert_eq!(
        &got[..6],
        &[(-1, 1), (-3, 3), (-5, 5), (-7, 7), (-9, 9), (-9, 9)]
    );
    assert_eq!(got[6], (0, 0), "past the data: silence");
    // Coarser than the data (one value a second): the widest of all.
    assert_eq!(
        reduce_peaks(&pairs, 48_000, 256, 1, 1),
        vec![(-9i8) as u8, 9]
    );

    let (_base, s, id) = library("lib-play-peaks", 96_000);
    let v = s
        .recording_peaks(&json!({"id": id, "track": 0, "per_s": 50}))
        .unwrap();
    assert_eq!(v["per_s"], 50);
    let b = idn_common::text::unbase64(v["pairs"].as_str().unwrap()).unwrap();
    assert_eq!(b.len(), 2 * 100, "2 s at 50 a second");
    // The sound peaks near ±0.3: about ±38 of 127.
    let hi = b.chunks(2).map(|p| p[1] as i8).max().unwrap();
    assert!((25..=40).contains(&hi), "{hi}");
    let m = s
        .recording_peaks(&json!({"id": id, "track": "mix"}))
        .unwrap();
    assert_eq!(
        (m["per_s"].as_u64(), m["of"].as_str()),
        (Some(100), Some("tracks"))
    );
    // A track with no waveform data, and densities out of range: refused.
    assert!(s.recording_peaks(&json!({"id": id, "track": 1})).is_err());
    assert!(
        s.recording_peaks(&json!({"id": id, "track": 0, "per_s": 0}))
            .is_err()
    );
    assert!(
        s.recording_peaks(&json!({"id": id, "track": 0, "per_s": 5000}))
            .is_err()
    );
    assert!(s.recording_peaks(&json!({"id": id, "track": 9})).is_err());
}

/// The description: what the player's `load` takes (length, grid, tracks, mix,
/// markers), its links under a token; a second ask gives the same links (cached by the
/// browser); the links answer the segments, waveforms and description, with their
/// headers; another version, a track or index not there, a method other than GET or
/// HEAD: refused.
#[test]
fn a_recording_is_described_and_served_over_its_links() {
    let (_base, s, id) = library("lib-play-links", 120_000);
    let base = "http://example.test:1";
    let d = s.recording_play(&json!({"id": id}), base).unwrap();
    assert_eq!(d["mode"], "tracks");
    assert_eq!(
        (d["durationMs"].as_u64(), d["segmentMs"].as_u64()),
        (Some(2500), Some(1000))
    );
    assert_eq!(
        (d["segments"].as_u64(), d["sampleRate"].as_u64()),
        (Some(3), Some(48_000))
    );
    let tracks = d["tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(
        (tracks[0]["id"].as_u64(), tracks[0]["channels"].as_u64()),
        (Some(0), Some(1))
    );
    assert_eq!(
        (tracks[1]["name"].as_str(), tracks[1]["channels"].as_u64()),
        (Some("Keys"), Some(2))
    );
    assert!(tracks[1]["peaksUrl"].is_null(), "no waveform data");
    assert_eq!(d["missing"], json!(["Gone"]));
    assert_eq!(
        (d["mix"]["channels"].as_u64(), d["mix"]["source"].as_str()),
        (Some(2), Some("sum"))
    );
    let markers = d["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 2);
    assert_eq!(
        (markers[1]["atMs"].as_f64(), markers[1]["text"].as_str()),
        (Some(1500.0), Some("Song"))
    );
    assert_eq!(markers[1]["kind"], "song");
    let seg = d["urls"]["segment"].as_str().unwrap();
    assert!(seg.starts_with(&format!("{base}/lib/")), "{seg}");
    assert!(seg.ends_with("/{track}/{index}.opus"), "{seg}");
    // The same links again, and in the mix's mode.
    let d2 = s
        .recording_play(&json!({"id": id, "mode": "mix"}), base)
        .unwrap();
    assert_eq!(d2["urls"]["segment"], d["urls"]["segment"]);
    assert_eq!(d2["mode"], "mix");

    let req = |method: &str, url: &str, headers: &[(&str, &str)]| {
        let rest = url.strip_prefix(base).unwrap();
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        idn_web::Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
            peer: std::net::Ipv4Addr::LOCALHOST.into(),
            tls: false,
        }
    };
    let get = |url: &str| s.play_answer(&req("GET", url, &[])).unwrap();
    let url = |track: &str, index: u64| {
        seg.replace("{track}", track)
            .replace("{index}", &index.to_string())
    };
    let a = get(&url("1", 2));
    assert_eq!(a.status, "200 OK");
    assert_eq!(a.ctype, "audio/ogg");
    let header = |a: &idn_web::Response, k: &str| {
        a.headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        header(&a, "Access-Control-Allow-Origin").as_deref(),
        Some("*")
    );
    assert!(header(&a, "Cache-Control").unwrap().contains("immutable"));
    let tag = header(&a, "ETag").unwrap();
    let (r, out) = decode(&a.body);
    assert_eq!((r.channels, out[0].len()), (2, 24_000), "the last: 500 ms");
    // Asked again: the same bytes, kept; with its tag: not modified; HEAD: its length.
    assert_eq!(get(&url("1", 2)).body, a.body);
    let not = s
        .play_answer(&req("GET", &url("1", 2), &[("if-none-match", &tag)]))
        .unwrap();
    assert_eq!(not.status, "304 Not Modified");
    let head = s.play_answer(&req("HEAD", &url("1", 2), &[])).unwrap();
    assert_eq!(
        (head.length, head.body.len()),
        (Some(a.body.len() as u64), 0)
    );
    // The mix and the waveforms over the links; the description.
    assert_eq!(get(&url("mix", 0)).status, "200 OK");
    let p = get(tracks[0]["peaksUrl"].as_str().unwrap());
    assert_eq!(p.status, "200 OK");
    let pv: Value = serde_json::from_slice(&p.body).unwrap();
    assert_eq!(pv["per_s"], 100);
    let again: Value =
        serde_json::from_slice(&get(d["urls"]["description"].as_str().unwrap()).body).unwrap();
    assert_eq!(again["urls"], d["urls"]);
    // Refused: past the last segment, a track not there, another version, POST.
    assert_eq!(get(&url("1", 3)).status, "404 Not Found");
    assert_eq!(get(&url("2", 0)).status, "404 Not Found");
    assert_eq!(get(&url("x", 0)).status, "404 Not Found");
    let ver = d["version"].as_str().unwrap();
    assert_eq!(get(&url("0", 0).replace(ver, "0000")).status, "410 Gone");
    assert_eq!(
        s.play_answer(&req("POST", &url("0", 0), &[]))
            .unwrap()
            .status,
        "404 Not Found"
    );
    // A token never given: not one of these (the play links' own answer then).
    assert!(
        s.play_answer(&req(
            "GET",
            &format!("{base}/lib/{}/x", "0".repeat(32)),
            &[]
        ))
        .is_none()
    );
    // A track file changed: another version, other links.
    let dir = s.recording_dir(&id).unwrap();
    wav(
        &dir.join("01 Vox.wav"),
        48_000,
        &[music(96_000, 48_000, 0.5)],
    );
    let d3 = s.recording_play(&json!({"id": id}), base).unwrap();
    assert_ne!(d3["version"], d["version"]);
    assert_eq!(d3["durationMs"], 2500, "the longest track's");
}

/// A recording still being made, or a copy of one still coming in, is not played; nor
/// a request with a field it doesn't know, another mode, or a density out of range.
#[test]
fn refusals() {
    let (_base, s, id) = library("lib-play-refused", 48_000);
    let base = "http://example.test:1";
    let dir = s.recording_dir(&id).unwrap();
    crate::recording::mark_growing(&dir).unwrap();
    assert_eq!(
        s.recording_play(&json!({"id": id}), base).unwrap_err(),
        GROWING
    );
    crate::recording::clear_growing(&dir).unwrap();
    crate::recording::mark_fetching(&dir, 1.0).unwrap();
    assert_eq!(
        s.recording_peaks(&json!({"id": id, "track": 0}))
            .unwrap_err(),
        FETCHING
    );
    crate::recording::clear_growing(&dir).unwrap();
    let e = s
        .recording_play(&json!({"id": id, "mood": "mix"}), base)
        .unwrap_err();
    assert!(e.contains("mood"), "{e}");
    assert!(
        s.recording_play(&json!({"id": id, "mode": "all"}), base)
            .is_err()
    );
    assert!(
        s.recording_play(&json!({"id": id, "per_s": 0}), base)
            .is_err()
    );
    assert!(s.recording_play(&json!({"id": "nope"}), base).is_err());
    s.recording_play(&json!({"id": id}), base).unwrap();
    // The settings are checked.
    assert!(
        s.set_play_settings(PlaySettings {
            segment_ms: 500,
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        s.set_play_settings(PlaySettings {
            preroll_ms: 20,
            ..Default::default()
        })
        .is_err()
    );
    assert!(PlaySettings::default().check().is_ok());
    // Without the links, the library's own request refuses it (no play links served).
    let peer = idn_open_protocol::channel::Peer {
        fingerprint: "ab".repeat(32),
        name: "BOOTH".into(),
        kind: "app".into(),
    };
    match s.answer(
        &peer,
        kinds::RECORDING_PLAY,
        json!({"id": id}).to_string().as_bytes(),
    ) {
        idn_open_protocol::channel::Reply::Error(e) => assert_eq!(e, crate::server::NO_LINKS),
        _ => panic!("not refused"),
    }
}

/// A whole-length mixdown of the recording's main mix in the library's `Exports/` is the
/// mix; one through an edit list, or of another recording, is not.
#[test]
fn a_mixdown_in_the_library_is_the_mix() {
    let (_base, s, id) = library("lib-play-mixdown", 96_000);
    let lib = s.dir().to_owned();
    // (Sound, not a steady level: Opus takes out what doesn't move. Left as the tracks'
    // sum would never have it: the sound once, its right upside down.)
    let low = music(96_000, 48_000, 1.0);
    let neg = music(96_000, 48_000, -1.0);
    let export = |folder: &str, recording: &str, edit: Value| {
        let d = lib.join(EXPORTS).join(folder);
        std::fs::create_dir_all(&d).unwrap();
        wav(&d.join("Main.wav"), 48_000, &[low.clone(), neg.clone()]);
        let about = json!({"recording": recording, "edit": edit, "from_s": 0.0, "to_s": 2.0,
            "files": [{"what": "main", "file": "Main.wav"}]});
        std::fs::write(d.join(EXPORT_ABOUT), about.to_string()).unwrap();
    };
    export("Other", "Another", Value::Null);
    export("Edited", "Rec", json!("Short"));
    let (sess, _) = s.play_session(&id).unwrap();
    assert!(matches!(sess.mix, Mix::Sum));
    export("Rec main", "Rec", Value::Null);
    let (sess, _) = s.play_session(&id).unwrap();
    let Mix::Mixdown { path, .. } = &sess.mix else {
        panic!("no mixdown");
    };
    assert_eq!(path, "Exports/Rec main/Main.wav");
    let (_, out) = decode(&make_segment(&sess, Pick::Mix, 1).unwrap());
    let (lag, err) = best_lag(&out[0], &low, 48_000);
    assert!(lag == 0 && err < 0.03, "the mixdown's left: {lag} {err}");
    let (lag, err) = best_lag(&out[1], &neg, 48_000);
    assert!(lag == 0 && err < 0.03, "the mixdown's right: {lag} {err}");
}

/// What the browser's player reads of every WAV it may meet: its rate, where its sound
/// starts and its frames.
#[test]
fn the_sound_of_odd_wavs() {
    let d = idn_common::testing::TempDir::new("lib-play-odd-wavs");
    let want = [
        ("as written", Some((48_000, 58, 4))),
        ("not brought up to date", Some((48_000, 58, 4))),
        ("no size known", Some((48_000, 58, 4))),
        ("cut short", Some((48_000, 58, 2))),
        ("header behind its sound", Some((48_000, 58, 2))),
        ("markers after its sound", Some((48_000, 58, 4))),
        ("chunks before its sound", Some((44_100, 68, 2))),
        ("an extensible format", Some((48_000, 68, 2))),
        ("sixty-four chunks first", Some((48_000, 556, 2))),
        ("its sound past 64 KB", None),
        ("a long format", Some((48_000, 2028, 2))),
        ("8-bit samples", None),
        ("no channels", None),
        ("no rate", None),
        ("a short format", None),
        ("sound before its format", None),
        ("no sound", None),
        ("cut in its format", None),
        ("cut in its head", None),
        ("an RF64", None),
    ];
    let files = idn_common::testing::odd_wavs();
    assert_eq!(files.len(), want.len());
    for ((name, bytes), (of, want)) in files.into_iter().zip(want) {
        assert_eq!(name, of);
        let path = d.join("x.wav");
        std::fs::write(&path, bytes).unwrap();
        let got = source::part(Bytes::File(path)).ok();
        assert_eq!(got.map(|p| (p.rate, p.data_at, p.frames)), want, "{name}");
    }
}

/// A token for a recording's playing past its end: refused, and one never given isn't one.
#[test]
fn a_token_past_its_end_plays_nothing() {
    let (_base, s, id) = library("lib-play-ended", 48_000);
    s.recording_play(&json!({"id": id}), "https://lib.example")
        .unwrap();
    let (token, ver) = {
        let t = s.playback.tokens.lock_ok();
        let (token, g) = t.iter().next().unwrap();
        (token.clone(), g.session.ver.clone())
    };
    let get = |token: &str| {
        let path = format!("/lib/{token}/{ver}/recording.json");
        let r = idn_web::Request {
            method: "GET".into(),
            path: path.clone(),
            query: String::new(),
            headers: Default::default(),
            body: Vec::new(),
            peer: "10.0.0.8".parse().unwrap(),
            tls: true,
        };
        s.playback.answer(&r, &path)
    };
    assert_eq!(get(&token).unwrap().status, "200 OK");
    assert!(get("0123").is_none());
    if let Some(g) = s.playback.tokens.lock_ok().get_mut(&token) {
        g.until = idn_common::epoch::secs();
    }
    let r = get(&token).unwrap();
    assert_eq!(r.status, "403 Forbidden");
    assert!(String::from_utf8_lossy(&r.body).contains("the link has ended"));
}
