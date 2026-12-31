//! The track player's tests: tracks made of generated WAVs in a test folder, played by
//! pulling blocks as the desk's clock does.

use super::*;
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;
use std::path::Path;
use std::time::Instant;

const RATE: u32 = 48_000;
const BLOCK: usize = 128;

/// A ramp's value at frame `k`: exact in a float WAV and in f32 (k < 2^24).
fn ramp(k: u64) -> f32 {
    k as f32 / (1 << 20) as f32
}

/// A mono or stereo float WAV of `ch` at `rate`.
fn wav(path: &Path, rate: u32, ch: &[Vec<f32>]) {
    let mut w = WavWriter::create(path, Pcm::F32, ch.len() as u16, rate).unwrap();
    w.write_planar(ch).unwrap();
    w.sync().unwrap();
}

/// Track folder `name` under `root`: its stems (file, role, samples) and `track.json`'s
/// other keys.
fn track(root: &Path, name: &str, stems: &[(&str, &str, Vec<f32>)], more: Value) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut list = Vec::new();
    for (file, role, samples) in stems {
        wav(&dir.join(file), RATE, std::slice::from_ref(samples));
        list.push(json!({"file": file, "role": role}));
    }
    let mut j = more;
    j["stems"] = json!(list);
    std::fs::write(dir.join(track::TRACK_FILE), j.to_string()).unwrap();
}

/// The player for `tracks` under `root`, its events kept.
fn open(root: &Path, tracks: &[&str]) -> (Player, Arc<Mutex<Vec<PlayerEvent>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let p = Player::open(
        PlayerConfig {
            root: root.to_owned(),
            tracks: tracks.iter().map(|t| (*t).to_owned()).collect(),
            rate: RATE,
            block: BLOCK,
            cache: track::Cache {
                dir: root.join(".cache"),
                max: u64::MAX,
            },
        },
        Box::new(move |e| s2.lock_ok().push(e)),
    )
    .unwrap();
    (p, seen)
}

