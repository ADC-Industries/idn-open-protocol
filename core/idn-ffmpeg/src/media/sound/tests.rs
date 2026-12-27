use super::*;
use idn_common::testing::{TempDir, skip};

const LIMIT: Duration = Duration::from_secs(60);

fn never() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// `secs` seconds of a 1 kHz tone at half scale, the same in each of `channels`.
fn tone(rate: u32, channels: usize, secs: usize) -> Vec<f32> {
    (0..rate as usize * secs)
        .flat_map(|i| {
            let x = (i as f32 * 1000.0 * std::f32::consts::TAU / rate as f32).sin();
            std::iter::repeat_n(0.5 * x, channels)
        })
        .collect()
}

/// `file`'s sound at `rate`: its samples (interleaved), and what it says of itself.
fn read(file: &Path, rate: u32, channels: u16) -> (Vec<f32>, AudioInfo) {
    let cfg = AudioReaderConfig {
        sample_rate: rate,
        channels,
        ..Default::default()
    };
    let mut r = AudioReader::open(file, cfg).unwrap();
    let mut out = vec![0f32; r.length().unwrap() as usize * usize::from(channels)];
    r.read(0, &mut out).unwrap();
    (out, r.info().clone())
}

/// Each format from sound at 96, 48 and 44.1 kHz, mono and stereo, in pieces of any
/// length: the codec, rate and channels asked for, as long as the sound, as loud.
#[test]
fn each_format_is_written_whole() {
    let d = TempDir::new("sound-writer");
    for (format, codec) in [
        (SoundFormat::Mp3 { kbps: 192 }, "mp3"),
        (SoundFormat::Opus { kbps: 128 }, "opus"),
        (SoundFormat::Flac, "flac"),
    ] {
        if let Err(e) = can_make_sound(format) {
            skip("ffmpeg", e);
            continue;
        }
        for (rate, channels) in [(96_000, 2), (48_000, 1), (44_100, 2)] {
            let file = d.path().join(format!("{codec}-{rate}.{codec}"));
            let sound = tone(rate, channels, 3);
            let about = SoundAbout::default();
            let mut w =
                SoundWriter::create(&file, format, rate, channels, &about, never()).unwrap();
            for piece in sound.chunks(channels * 1237) {
                w.write(piece).unwrap();
            }
            w.finish(LIMIT).unwrap();
            let (got, info) = read(&file, format.rate(rate), channels as u16);
            assert_eq!(info.codec, codec);
            assert_eq!(info.sample_rate, format.rate(rate));
            assert_eq!(info.channels as usize, channels);
            let secs = got.len() as f64 / channels as f64 / f64::from(format.rate(rate));
            assert!((secs - 3.0).abs() < 0.1, "{format:?} at {rate}: {secs} s");
            let mid = &got[got.len() / 3..got.len() / 2];
            let peak = mid.iter().fold(0f32, |m, x| m.max(x.abs()));
            assert!((peak - 0.5).abs() < 0.05, "{format:?} at {rate}: {peak}");
            if format == SoundFormat::Flac {
                // (24 bits of it, exactly in place.)
                assert_eq!(got.len(), sound.len());
                let off = got.iter().zip(&sound).map(|(a, b)| (a - b).abs());
                assert!(off.fold(0f32, f32::max) < 1.0 / 4_000_000.0);
            }
        }
    }
}

/// Its stop flag set ends the writing with `Interrupted`, the end of the file too.
#[test]
fn a_stop_ends_it() {
    if let Err(e) = can_make_sound(SoundFormat::Flac) {
        skip("ffmpeg", e);
        return;
    }
    let d = TempDir::new("sound-writer-stop");
    let (about, sound) = (SoundAbout::default(), tone(48_000, 2, 1));
    let open = |name: &str, stop: &Arc<AtomicBool>| {
        let to = d.path().join(name);
        SoundWriter::create(&to, SoundFormat::Flac, 48_000, 2, &about, stop.clone()).unwrap()
    };
    let (a, b) = (never(), never());
    let (mut writing, mut ending) = (open("a.flac", &a), open("b.flac", &b));
    writing.write(&sound).unwrap();
    ending.write(&sound).unwrap();
    a.store(true, Ordering::Relaxed);
    b.store(true, Ordering::Relaxed);
    let e = writing.write(&sound).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    let e = ending.finish(LIMIT).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
}
