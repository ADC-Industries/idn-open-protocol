use super::*;
use crate::ffi::Params;
use crate::mux::{AacEncoder, Muxer, StreamSpec};
use idn_common::code::code_of;
use idn_common::testing::{TempDir, skip};

const RATE: u32 = 16_000;
/// The rate the files here are made at.
const MADE: usize = 44_100;

type Coded = (Params, Vec<(Vec<u8>, i64)>);

/// `secs` seconds of a tone of `level` as AAC packets.
fn tone(secs: usize, level: f32) -> io::Result<Coded> {
    let mut aac = AacEncoder::open(MADE as u32, 96, true)?;
    let params = aac.parameters()?;
    let s: Vec<f32> = (0..MADE * secs)
        .map(|i| level * (i as f32 * 0.0627).sin())
        .collect();
    let mut packets = aac.push(&[&s])?;
    packets.extend(aac.finish()?);
    Ok((params, packets))
}

/// A `format` file of two sound streams: three seconds of a faint tone, and a second of a
/// loud one that starts at 1.5 s. `false` (said) without an AAC encoder.
fn two_sounds(format: &str, to: &Path) -> bool {
    const WAIT: Duration = Duration::from_secs(30);
    let (faint, loud) = match (tone(3, 0.01), tone(1, 0.5)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            skip("ffmpeg", e);
            return false;
        }
    };
    let tb = (1, MADE as i32);
    let specs = [&faint, &loud].map(|(params, _)| StreamSpec {
        params,
        time_base: tb,
        frame_rate: None,
    });
    let mut mux = Muxer::open(format, &to.to_string_lossy(), &specs, &[], WAIT).unwrap();
    for (i, late, (_, packets)) in [(0, 0, &faint), (1, 3 * MADE as i64 / 2, &loud)] {
        for (data, pts) in packets {
            mux.write(i, data, pts + late, 1024, tb, true, WAIT)
                .unwrap();
        }
    }
    mux.finish(WAIT).unwrap();
    true
}

fn open(what: &Listen) -> io::Result<Hearing> {
    Hearing::open(what, Arc::default())
}

fn all(what: &Listen) -> Vec<f32> {
    let mut h = open(what).unwrap();
    let (mut all, mut buf) = (Vec::new(), vec![0f32; 1000]);
    loop {
        let n = h.read(&mut buf).unwrap();
        all.extend_from_slice(&buf[..n]);
        if n < buf.len() {
            return all;
        }
    }
}

/// Where in `s` the loud tone starts, ms.
fn starts(s: &[f32]) -> f64 {
    let i = s.iter().position(|x| x.abs() > 0.2).expect("a tone");
    i as f64 * 1000.0 / f64::from(RATE)
}

/// The stream asked for, on the file's own time though it starts later than the file: from
/// the start, and from a place in it.
#[test]
fn a_sound_that_starts_late_is_where_the_file_has_it() {
    let d = TempDir::new("media-hear-late");
    for (format, name) in [("mp4", "a.mp4"), ("matroska", "a.mkv")] {
        let path = d.join(name);
        if !two_sounds(format, &path) {
            return;
        }
        let facts = crate::media::library::facts_now(&path, Arc::default()).unwrap();
        assert_eq!(facts["audio_tracks"], 2, "{name}: counted as they are read");
        let first = Listen::whole(&path, RATE);
        let s = all(&first);
        let secs = s.len() as f64 / f64::from(RATE);
        assert!((secs - 3.0).abs() < 0.1, "{name}: {secs}");
        assert!(s.iter().all(|x| x.abs() < 0.1), "{name}: the first alone");

        let second = Listen { stream: 1, ..first };
        let s = all(&second);
        assert!((starts(&s) - 1500.0).abs() < 60.0, "{name}: {}", starts(&s));
        let secs = s.len() as f64 / f64::from(RATE);
        assert!((secs - 2.5).abs() < 0.1, "{name}: ends with it, {secs}");

        let part = Listen {
            from_ms: 1000,
            to_ms: Some(2000),
            ..second.clone()
        };
        assert_eq!(open(&part).unwrap().length_ms, Some(1000));
        let s = all(&part);
        assert_eq!(s.len(), RATE as usize, "{name}");
        assert!((starts(&s) - 500.0).abs() < 60.0, "{name}: {}", starts(&s));

        let e = open(&Listen {
            stream: 2,
            ..second
        });
        assert_eq!(code_of(&e.err().unwrap()), Code::BadRequest);
    }
}

/// What can't be read is refused with a code: a video without sound, a file that is no
/// media, one that isn't there, a part that can't be one.
#[test]
fn what_has_no_sound_is_refused() {
    let d = TempDir::new("media-hear-refused");
    let refused = |what: &Listen| {
        let e = open(what).err().unwrap();
        (code_of(&e), e.to_string())
    };
    let video = d.join("silent.y4m");
    let mut b = b"YUV4MPEG2 W16 H16 F25:1 Ip A1:1 C420mpeg2\nFRAME\n".to_vec();
    b.resize(b.len() + 16 * 16 * 3 / 2, 128);
    std::fs::write(&video, b).unwrap();
    let whole = Listen::whole(&video, RATE);
    assert_eq!(refused(&whole), (Code::Unsupported, NO_SOUND.to_owned()));
    let bad = d.join("bad.mp4");
    std::fs::write(&bad, b"not a video").unwrap();
    assert_eq!(refused(&Listen::whole(&bad, RATE)).0, Code::Unsupported);
    let none = Listen::whole(&d.join("none.mp3"), RATE);
    assert_eq!(refused(&none).0, Code::NotFound);
    let backwards = Listen {
        from_ms: 2000,
        to_ms: Some(2000),
        ..whole.clone()
    };
    assert_eq!(refused(&backwards).0, Code::BadRequest);
    let slow = Listen { rate: 100, ..whole };
    assert_eq!(refused(&slow).0, Code::BadRequest);
}

/// A damaged file is refused as unsupported, saying its name and nothing of where it is.
#[test]
fn a_damaged_file_is_unsupported_and_named_without_its_folders() {
    let d = TempDir::new("media-hear-damaged");
    let broken = d.join("Broken.mp3");
    std::fs::write(&broken, [0xFF; 4000]).unwrap();
    let e = open(&Listen::whole(&broken, RATE)).err().unwrap();
    let said = e.to_string();
    assert_eq!(code_of(&e), Code::Unsupported, "{said}");
    assert!(!said.contains(&*d.path().to_string_lossy()), "{said}");
}

/// Every channel is heard, and one that speaks alone among six isn't made faint.
#[test]
fn every_channel_is_in_the_mix() {
    let mut out = [0.0; 2];
    mono(&[0.5, -0.25], 1, &mut out);
    assert_eq!(out, [0.5, -0.25]);
    for c in 0..6 {
        let mut s = [0.0; 12];
        s[c] = 0.6;
        mono(&s, 6, &mut out);
        assert!((out[0] - 0.6 / 6f32.sqrt()).abs() < 1e-6 && out[1] == 0.0);
    }
    assert_eq!(samples(1500, 16_000), 24_000);
}
