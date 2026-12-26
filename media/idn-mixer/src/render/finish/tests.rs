//! The finishing's tests: generated sound through measuring, the plan, the limiter, the
//! WAV writer, and (where the machine has it) the `ffmpeg` program.

use super::*;
use crate::testkit::read_wav;
use idn_common::testing::TempDir;

const RATE: u32 = 48_000;

/// Raw sound of `ch` (planar) in `dir`.
fn raw(dir: &Path, name: &str, rate: u32, ch: &[Vec<f32>]) -> Raw {
    let mut w = RawWriter::create(&dir.join(name), rate, ch.len()).unwrap();
    let refs: Vec<&[f32]> = ch.iter().map(Vec::as_slice).collect();
    // (In uneven pieces, as a desk's blocks come.)
    let n = ch[0].len();
    let mut at = 0;
    while at < n {
        let k = 1000.min(n - at);
        let part: Vec<&[f32]> = refs.iter().map(|c| &c[at..at + k]).collect();
        w.write(&part, k).unwrap();
        at += k;
    }
    assert_eq!(w.frames(), n as u64);
    w.done().unwrap()
}

fn sine(freq: f64, db: f32, seconds: f64, rate: u32) -> Vec<f32> {
    let a = f64::from(lin(db));
    (0..(seconds * f64::from(rate)) as usize)
        .map(|k| (a * (std::f64::consts::TAU * freq * k as f64 / f64::from(rate)).sin()) as f32)
        .collect()
}

fn job(plan: Plan, format: Format) -> Job<'static> {
    Job {
        plan,
        fades: Fades::default(),
        format,
        tags: &[],
        chapters: &[],
        ffmpeg: None,
    }
}

fn go() -> AtomicBool {
    AtomicBool::new(false)
}

/// The standard's check through the raw file: a 997 Hz sine at −23 dBFS on both sides
/// reads −23 LUFS; its peaks are its level; silence reads as silence.
#[test]
fn measures_loudness_and_peaks() {
    let d = TempDir::new("finish-measure");
    let s = sine(997.0, -23.0, 5.0, RATE);
    let r = raw(d.path(), "a.f32", RATE, &[s.clone(), s]);
    assert_eq!((r.frames, r.channels), (5 * u64::from(RATE), 2));
    let m = measure(&r, &go()).unwrap();
    assert!((m.lufs + 23.0).abs() < 0.2, "{m:?}");
    assert!((m.peak + 23.0).abs() < 0.1, "{m:?}");
    assert!((m.true_peak + 23.0).abs() < 0.2, "{m:?}");
    let quiet = raw(d.path(), "q.f32", RATE, &[vec![0.0; 48_000]]);
    let m = measure(&quiet, &go()).unwrap();
    assert!(m.lufs <= -70.0 && m.peak == -144.0 && m.true_peak == -144.0);
    assert_eq!(
        Plan::of(
            m,
            Target {
                lufs: -16.0,
                true_peak: -1.0
            }
        ),
        Plan::AS_IT_IS
    );
}

/// A tone at a quarter of the rate, sampled between its crests: every sample is 3 dB
/// under the crest; the true peak finds the crest.
#[test]
fn true_peak_sees_between_the_samples() {
    let d = TempDir::new("finish-tp");
    let s: Vec<f32> = (0..48_000)
        .map(|k| {
            (std::f64::consts::FRAC_PI_2 * k as f64 + std::f64::consts::FRAC_PI_4).sin() as f32
        })
        .collect();
    let m = measure(&raw(d.path(), "a.f32", RATE, &[s]), &go()).unwrap();
    assert!((m.peak + 3.01).abs() < 0.05, "{m:?}");
    assert!(m.true_peak > -0.5 && m.true_peak < 0.3, "{m:?}");
}

/// The gain is the way to the target; a limiter only when the true peak would pass.
#[test]
fn the_plan_limits_only_where_needed() {
    let t = Target {
        lufs: -16.0,
        true_peak: -1.0,
    };
    let m = Measured {
        lufs: -20.0,
        true_peak: -9.0,
        peak: -9.5,
    };
    assert_eq!(
        Plan::of(m, t),
        Plan {
            gain_db: 4.0,
            ceiling_db: None
        }
    );
    let loud = Measured {
        lufs: -20.0,
        true_peak: -3.0,
        peak: -3.4,
    };
    let p = Plan::of(loud, t);
    assert_eq!(p.gain_db, 4.0);
    assert!((p.ceiling_db.unwrap() + 1.5).abs() < 0.01, "{p:?}");
}