/// `frames` frames of every lane, pulled block by block as the clock does (a block not
/// rendered in time is waited for, not taken as silence); fewer once the player stops.
fn pull(p: &Player, frames: usize) -> Vec<Vec<f32>> {
    let mut out: Vec<Vec<f32>> = vec![Vec::new(); p.roles().lanes()];
    let end = Instant::now() + Duration::from_secs(20);
    let mut idle = 0;
    while out[0].len() < frames && Instant::now() < end {
        let got = p.tick(|_, lanes| {
            lanes.map(|l| {
                for (o, x) in out.iter_mut().zip(l) {
                    o.extend_from_slice(x);
                }
            })
        });
        if got.is_none() {
            idle += 1;
            // Stopped for good (not just waiting for a block).
            if idle > 200 && !p.inner.live.lock_ok().playing {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        } else {
            idle = 0;
        }
    }
    out
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(f(), "{what}");
}

/// A section looped: its turns sample-exact at its bounds (but for the few-ms crossfade
/// after each), until released; then it plays on from the section's end.
#[test]
fn a_loop_turns_sample_exactly() {
    let root = TempDir::new("player-loop");
    let n = 4 * RATE as u64;
    track(
        root.path(),
        "Vamp",
        &[("keys.wav", "keys", (0..n).map(ramp).collect())],
        json!({"sections": [
            {"name": "A", "at": 0.0}, {"name": "B", "at": 0.5}, {"name": "C", "at": 1.0},
        ]}),
    );
    let (p, _) = open(root.path(), &["Vamp"]);
    let (a, b) = (24_000u64, 48_000u64);
    let period = (b - a) as usize;
    let x = (XFADE_SECS * f64::from(RATE)) as usize;
    p.play(None, Some("B")).unwrap();
    // On at once: what was rendered past B's end is cut at its end and turns there.
    p.set_loop(None, true).unwrap();
    assert_eq!(p.position()["looping"]["section"]["name"], "B");
    let out = pull(&p, period * 5 / 2);
    for (k, &v) in out[0].iter().enumerate() {
        let (m, r) = (k / period, k % period);
        if m > 0 && r < x {
            continue;
        }
        assert_eq!(v, ramp(a + r as u64), "frame {k}");
    }
    // Released: played on from B's end at its next turn, with no crossfade.
    p.set_loop(None, false).unwrap();
    let more = pull(&p, period * 2);
    let all: Vec<f32> = out[0].iter().chain(&more[0]).copied().collect();
    let on = all
        .iter()
        .position(|&v| v == ramp(b))
        .expect("on past the section's end");
    assert_eq!(on % period, 0, "at a turn");
    for (j, &v) in all[on..].iter().enumerate().take(period) {
        assert_eq!(v, ramp(b + j as u64), "frame {}", on + j);
    }
    for (k, &v) in all[..on].iter().enumerate() {
        let (m, r) = (k / period, k % period);
        if m > 0 && r < x {
            continue;
        }
        assert_eq!(v, ramp(a + r as u64), "looped until then: frame {k}");
    }
}

/// A jump waits for the end of the bar (by the tempo and time signature), then goes to
/// the section's start; `now` goes at once.
#[test]
fn a_jump_waits_for_the_bar_line() {
    let root = TempDir::new("player-jump");
    let n = 6 * RATE as u64;
    track(
        root.path(),
        "Song",
        &[("keys.wav", "keys", (0..n).map(ramp).collect())],
        json!({"tempo_bpm": 120.0, "time_signature": [4, 4],
               "sections": [{"name": "Verse", "at": 0.0}, {"name": "Chorus", "at": 4.0}]}),
    );
    let (p, seen) = open(root.path(), &["Song"]);
    let bar = 96_000usize;
    let chorus = 192_000u64;
    let x = (XFADE_SECS * f64::from(RATE)) as usize;
    p.play(None, None).unwrap();
    let mut out = pull(&p, 10_000).remove(0);
    p.jump("Chorus", false).unwrap();
    assert_eq!(p.position()["queued"]["name"], "Chorus");
    out.extend(pull(&p, 150_000 - out.len()).remove(0));
    for (k, &v) in out.iter().enumerate() {
        if k < bar {
            assert_eq!(v, ramp(k as u64), "frame {k}: before the bar line");
        } else if k >= bar + x {
            assert_eq!(v, ramp(chorus + (k - bar) as u64), "frame {k}: the chorus");
        }
    }
    wait("the chorus told", || {
        seen.lock_ok()
            .iter()
            .any(|e| e.name == "player_section" && e.fields["section"]["name"] == "Chorus")
    });
    wait("the jump done", || p.position()["queued"].is_null());
    // At once: within a few blocks, back at the verse (the ramp falls there).
    p.jump("Verse", true).unwrap();
    let now = pull(&p, 4_000).remove(0);
    let back = now.windows(2).position(|w| w[1] < w[0]).unwrap() + 1;
    assert!(back <= 480 + 2 * BLOCK, "at once: {back}");
    assert_eq!(now[back + x + 10], ramp((x + 10) as u64));
    // No tempo: a jump at the bar's end is refused.
    track(
        root.path(),
        "Free",
        &[("keys.wav", "keys", vec![0.1; RATE as usize])],
        json!({"sections": [{"name": "End", "at": 0.5}]}),
    );
    let (q, _) = open(root.path(), &["Free"]);
    q.play(None, None).unwrap();
    pull(&q, 1_000);
    let e = q.jump("End", false).unwrap_err();
    assert!(e.contains("no tempo"), "{e}");
    q.jump("End", true).unwrap();
}

/// The next track is in memory before it is asked for: it starts at once, crossfaded,
/// with no silence between; each track told as it starts, and the end of the last.
#[test]
fn next_starts_with_no_gap() {
    let root = TempDir::new("player-next");
    let two = 2 * RATE as usize;
    track(
        root.path(),
        "One",
        &[("pad.wav", "pad", vec![0.5; two])],
        json!({}),
    );
    track(
        root.path(),
        "Two",
        &[("pad.wav", "pad", vec![0.25; two])],
        json!({}),
    );
    let (p, seen) = open(root.path(), &["One", "Two"]);
    wait("the next track ready", || p.status()["next_ready"] == true);
    p.play(None, None).unwrap();
    let mut out = pull(&p, 15_000).remove(0);
    p.next().unwrap();
    out.extend(pull(&p, 30_000).remove(0));
    assert!(out.iter().all(|&v| v > 0.2), "no gap between the tracks");
    assert_eq!(*out.last().unwrap(), 0.25);
    wait("on the second track", || p.position()["current"] == 1);
    // Played to its end: told, and the player stops there.
    let rest = pull(&p, 2 * two).remove(0);
    assert!(rest.len() < 2 * two, "stopped at the end");
    wait("the end told", || {
        seen.lock_ok().iter().any(|e| e.name == "player_ended")
    });
    let names: Vec<String> = seen
        .lock_ok()
        .iter()
        .filter(|e| e.name == "player_track")
        .map(|e| e.fields["track"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(names, ["One", "Two"]);
    assert!(p.next().unwrap_err().contains("last track"));
}

/// The desk's count-in: a click on each beat at the track's tempo (the bar's first
/// louder) on the click role's lane, then the track from its first frame on the beat.
/// Refused for a track with its own count-in, or with no click channel patched.
#[test]
fn count_in_clicks_on_the_beat() {
    let root = TempDir::new("player-count");
    let n = 3 * RATE as usize;
    track(
        root.path(),
        "Song",
        &[("keys.wav", "keys", vec![0.3; n])],
        json!({"tempo_bpm": 120.0, "time_signature": [4, 4], "count_in": "desk"}),
    );
    track(
        root.path(),
        "Own",
        &[("guide.wav", "guide", vec![0.3; n])],
        json!({"tempo_bpm": 90.0, "count_in": "own"}),
    );
    let (p, _) = open(root.path(), &["Song", "Own"]);
    let e = p.count_in(1).unwrap_err();
    assert!(e.contains("click"), "nothing patched: {e}");
    let patch = std::collections::BTreeMap::from([("click".to_owned(), 2)]);
    p.set_routes(p.routes_for(&patch));
    p.count_in(1).unwrap();
    assert!(p.count_in(1).is_err(), "already playing");
    let out = pull(&p, 120_000);
    let (click, _) = p.roles().lanes_of("click").unwrap();
    let (keys, _) = p.roles().lanes_of("keys").unwrap();
    // Each click's first sound after a quiet stretch.
    let mut onsets = Vec::new();
    let mut quiet = usize::MAX;
    for (k, &v) in out[click].iter().enumerate() {
        if v != 0.0 {
            if quiet > 2_000 {
                onsets.push(k);
            }
            quiet = 0;
        } else {
            quiet = quiet.saturating_add(1);
        }
    }
    assert_eq!(onsets.len(), 4, "{onsets:?}");
    for (i, &o) in onsets.iter().enumerate() {
        assert!(o.abs_diff(i * 24_000) <= BLOCK, "beat {i} at {o}");
    }
    let peak = |from: usize| {
        out[click][from..from + 1_000]
            .iter()
            .fold(0f32, |m, v| m.max(v.abs()))
    };
    assert!(peak(0) > peak(24_000) * 1.2, "the bar's first beat louder");
    // The track on the beat after the bar.
    let start = out[keys].iter().position(|&v| v != 0.0).unwrap();
    assert_eq!(start, 96_000);
    // Its own count-in: refused.
    p.stop(Some(0.0)).unwrap();
    p.next().unwrap();
    let e = p.count_in(1).unwrap_err();
    assert!(e.contains("own"), "{e}");
}

/// A track at another rate than the desk's is converted once, when made ready, with the
/// desk's resampler: its length and pitch kept at the desk's rate; kept for next time.
#[test]
fn another_rate_is_converted() {
    let root = TempDir::new("player-rate");
    let dir = root.join("Slow");
    std::fs::create_dir_all(&dir).unwrap();
    let sine: Vec<f32> = (0..44_100)
        .map(|k| 0.5 * (2.0 * std::f32::consts::PI * 441.0 * k as f32 / 44_100.0).sin())
        .collect();
    wav(&dir.join("pad.wav"), 44_100, &[sine]);
    let (p, _) = open(root.path(), &["Slow"]);
    assert_eq!(p.tracks()[0].frames, 48_000);
    assert_eq!(p.status()["tracks"][0]["converted"], true);
    wait("made ready", || p.status()["tracks"][0]["ready"] == true);
    assert!(
        root.join(".cache")
            .join("Slow")
            .join("48000")
            .join("01.wav")
            .exists()
    );
    p.play(None, None).unwrap();
    let out = pull(&p, 40_000).remove(0);
    let part = &out[4_000..28_000];
    let crossings = part
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count();
    // 441 Hz over 0.5 s: 220.5 cycles, 441 crossings.
    assert!(crossings.abs_diff(441) <= 2, "{crossings}");
    let peak = part.iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!((peak - 0.5).abs() < 0.02, "{peak}");
}

/// A conversion that doesn't come to its end leaves nothing in the cache.
#[test]
fn a_conversion_cut_short_leaves_nothing() {
    let root = TempDir::new("player-cut");
    let dir = root.join("Slow");
    std::fs::create_dir_all(&dir).unwrap();
    wav(&dir.join("pad.wav"), 44_100, &[vec![0.5; 44_100]]);
    let info = Arc::new(TrackInfo::open(root.path(), "Slow", RATE).unwrap());
    let cache = track::Cache {
        dir: root.join(".cache"),
        max: u64::MAX,
    };
    let roles = Roles::of(std::slice::from_ref(&info));
    let stop = AtomicBool::new(true);
    assert!(track::prepare(info, &roles, &cache, &stop).is_err());
    assert!(!cache.dir.join("Slow").join(RATE.to_string()).exists());
}

/// The converted tracks kept are held to their limit: a conversion cut short goes first,
/// then those not loaded for longest; those loaded stay, and what isn't the cache's.
#[test]
fn converted_tracks_are_held_to_a_limit() {
    let root = TempDir::new("player-cache");
    let dir = root.join("Loaded");
    std::fs::create_dir_all(&dir).unwrap();
    wav(&dir.join("pad.wav"), 44_100, &[vec![0.5; 441]]);
    let loaded = Arc::new(TrackInfo::open(root.path(), "Loaded", RATE).unwrap());
    let at = root.join(".cache");
    let made = |name: &str, age: Option<u64>| {
        let d = at.join(name).join(RATE.to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("01.wav"), vec![0; 1000]).unwrap();
        if let Some(s) = age {
            let f = std::fs::File::create(d.join("source.txt")).unwrap();
            f.set_modified(std::time::SystemTime::now() - Duration::from_secs(s))
                .unwrap();
        }
    };
    made("Loaded", Some(9_000));
    made("Old", Some(500));
    made("New", Some(5));
    made("Cut", None);
    std::fs::create_dir_all(at.join("notes").join("mine")).unwrap();
    let left = |max: u64| {
        let dir = at.clone();
        track::Cache { dir, max }.trim(std::slice::from_ref(&loaded));
        ["Loaded", "Old", "New", "Cut"].map(|n| at.join(n).exists())
    };
    assert_eq!(left(4_000), [true; 4], "within it");
    assert_eq!(left(3_000), [true, true, true, false]);
    assert_eq!(left(2_999), [true, false, true, false]);
    assert_eq!(left(0), [true, false, false, false], "those loaded stay");
    assert!(at.join("notes").join("mine").is_dir());
}

/// A pause holds the place, a play goes on from it; a stop fades and goes back to the
/// track's start.
#[test]
fn pause_and_stop() {
    let root = TempDir::new("player-stop");
    let n = 2 * RATE as u64;
    track(
        root.path(),
        "Song",
        &[("keys.wav", "keys", (0..n).map(ramp).collect())],
        json!({}),
    );
    let (p, _) = open(root.path(), &["Song"]);
    p.play(None, None).unwrap();
    let a = pull(&p, 10_000).remove(0);
    p.pause().unwrap();
    pull(&p, 100_000);
    let at = p.position()["position_samples"].as_u64().unwrap();
    assert!(at >= a.len() as u64, "{at}");
    p.play(None, None).unwrap();
    let b = pull(&p, 2_000).remove(0);
    // Faded in, then on from where it was.
    let last = *b.last().unwrap();
    assert!(last > ramp(at) && last < ramp(at + 4_000), "{last}");
    p.stop(None).unwrap();
    pull(&p, 100_000);
    assert_eq!(p.position()["playing"], false);
    assert_eq!(p.position()["position_samples"], 0);
}

/// A track started while a stop fades comes up from the level the fade had reached: at once
/// back to full, what was fading out jumped. And a play just as a stop has ended plays.
#[test]
fn a_play_during_a_fade_does_not_jump() {
    let root = TempDir::new("player-fade-play");
    let song = vec![1.0f32; 4 * RATE as usize];
    track(
        root.path(),
        "Song",
        &[("keys.wav", "keys", song)],
        json!({}),
    );
    let (p, _) = open(root.path(), &["Song"]);
    p.play(None, None).unwrap();
    pull(&p, 4_800);
    p.stop(Some(1.0)).unwrap();
    let mut heard = pull(&p, RATE as usize / 2).remove(0);
    assert!(*heard.last().unwrap() < 0.7, "fading");
    p.play(Some("Song"), None).unwrap();
    heard.extend(pull(&p, 4_800).remove(0));
    let step = heard.windows(2).map(|w| (w[1] - w[0]).abs());
    let most = step.fold(0.0f32, f32::max);
    assert!(most < 0.05, "a jump of {most}");
    assert!(*heard.last().unwrap() > 0.99);
    p.stop(Some(0.0)).unwrap();
    p.play(Some("Song"), None).unwrap();
    assert!(pull(&p, 4_800)[0].len() >= 4_800, "it plays");
}

/// A folder without `track.json`: its WAVs as stems by name (roles lower case); one
/// multichannel WAV: a stem a channel, named 1 to N. Checked when loaded.
#[test]
fn tracks_without_a_description() {
    let root = TempDir::new("player-plain");
    let dir = root.join("Plain");
    std::fs::create_dir_all(&dir).unwrap();
    wav(&dir.join("Click.wav"), RATE, &[vec![0.1; 1000]]);
    wav(
        &dir.join("Keys.wav"),
        RATE,
        &[vec![0.1; 1000], vec![0.2; 1000]],
    );
    let multi = root.join("Multi");
    std::fs::create_dir_all(&multi).unwrap();
    wav(&multi.join("all.wav"), RATE, &vec![vec![0.1; 1000]; 4]);
    let t = TrackInfo::open(root.path(), "Plain", RATE).unwrap();
    assert_eq!(t.roles(), ["click", "keys"]);
    assert_eq!(t.stems[1].channels, [0, 1]);
    assert!(t.tempo_bpm.is_none() && t.sections.is_empty());
    // Each stem names its file in the folder.
    let stems = &t.listing()["stems"];
    assert_eq!(stems[0]["file"], "Click.wav", "{stems}");
    assert_eq!(stems[1]["file"], "Keys.wav", "{stems}");
    let m = TrackInfo::open(root.path(), "Multi", RATE).unwrap();
    assert_eq!(m.roles(), ["1", "2", "3", "4"]);
    let stems = &m.listing()["stems"];
    assert_eq!(stems[3]["file"], "all.wav", "{stems}");
    let roles = Roles::of(&[Arc::new(t), Arc::new(m)]);
    assert_eq!(roles.lanes_of("keys"), Some((1, 2)), "stereo: two lanes");
    assert_eq!(roles.lanes(), 7);
    assert!(TrackInfo::open(root.path(), "../etc", RATE).is_err());
    assert!(TrackInfo::open(root.path(), "Missing", RATE).is_err());
    let listed = tracks(root.path(), RATE);
    assert_eq!(listed.len(), 2);
    // A desk count-in without a tempo: refused when loaded.
    std::fs::write(dir.join(track::TRACK_FILE), r#"{"count_in": "desk"}"#).unwrap();
    let e = TrackInfo::open(root.path(), "Plain", RATE).unwrap_err();
    assert!(e.contains("tempo_bpm"), "{e}");
}

/// A player whose reader, commands or state hold its lock as the desk's clock comes plays
/// on, no sample missing and none twice, a fade as it would be; held twice in a row the
/// second block is silence, counted as an underrun, and it goes on where it was.
#[test]
fn a_player_held_by_another_plays_on() {
    let root = TempDir::new("player-held");
    let keys = (0..u64::from(RATE)).map(ramp).collect();
    track(
        root.path(),
        "Held",
        &[("keys.wav", "keys", keys)],
        json!({}),
    );
    let (mut p, _) = open(root.path(), &["Held"]);
    p.play(None, None).unwrap();
    wait("rendered ahead", || {
        p.inner.live.lock_ok().queue.len() >= 20
    });
    // (Its reader ended: nobody but this test holds the lock from here on.)
    p.inner.live.lock_ok().stop = true;
    p.inner.cv.notify_all();
    p.reader.take().unwrap().join().unwrap();
    let mut feed = p.feed();
    let mut played = Vec::new();
    let mut tick = |held: bool| {
        let _held = held.then(|| p.inner.live.lock_ok());
        feed.tick(|_, lanes| {
            if let Some(l) = lanes {
                played.extend_from_slice(&l[0]);
            }
            lanes.is_some()
        })
    };
    for held in [false, false, true, false, false, true] {
        assert!(tick(held));
    }
    assert!(!tick(true), "held twice in a row");
    assert!(tick(false));
    // A pause asked for, its fade over a little more than two blocks: the block after is
    // the copy made before it, the fade begins with the next, its second block a copy.
    let step = -1.0 / 300.0f32;
    {
        let mut g = p.inner.live.lock_ok();
        (g.step, g.then) = (step, Some(After::Pause));
    }
    for held in [true, false, true, false] {
        assert!(tick(held));
    }
    assert!(!tick(false), "paused");
    let g = p.inner.live.lock_ok();
    assert_eq!(
        (g.playing, g.after, g.underruns),
        (false, Some(After::Pause), 1)
    );
    drop(g);
    let mut gain = 1.0f32;
    assert_eq!(played.len(), 11 * BLOCK);
    for (k, &v) in played.iter().enumerate() {
        if k >= 8 * BLOCK && gain > 0.0 {
            gain = (gain + step).clamp(0.0, 1.0);
        }
        assert_eq!(v, ramp(k as u64) * gain, "frame {k}");
    }
}
