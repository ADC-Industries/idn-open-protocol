use super::*;
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;

const RATE: u32 = 48_000;

/// A second of a slow ramp from −1 to 1, then a second of silence with one click.
fn sound() -> Vec<f32> {
    let n = RATE as usize;
    let mut s: Vec<f32> = (0..n).map(|k| k as f32 / n as f32 * 2.0 - 1.0).collect();
    s.extend(std::iter::repeat_n(0.0, n));
    s[n + 10_000] = 0.5;
    s[n + 10_001] = -0.25;
    s
}

/// Written as the track comes, in uneven pieces: a pair for every 256 samples that holds
/// them, the last a short one; the header says the length once finished, and a file
/// still being written is read as far as it goes.
#[test]
fn written_as_the_track_comes() {
    let d = TempDir::new("peaks-write");
    let p = d.path().join("01 Kick.peaks");
    assert_eq!(path_for(&d.path().join("01 Kick.wav")), p);
    let s = sound();
    // (Not a whole number of pairs.)
    let s = &s[..s.len() - 100];
    let mut w = PeaksWriter::create(&p, RATE).unwrap();
    let mut at = 0;
    for step in [1usize, 255, 256, 257, 1000, 48_000].iter().cycle() {
        if at >= s.len() {
            break;
        }
        let k = (*step).min(s.len() - at);
        w.push(&s[at..at + k]).unwrap();
        at += k;
        if at == 48_000 + 1769 {
            // Growing: read up to what was flushed, its length from its pairs.
            let r = read(&p, 256, 0, None).unwrap();
            assert!(r.growing);
            assert!(r.frames >= 40_000 && r.frames <= at as u64, "{}", r.frames);
            assert_eq!(r.frames % 256, 0);
        }
    }
    w.finish().unwrap();
    let r = read(&p, 256, 0, None).unwrap();
    assert_eq!((r.rate, r.level, r.from, r.growing), (RATE, 256, 0, false));
    assert_eq!(r.frames, s.len() as u64);
    assert_eq!(r.min.len(), s.len().div_ceil(256));
    assert_eq!(r.max.len(), r.min.len());
    // Each pair holds its samples, and is close to them.
    for (i, c) in s.chunks(256).enumerate() {
        let lo = c.iter().copied().fold(f32::MAX, f32::min) * 127.0;
        let hi = c.iter().copied().fold(f32::MIN, f32::max) * 127.0;
        assert!(
            f32::from(r.min[i]) <= lo && f32::from(r.min[i]) > lo - 1.01,
            "pair {i}"
        );
        assert!(
            f32::from(r.max[i]) >= hi && f32::from(r.max[i]) < hi + 1.01,
            "pair {i}"
        );
    }
    // The ramp's ends, the silence, the click.
    assert_eq!((r.min[0], *r.max.last().unwrap()), (-127, 0));
    let click = (48_000 + 10_000) / 256;
    assert_eq!((r.min[click], r.max[click]), (-32, 64));
    assert_eq!((r.min[click + 1], r.max[click + 1]), (0, 0));
}

/// Coarser levels and ranges from the same pairs: a level's pair is the lowest and
/// highest of the pairs under it; a range starts at a multiple of the level and ends at
/// `to` or the cap.
#[test]
fn read_at_any_level_and_range() {
    let d = TempDir::new("peaks-read");
    let p = d.path().join("t.peaks");
    let s = sound();
    let mut w = PeaksWriter::create(&p, RATE).unwrap();
    w.push(&s).unwrap();
    w.finish().unwrap();
    let fine = read(&p, 256, 0, None).unwrap();
    for level in [4096u32, 65_536, 1000] {
        let r = read(&p, level, 0, None).unwrap();
        let group = level.div_ceil(256) as usize;
        assert_eq!(r.level as usize, group * 256);
        assert_eq!(r.min.len(), s.len().div_ceil(group * 256));
        for (i, (lo, hi)) in r.min.iter().zip(&r.max).enumerate() {
            let under = i * group..((i + 1) * group).min(fine.min.len());
            assert_eq!(*lo, *fine.min[under.clone()].iter().min().unwrap());
            assert_eq!(*hi, *fine.max[under].iter().max().unwrap());
        }
    }
    // A range: from the level's multiple at or before `from`, to the pair holding `to`.
    let r = read(&p, 4096, 50_000, Some(60_000)).unwrap();
    assert_eq!((r.from, r.min.len()), (49_152, 3));
    assert_eq!(r.max.iter().copied().max(), Some(64));
    // Past the end: nothing; a level below the file's: the file's.
    let r = read(&p, 4096, 10_000_000, None).unwrap();
    assert!(r.min.is_empty() && r.frames == s.len() as u64);
    assert_eq!(read(&p, 1, 0, Some(256)).unwrap().level, 256);
    // No more than the cap at once.
    let long = d.path().join("long.peaks");
    let mut w = PeaksWriter::create(&long, RATE).unwrap();
    w.push(&vec![0.1; 256 * (PAIRS_MAX + 500)]).unwrap();
    w.finish().unwrap();
    assert_eq!(read(&long, 256, 0, None).unwrap().min.len(), PAIRS_MAX);
    // Not a peaks file: said.
    std::fs::write(d.path().join("x.peaks"), b"RIFF....WAVEfmt ............").unwrap();
    assert!(read(&d.path().join("x.peaks"), 256, 0, None).is_err());
}

/// Made from a track's files, its later part included: the same as written live.
#[test]
fn made_from_a_tracks_files() {
    let d = TempDir::new("peaks-make");
    let s = sound();
    let (a, b) = s.split_at(70_000);
    for (name, part) in [("02 Snare.wav", a), ("02 Snare part 2.wav", b)] {
        let mut w = WavWriter::create(&d.path().join(name), Pcm::F32, 1, RATE).unwrap();
        w.write(part).unwrap();
        w.sync().unwrap();
    }
    let track = d.path().join("02 Snare.wav");
    let out = path_for(&track);
    make(&track, &out, &AtomicBool::new(false)).unwrap();
    let live = d.path().join("live.peaks");
    let mut w = PeaksWriter::create(&live, RATE).unwrap();
    w.push(&s).unwrap();
    w.finish().unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&live).unwrap());
    // Stopped: an error, nothing left.
    let other = d.path().join("other.peaks");
    let e = make(&track, &other, &AtomicBool::new(true)).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(!other.exists() && !other.with_extension("peaks.part").exists());
}