/// The limiter: nothing over its ceiling, the sound in step (no delay in what comes
/// out), and sound far from a peak untouched.
#[test]
fn the_limiter_holds_its_ceiling() {
    let mut x = sine(220.0, -20.0, 1.0, RATE);
    // A burst four times over the ceiling, 10 ms long, in the middle.
    for (k, s) in x.iter_mut().enumerate().skip(24_000).take(480) {
        *s = if k % 2 == 0 { 0.9 } else { -0.9 };
    }
    let ceiling = lin(-12.0);
    let mut l = Limiter::new(-12.0, RATE, 1);
    let mut y = Vec::new();
    for s in &x {
        l.frame(std::slice::from_ref(s), &mut y);
    }
    l.flush(&mut y);
    assert_eq!(y.len(), x.len());
    assert!(y.iter().all(|s| s.abs() <= ceiling * 1.0001));
    // Before the look-ahead reaches the burst, and long after it: as it went in.
    assert_eq!(y[..23_000], x[..23_000]);
    for k in 44_000..48_000 {
        assert!((y[k] - x[k]).abs() < 2e-3, "frame {k}");
    }
    // The burst itself is there, turned down (not muted).
    assert!(y[24_100].abs() > ceiling * 0.9);
    // Shorter than its look-ahead: still all of it out.
    let mut l = Limiter::new(-12.0, RATE, 2);
    let mut y = Vec::new();
    l.frame(&[0.1, 0.2], &mut y);
    l.flush(&mut y);
    assert_eq!(y, [0.1, 0.2]);
}

/// Sharp clicks on a quiet tone, to a loudness target: what comes out has its true peak
/// under the target's (the ceiling for sample peaks alone left it over).
#[test]
fn clicks_stay_under_the_true_peak_asked() {
    let d = TempDir::new("finish-fit");
    let mut x = sine(440.0, -20.0, 6.0, RATE);
    // A click of 1 ms at full scale every second, off the sample grid's symmetry.
    for c in 0..6 {
        for (k, s) in x.iter_mut().skip(c * 48_000 + 5_000).take(48).enumerate() {
            *s = if k % 3 == 0 { 1.0 } else { -0.7 };
        }
    }
    let r = raw(d.path(), "clicks.f32", RATE, &[x.clone(), x]);
    let target = Target {
        lufs: -16.0,
        true_peak: -1.0,
    };
    let m = measure(&r, &go()).unwrap();
    let first = Plan::of(m, target);
    assert!(first.ceiling_db.is_some(), "{m:?}: {first:?}");
    let plan = fit(&r, first, target, Fades::default(), &go()).unwrap();
    assert!(
        plan.ceiling_db <= first.ceiling_db,
        "{plan:?} after {first:?}"
    );
    assert_eq!(plan.gain_db, first.gain_db);
    let dst = d.path().join("out.wav");
    finish(
        &r,
        &dst,
        &job(plan, Format::Wav { float: true }),
        &go(),
        &|_| {},
    )
    .unwrap();
    let (_, ch) = read_wav(&dst);
    let out = raw(d.path(), "out.f32", RATE, &[ch[0].clone(), ch[1].clone()]);
    let after = measure(&out, &go()).unwrap();
    assert!(after.true_peak <= -1.0 + 0.01, "{after:?} with {plan:?}");
    // A plan with no limiter is left as it is.
    assert_eq!(
        fit(&r, Plan::AS_IT_IS, target, Fades::default(), &go()).unwrap(),
        Plan::AS_IT_IS
    );
}

/// A WAV with a gain and fades: as long as the sound, silent at both ends, the gain in
/// the middle; 24-bit and float.
#[test]
fn a_wav_with_gain_and_fades() {
    let d = TempDir::new("finish-wav");
    let r = raw(
        d.path(),
        "a.f32",
        RATE,
        &[vec![0.25; 96_000], vec![-0.25; 96_000]],
    );
    for (float, tol) in [(true, 1e-6), (false, 1e-5)] {
        let dst = d.path().join(if float { "f.wav" } else { "i.wav" });
        let mut j = job(
            Plan {
                gain_db: 6.0206,
                ceiling_db: None,
            },
            Format::Wav { float },
        );
        j.fades = Fades {
            in_s: 0.5,
            out_s: 0.25,
        };
        let seen = std::cell::Cell::new(0f32);
        finish(&r, &dst, &j, &go(), &|p| seen.set(p)).unwrap();
        assert_eq!(seen.get(), 1.0);
        assert!(!part_of(&dst).exists());
        let (rate, ch) = read_wav(&dst);
        assert_eq!((rate, ch.len(), ch[0].len()), (RATE, 2, 96_000));
        assert_eq!(ch[0][0], 0.0);
        assert!(
            (ch[0][12_000] - 0.25).abs() < 0.01,
            "half way up: {}",
            ch[0][12_000]
        );
        assert!((ch[0][48_000] - 0.5).abs() < tol);
        assert!((ch[1][48_000] + 0.5).abs() < tol);
        assert!(ch[0][95_999].abs() < 1e-4);
    }
}

/// To a loudness target: quiet speech-like sound with loud clicks comes out at the
/// target's loudness with its true peak under the target's.
#[test]
fn finished_to_a_loudness_target() {
    let d = TempDir::new("finish-target");
    let mut s = sine(440.0, -26.0, 8.0, RATE);
    for at in (20_000..s.len()).step_by(40_000) {
        // (Between-sample crests too: a quarter-rate burst.)
        for k in 0..20 {
            s[at + k] += 0.4
                * (std::f64::consts::FRAC_PI_2 * k as f64 + std::f64::consts::FRAC_PI_4).sin()
                    as f32;
        }
    }
    let r = raw(d.path(), "a.f32", RATE, &[s.clone(), s]);
    let t = Target {
        lufs: -16.0,
        true_peak: -1.0,
    };
    let m = measure(&r, &go()).unwrap();
    let plan = Plan::of(m, t);
    assert!(
        plan.gain_db > 8.0 && plan.ceiling_db.is_some(),
        "{m:?} {plan:?}"
    );
    let dst = d.path().join("out.wav");
    finish(
        &r,
        &dst,
        &job(plan, Format::Wav { float: true }),
        &go(),
        &|_| {},
    )
    .unwrap();
    let (_, ch) = read_wav(&dst);
    let after = measure(&raw(d.path(), "b.f32", RATE, &ch), &go()).unwrap();
    assert!(after.true_peak <= t.true_peak + 0.05, "{after:?}");
    // (The limiter takes a little off the clicks only.)
    assert!((after.lufs - t.lufs).abs() < 0.7, "{after:?}");
}

/// Stopped when asked: an error, and nothing left behind.
#[test]
fn cancelled_leaves_nothing() {
    let d = TempDir::new("finish-cancel");
    let r = raw(d.path(), "a.f32", RATE, &[vec![0.1; 48_000]]);
    let dst = d.path().join("out.wav");
    let stop = AtomicBool::new(true);
    let e = finish(
        &r,
        &dst,
        &job(Plan::AS_IT_IS, Format::Wav { float: true }),
        &stop,
        &|_| {},
    );
    assert_eq!(e.unwrap_err(), "cancelled");
    assert!(!dst.exists() && !part_of(&dst).exists());
    assert_eq!(
        measure(&r, &stop).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    // An encoded format without the program: said, not tried.
    let e = finish(
        &r,
        &d.path().join("o.mp3"),
        &job(Plan::AS_IT_IS, Format::Mp3 { kbps: 128 }),
        &go(),
        &|_| {},
    );
    let e = e.unwrap_err();
    assert_eq!(
        idn_common::ffmpeg::code_of(&e),
        Some(idn_common::ffmpeg::NOT_FOUND),
        "{e}"
    );
}

/// Tags and chapters as the metadata file has them; times as chapter comments do.
#[test]
fn metadata_text() {
    let tags = [("title".to_owned(), "Hope = joy; #1".to_owned())];
    let ch = [
        Chapter {
            at_s: 0.0,
            name: "Welcome".into(),
        },
        Chapter {
            at_s: 61.5,
            name: "Song\none".into(),
        },
        Chapter {
            at_s: 500.0,
            name: "past the end".into(),
        },
    ];
    let m = ffmeta(&tags, &ch, 120.0);
    assert!(
        m.starts_with(";FFMETADATA1\ntitle=Hope \\= joy\\; \\#1\n"),
        "{m}"
    );
    assert!(m.contains("[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=61500\ntitle=Welcome\n"));
    assert!(
        m.contains("START=61500\nEND=120000\ntitle=Song\\\none\n"),
        "{m}"
    );
    assert!(!m.contains("past the end"));
    assert_eq!(clock(3_661.5), "01:01:01.500");
}

/// What `ffprobe` says of `file` for `entries`.
fn probe(ffprobe: &Path, file: &Path, args: &[&str]) -> String {
    let o = Command::new(ffprobe)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(file)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// MP3, Opus and FLAC through the `ffmpeg` program (skipped on a machine without it):
/// each a file of the sound's length, with its tags and its chapters.
#[test]
fn encoded_with_tags_and_chapters() {
    let (Some(ffmpeg), Some(ffprobe)) = (
        idn_common::paths::find_program("ffmpeg", true),
        idn_common::paths::find_program("ffprobe", true),
    ) else {
        idn_common::testing::skip("ffmpeg", "no ffmpeg or ffprobe here");
        return;
    };
    let d = TempDir::new("finish-encode");
    let s = sine(440.0, -12.0, 4.0, RATE);
    let r = raw(d.path(), "a.f32", RATE, &[s.clone(), s]);
    let tags = [
        ("title".to_owned(), "Sunday".to_owned()),
        ("artist".to_owned(), "The band".to_owned()),
    ];
    let chapters = [
        Chapter {
            at_s: 0.0,
            name: "Welcome".into(),
        },
        // (Past the half second: the Ogg writer's own comment had it a second late.)
        Chapter {
            at_s: 2.891,
            name: "Song one".into(),
        },
    ];
    for format in [
        Format::Mp3 { kbps: 128 },
        Format::Opus { kbps: 96 },
        Format::Flac,
    ] {
        let dst = d.path().join(format!("out.{}", format.ext()));
        let j = Job {
            plan: Plan::AS_IT_IS,
            fades: Fades::default(),
            format,
            tags: &tags,
            chapters: &chapters,
            ffmpeg: Some(&ffmpeg),
        };
        finish(&r, &dst, &j, &go(), &|_| {}).unwrap_or_else(|e| panic!("{format:?}: {e}"));
        // Nothing but the file left.
        let left: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".part"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let v: serde_json::Value = serde_json::from_str(&probe(
            &ffprobe,
            &dst,
            &["-show_format", "-show_streams", "-show_chapters"],
        ))
        .unwrap();
        let secs: f64 = v["format"]["duration"].as_str().unwrap().parse().unwrap();
        assert!((secs - 4.0).abs() < 0.1, "{format:?}: {secs} s");
        // (Ogg keeps its tags on the stream; the others on the file.)
        let all = v.to_string().to_lowercase();
        assert!(all.contains("\"title\":\"sunday\""), "{format:?}: {all}");
        assert!(all.contains("the band"), "{format:?}: {all}");
        assert!(all.contains("song one"), "{format:?}: chapters: {all}");
        assert_eq!(
            v["chapters"].as_array().map_or(0, Vec::len),
            2,
            "{format:?}: {all}"
        );
        let at: f64 = v["chapters"][1]["start_time"]
            .as_str()
            .and_then(|t| t.parse().ok())
            .unwrap_or(-1.0);
        assert!((at - 2.891).abs() < 0.002, "{format:?}: chapter at {at}");
    }
    // A path given with no program at it: the same answer as a missing one.
    let bad = Job {
        ffmpeg: Some(Path::new("/nowhere/ffmpeg")),
        ..job(Plan::AS_IT_IS, Format::Flac)
    };
    let e = finish(&r, &d.path().join("x.flac"), &bad, &go(), &|_| {}).unwrap_err();
    assert_eq!(
        idn_common::ffmpeg::code_of(&e),
        Some(idn_common::ffmpeg::NOT_FOUND),
        "{e}"
    );
}

/// The encoder is started with what it is given to do, and every secret of IDN's taken out
/// of its environment.
#[test]
fn the_encoder_isnt_given_idns_secrets() {
    use idn_common::switches::{ALL, Kind};
    let cmd = encoder(Path::new("ffmpeg"), vec!["-y".into()]);
    assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["-y"]);
    let taken: Vec<_> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_str().unwrap(), v.is_none()))
        .collect();
    let mut secrets = ALL.iter().filter(|s| s.kind == Kind::Secret);
    assert!(secrets.all(|s| taken.contains(&(s.name, true))));
}

/// An encoder that takes no sound is stopped by a cancel, though the export's thread waits
/// in a write to it (nothing ended it, nor the desk's stop), and leaves no file.
#[cfg(unix)]
#[test]
fn a_cancel_ends_an_encoder_that_hangs() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TempDir::new("mixer-encoder-hangs");
    let program = dir.join("encoder.sh");
    std::fs::write(&program, "#!/bin/sh\nexec sleep 600\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let job = Job {
        plan: Plan::AS_IT_IS,
        fades: Default::default(),
        format: Format::Flac,
        tags: &[],
        chapters: &[],
        ffmpeg: Some(&program),
    };
    let dst = dir.join("main.flac");
    let (watch, cancel) = (Watch::default(), AtomicBool::new(false));
    let began = Instant::now();
    std::thread::scope(|s| {
        let _end = watch.ending();
        s.spawn(|| watch.run(&cancel));
        let mut out = Stream::open(&dst, RATE, 2, u64::from(RATE) * 60, &job, &watch).unwrap();
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::Relaxed);
        });
        let sound = vec![0.1f32; 4096];
        // (Its pipe is full after a few of these.)
        let ended = (0..1000).find_map(|_| out.write(&[&sound, &sound], 4096).err());
        assert!(ended.is_some_and(|e| e.contains("ffmpeg stopped")));
    });
    assert!(began.elapsed() < Duration::from_secs(60));
    let left = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 1, "the program alone");
}
