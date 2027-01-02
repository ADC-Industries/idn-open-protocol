//! Files as sources (R.12) on this machine's GPU (skipped without one): an H.264 file
//! recorded by the gateway plays with pass-through to an IDN input that takes H.264 and
//! as SpeedHQ to the others; an MPEG-2 file is decoded; pause, seek and loop.

use crate::common;
use common::free_port;

use idn_common::testing::TempDir;
use idn_ffmpeg::Ffmpeg;
use idn_ffmpeg::gateway::{Container, Destination, Gateway, State};
use idn_ffmpeg::player::{FilePlayer, PlayerConfig, PlayerState};
use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, Publisher, PublisherConfig, VideoFrame,
};
use idn_open_protocol::codec::{Codec, CodecInput, CodecUse, DecoderFactory, EncoderFactory};
use idn_open_protocol::color::AlphaMode;
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_open_protocol::link::LinkConfig;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn publisher() -> Publisher {
    Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap()
}

/// How many pictures a file holds (ffprobe counts its video packets).
fn pictures(path: &Path) -> usize {
    let o = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-count_packets"])
        .args(["-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout)
        .trim()
        .trim_end_matches(',')
        .parse()
        .unwrap_or(0)
}

/// A 4 s 1280×720 H.264/AAC MP4 made with this machine's GPU through the gateway.
fn record_h264(ff: &Arc<Ffmpeg>, path: &Path) {
    let p = publisher();
    let out = Output::new(
        &p,
        OutputConfig {
            port: free_port(),
            frame_rate: (30, 1),
            ..OutputConfig::new("Fixture")
        },
    )
    .unwrap();
    let gw = Arc::new(Gateway::new(ff.clone()));
    let id = gw
        .add(Destination::File(path.to_owned(), Container::Mp4))
        .unwrap();
    let _tap = gw.attach(&out);
    let start = Instant::now();
    let mut n = 0u32;
    while start.elapsed() < Duration::from_millis(4300) {
        let (w, h) = (1280usize, 720usize);
        let mut px = vec![0u8; w * h * 4];
        let bar = (n as usize * 10) % w;
        for (i, q) in px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = i % w;
            let v = if (bar..bar + 40).contains(&x) {
                230
            } else {
                (40 + x * 150 / w) as u8
            };
            *q = [v, 100, 255 - v, 255];
        }
        let mut f = VideoFrame::rgba(w, h, px.into(), AlphaMode::Opaque);
        f.audio = Some(AudioBlock::new(
            48_000,
            vec![vec![0.1; 1600], vec![0.1; 1600]],
        ));
        let _ = out.send(f);
        n += 1;
        std::thread::sleep(
            (start + Duration::from_secs_f64(n as f64 / 30.0))
                .saturating_duration_since(Instant::now()),
        );
    }
    // Live, else the test fails (a recording failed for good, or ended,
    // kept this waiting for ever).
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        match &gw.status()[0].state {
            State::Live => break,
            State::Failed(e) => panic!("the fixture's recording failed: {e}"),
            State::Done => panic!("the fixture's recording ended before it was live"),
            State::Connecting | State::Retrying(_) => {}
        }
        assert!(
            Instant::now() < end,
            "the fixture's recording never went live"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    gw.remove(id);
    std::thread::sleep(Duration::from_millis(500));
}

/// A test's own folder (tests run at once), removed when dropped.
fn dir(test: &str) -> TempDir {
    TempDir::new(&format!("player-{test}"))
}

fn input(port: u16, codec: Option<Arc<Ffmpeg>>) -> Arc<Input> {
    Arc::new(
        Input::open(InputConfig {
            // Pass-through and decoding are what is tested: over the connection (§E.26's
            // ring otherwise).
            machine: false,
            link: Some(LinkConfig::ephemeral()),
            codec: codec.map(|ff| CodecInput::new(ff, CodecUse::Prefer)),
            ..InputConfig::new(&format!("127.0.0.1:{port}"))
        })
        .unwrap(),
    )
}

/// Waits until every input shows a picture (connecting takes longer on a busy machine,
/// and the counts below start after it).
fn wait_for_pictures(inputs: &[Arc<Input>]) {
    for i in inputs {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Some(InputEvent::Video(_)) = i.recv(Duration::from_millis(50)) {
                break;
            }
        }
    }
}

/// Pictures by FourCC over `secs`, with each input's video bit rate.
fn watch(inputs: &[Arc<Input>], secs: f64) -> Vec<(BTreeMap<String, usize>, f64)> {
    let stop = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = inputs
        .iter()
        .map(|i| {
            let (i, stop) = (i.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut by = BTreeMap::new();
                let b0 = i.stats().video_bytes;
                let t0 = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    if let Some(InputEvent::Video(v)) = i.recv(Duration::from_millis(20)) {
                        *by.entry(String::from_utf8_lossy(&v.header.fourcc).into_owned())
                            .or_insert(0) += 1;
                    }
                }
                let mbps =
                    (i.stats().video_bytes - b0) as f64 * 8.0 / t0.elapsed().as_secs_f64() / 1e6;
                (by, mbps)
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Ordering::Relaxed);
    threads.into_iter().map(|t| t.join().unwrap()).collect()
}

#[test]
fn an_h264_file_passes_through_and_mpeg2_is_decoded() {
    let ff = Arc::new(Ffmpeg::probe());
    if EncoderFactory::codecs(&*ff).is_empty() {
        idn_common::testing::skip("gpu-encoder", "no hardware encoder here");
        return;
    }
    let d = dir("an_h264_file_passes_thro");
    let h264 = d.join("welcome.mp4");
    let p = publisher();
    // The fixture is recorded as it is played, by the clock: on a machine busy with other
    // work its keyframes come further apart than pass-through takes. Recorded again then,
    // a few times; a machine that busy can't run this test.
    let mut tries = 0;
    let player = loop {
        record_h264(&ff, &h264);
        let player = FilePlayer::open(
            &p,
            OutputConfig {
                port: free_port(),
                ..OutputConfig::new("Welcome video")
            },
            &h264,
            ff.clone(),
            PlayerConfig {
                looped: true,
                ..Default::default()
            },
        )
        .unwrap();
        tries += 1;
        match &player.status().pass_through {
            Err(e) if e.contains("keyframes") && tries < 3 => println!("recorded again: {e}"),
            Err(e) if e.contains("keyframes") => {
                idn_common::testing::skip(
                    "host",
                    "the machine is busy: the fixture's keyframes came late",
                );
                return;
            }
            _ => break player,
        }
    };
    let st = player.status();
    println!("{st:?}");
    assert_eq!(st.pass_through, Ok(Codec::H264));
    assert_eq!(st.video.as_deref(), Some("h264 1280x720"));
    let port = player.output().port();
    let inputs = [input(port, Some(ff.clone())), input(port, None)];
    wait_for_pictures(&inputs);
    // 6 s of a 4 s file: it loops.
    let got = watch(&inputs, 6.0);
    println!("{got:?}");
    let (h, s) = (&got[0], &got[1]);
    // (A fixture recorded beside other work holds fewer pictures than 30 a second: two
    // thirds of what it holds for 6 s then, 120 at most.)
    let held = pictures(&h264);
    let need = 120.min(held * 6 * 2 / (4 * 3));
    println!("the file holds {held} pictures: {need} needed");
    assert!(need >= 40, "the fixture holds {held} pictures");
    assert!(h.0.get("H264").copied().unwrap_or(0) > need, "{h:?}");
    assert!(s.0.get("SHQ2").copied().unwrap_or(0) > need, "{s:?}");
    // The file's AAC went as it is to the input taking compressed video (decoded back
    // to sound there), float audio to the other (§E.19.2): a fraction of the bytes.
    let (ha, sa) = (inputs[0].stats(), inputs[1].stats());
    println!(
        "audio: AAC input {} blocks {} bytes, float input {} blocks {} bytes",
        ha.audio, ha.audio_bytes, sa.audio, sa.audio_bytes
    );
    assert!(ha.audio > 100 && ha.audio_errors == 0, "{ha:?}");
    assert!(
        ha.audio_bytes * 5 < sa.audio_bytes,
        "{} vs {}",
        ha.audio_bytes,
        sa.audio_bytes
    );
    // The file's own pictures; encodes only until the file's next keyframe after the
    // input joined (keyframes 2 s apart: at most about 60 pictures).
    let os = player.output().stats();
    println!("passed {}, encoded {}", os.codec_passed, os.codec_encoded);
    // (Counted over the time watched: fewer passed on a busy machine, and there the join
    // may land after the first keyframe, so the encodes may run to the one after it.)
    assert!(os.codec_passed > 30 && os.codec_encoded <= 126, "{os:?}");
    assert_eq!(inputs[0].stats().video_errors, 0);
    // Pause, seek, resume.
    player.pause();
    // (What was on its way when it paused has arrived: longer on a busy machine.)
    std::thread::sleep(Duration::from_millis(1000));
    // (Still at most a picture or three in a second: looked at for up to 5 s, since what
    // was sent before the pause arrives late beside other tests.)
    let mut paused = watch(&inputs[1..], 1.0);
    for _ in 0..4 {
        if paused[0].0.values().sum::<usize>() <= 3 {
            break;
        }
        paused = watch(&inputs[1..], 1.0);
    }
    assert!(paused[0].0.values().sum::<usize>() <= 3, "{paused:?}");
    assert_eq!(player.status().state, PlayerState::Paused);
    player.seek(Duration::from_secs(2));
    player.resume();
    std::thread::sleep(Duration::from_millis(400));
    let pos = player.status().position;
    assert!(
        pos >= Duration::from_secs(2) && pos < Duration::from_millis(3200),
        "{pos:?}"
    );
    drop(inputs);
    drop(player);

    // MPEG-2 (FFmpeg's own encoder): decoded; SpeedHQ, and from the GPU the best codec that
    // both ends can do.
    let mpeg2 = d.join("old.mkv");
    let ok = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25",
            "-t",
            "3",
            "-c:v",
            "mpeg2video",
            "-q:v",
            "4",
        ])
        .arg(&mpeg2)
        .status()
        .unwrap();
    assert!(ok.success());
    let player = FilePlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Old video")
        },
        &mpeg2,
        ff.clone(),
        PlayerConfig::default(),
    )
    .unwrap();
    let st = player.status();
    println!("{st:?}");
    assert!(st.pass_through.is_err());
    let port = player.output().port();
    let inputs = [input(port, Some(ff.clone())), input(port, None)];
    let got = watch(&inputs, 2.5);
    println!("{got:?}");
    let encodes = EncoderFactory::codecs(&*ff);
    let best = DecoderFactory::codecs(&*ff)
        .into_iter()
        .find(|c| encodes.contains(c))
        .expect("a codec both ends can do");
    let name = String::from_utf8_lossy(&best.fourcc()).into_owned();
    assert!(
        got[0].0.get(&name).copied().unwrap_or(0) > 40,
        "{name}: {got:?}"
    );
    let os = player.output().stats();
    assert!(os.codec_passed == 0 && os.codec_encoded > 40, "{os:?}");
    assert!(got[1].0.get("SHQ2").copied().unwrap_or(0) > 45, "{got:?}");
    idn_common::testing::wait_for("the file's end", Duration::from_secs(10), || {
        player.status().state == PlayerState::Ended
    });
}

/// A 64×36 BMP of one colour (any picture format takes the same one-picture path).
fn write_bmp(path: &Path, rgb: [u8; 3]) {
    let (w, h) = (64u32, 36u32);
    let row = (w * 3).div_ceil(4) * 4;
    let size = 54 + row * h;
    let mut b = Vec::with_capacity(size as usize);
    b.extend_from_slice(b"BM");
    for v in [size, 0, 54, 40] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&w.to_le_bytes());
    b.extend_from_slice(&h.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    for v in [0u32, row * h, 2835, 2835, 0, 0] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for _ in 0..h {
        for _ in 0..w {
            b.extend_from_slice(&[rgb[2], rgb[1], rgb[0]]);
        }
        b.resize(b.len() + (row - w * 3) as usize, 0);
    }
    std::fs::write(path, b).unwrap();
}

/// A still played looped keeps sending its picture, so an input that connects later
/// gets it too (a one-picture file used to end at once: its picture only comes out of
/// the decoder at the end, and the loop's length was taken before it did).
#[test]
fn a_looped_still_keeps_sending() {
    let ff = Arc::new(Ffmpeg::probe());
    let path_dir = dir("a_looped_still_keeps_sen");
    let path = path_dir.join("still.bmp");
    write_bmp(&path, [200, 30, 30]);
    let p = publisher();
    let player = FilePlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Still")
        },
        &path,
        ff,
        PlayerConfig {
            looped: true,
            ..Default::default()
        },
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let late = input(player.output().port(), None);
    wait_for_pictures(std::slice::from_ref(&late));
    let seen = watch(&[late], 1.0);
    let n: usize = seen[0].0.values().sum();
    assert!(n >= 10, "{n} pictures in 1 s");
    assert_eq!(player.status().state, PlayerState::Playing);
}

/// A looped AAC file keeps its sound with its pictures across the seam: a flash and a
/// beep at every whole second (one at the start), measured by timestamps over two
/// seams. (A seek to the start skipped the AAC priming packet: the decoder started cold
/// and the sound after each seam was 10 ms late, the last frame 10 ms too long.)
#[test]
fn a_looped_file_keeps_sound_with_pictures_across_the_seam() {
    let path_dir = dir("a_looped_file_keeps_soun");
    let path = path_dir.join("flashbeep.mp4");
    let ok = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("color=black:s=320x180:r=30:d=3,drawbox=c=white:t=fill:enable='lt(mod(t,1),0.03)'")
        .args(["-f", "lavfi", "-i"])
        .arg("aevalsrc='if(lt(mod(t,1),0.1),0.5*sin(2*PI*1000*t),0)':s=48000:d=3")
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        idn_common::testing::skip("ffmpeg", "no ffmpeg with libx264 here");
        return;
    }
    let p = publisher();
    let player = FilePlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Flashbeep")
        },
        &path,
        Arc::new(Ffmpeg::probe()),
        PlayerConfig {
            looped: true,
            ..Default::default()
        },
    )
    .unwrap();
    let rx = input(player.output().port(), None);
    let (mut flashes, mut beeps, mut bright, mut quiet) = (Vec::new(), Vec::new(), true, 0usize);
    // (By timecode too: the file's own time, exact; the timestamps are when each was due.)
    let (mut flashes_tc, mut beeps_tc) = (Vec::new(), Vec::new());
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        match rx.recv(Duration::from_millis(100)) {
            Some(InputEvent::Video(v)) => {
                let y = &v.picture.planes[0].data;
                let lit = y.iter().map(|&b| b as u64).sum::<u64>() / y.len().max(1) as u64 > 128;
                if lit && !bright {
                    flashes.push(v.header.timestamp);
                    flashes_tc.push(v.header.timecode);
                }
                bright = lit;
            }
            Some(InputEvent::Audio(a)) => {
                for (i, &x) in a.channels[0].iter().enumerate() {
                    if x.abs() > 0.1 {
                        if quiet > 4800 {
                            beeps.push(a.header.timestamp + i as i64 * 10_000_000 / 48_000);
                            beeps_tc.push(a.header.timecode + i as i64 * 10_000_000 / 48_000);
                        }
                        quiet = 0;
                    } else {
                        quiet += 1;
                    }
                }
            }
            _ => {}
        }
    }
    let gaps = |beeps: &[i64], flashes: &[i64]| -> Vec<f64> {
        beeps
            .iter()
            .filter_map(|&b| {
                flashes
                    .iter()
                    .map(|&f| b - f)
                    .min_by_key(|x| x.abs())
                    .filter(|x| x.abs() < 3_000_000)
            })
            .map(|x| x as f64 / 10_000.0)
            .collect()
    };
    let d = gaps(&beeps, &flashes);
    let dt = gaps(&beeps_tc, &flashes_tc);
    println!("beep - flash (ms): by timestamp {d:.2?}, by timecode {dt:.2?}");
    assert!(d.len() >= 6, "{d:?}");
    // The media's own time: exact (the seam's AAC priming slip this guards is 10 ms).
    assert!(dt.len() >= 6 && dt.iter().all(|x| x.abs() < 1.0), "{dt:?}");
    // By their stamps within 1 ms: typically, and each of the file's three beeps (one of them
    // right after the seam) in one pass at least. A stamp is the moment its picture or sound was
    // due, however late the player's thread woke for it. (One alone can be off where the thread
    // was held between its two looks at the clock, or the clock was pushed back between a
    // picture and its sound.)
    let mut sorted = d.iter().map(|x| x.abs()).collect::<Vec<_>>();
    sorted.sort_by(f64::total_cmp);
    assert!(sorted[sorted.len() / 2] < 1.0, "{d:?}");
    for beep in 0..3 {
        let passes = d.iter().skip(beep).step_by(3).map(|x| x.abs());
        let best = passes.fold(f64::INFINITY, f64::min);
        assert!(best < 1.0, "beep {beep} of the file: {d:?}");
    }
}

/// A seek the file can't do (far past its end, as an operator's slip) doesn't stop the
/// player: it keeps its place or ends the pass, and a seek after it works.
#[test]
fn a_seek_past_the_end_doesnt_stop_the_player() {
    let ff = Arc::new(Ffmpeg::probe());
    let mp4_dir = dir("a_seek_past_the_end_does");
    let mp4 = mp4_dir.join("seek.mp4");
    record_h264(&ff, &mp4);
    // The same as a raw H.264 stream: no index to seek by.
    let raw_dir = dir("a_seek_past_the_end_does");
    let raw = raw_dir.join("seek.h264");
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&mp4)
        .args(["-c:v", "copy", "-an", "-bsf:v", "h264_mp4toannexb"])
        .arg(&raw)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        idn_common::testing::skip("ffmpeg", "no ffmpeg to make the raw stream");
    }
    for path in [Some(mp4), made.then_some(raw)].into_iter().flatten() {
        let p = publisher();
        let player = FilePlayer::open(
            &p,
            OutputConfig {
                port: free_port(),
                ..OutputConfig::new("Seek")
            },
            &path,
            ff.clone(),
            PlayerConfig::default(),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        player.seek(Duration::from_secs(3600));
        std::thread::sleep(Duration::from_millis(500));
        let st = player.status().state;
        assert!(
            !matches!(st, PlayerState::Failed(_)),
            "{path:?}: a seek past the end: {st:?}"
        );
        player.seek(Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(800));
        let st = player.status();
        assert!(
            !matches!(st.state, PlayerState::Failed(_)),
            "{path:?}: then a seek to 1 s: {st:?}"
        );
    }
}

/// A slider dragged sends many seeks: only the last one waiting is done, so the player
/// is where the slider stopped at once, not after working through each.
#[test]
fn many_seeks_at_once_end_where_the_last_one_says() {
    let ff = Arc::new(Ffmpeg::probe());
    let path_dir = dir("many_seeks_at_once_end_w");
    let path = path_dir.join("seeks.mp4");
    record_h264(&ff, &path);
    let p = publisher();
    let player = FilePlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Seeks")
        },
        &path,
        ff,
        PlayerConfig {
            paused: true,
            ..Default::default()
        },
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let start = Instant::now();
    for k in 0..60 {
        player.seek(Duration::from_millis(40 * k));
    }
    player.seek(Duration::from_millis(3000));
    // Where the last one says, soon.
    let mut reached = None;
    while start.elapsed() < Duration::from_secs(10) {
        let st = player.status();
        if st.position >= Duration::from_millis(2900) {
            reached = Some(start.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = reached.expect("the last seek's position");
    println!("61 seeks: at the last one's place after {took:?}");
    assert!(took < Duration::from_millis(1500), "{took:?}");
}

/// A list (vMix-style) plays its items one after another on one output: two videos and a
/// picture, in order, the picture for its seconds, ending on its last; then by hand.
#[test]
fn a_list_plays_its_items_in_turn() {
    use idn_ffmpeg::player::{ListConfig, ListItem, ListPlayer};
    let ff = Arc::new(Ffmpeg::probe());
    let d = dir("a_list_plays_its_items_i");
    let clip = |name: &str, colour: &str| {
        let path = d.join(name);
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("color={colour}:s=320x180:r=25:d=1"))
            .args(["-c:v", "mpeg2video", "-q:v", "2"])
            .arg(&path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "ffmpeg made {name}");
        path.to_string_lossy().into_owned()
    };
    let (red, blue) = (clip("red.mpg", "red"), clip("blue.mpg", "blue"));
    let green = d.join("green.bmp");
    write_bmp(&green, [0, 200, 0]);
    let items = vec![
        ListItem {
            path: red,
            seconds: 5.0,
            id: None,
        },
        ListItem {
            path: blue,
            seconds: 5.0,
            id: None,
        },
        ListItem {
            path: green.to_string_lossy().into_owned(),
            seconds: 0.6,
            id: None,
        },
    ];
    let p = publisher();
    let list = ListPlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("List")
        },
        items,
        ff,
        ListConfig {
            looped: false,
            ..Default::default()
        },
    )
    .unwrap();
    let rx = input(list.output().port(), None);
    // The colours seen, in order (a run of the same counted once), by the middle's luma
    // and Cb: red, blue, green.
    let name = |y: u8, cb: u8| match (y, cb) {
        (40..=95, 80..=115) => "red",
        (20..=45, 230..=245) => "blue",
        (110..=150, 30..=70) => "green",
        _ => "other",
    };
    let mut seen: Vec<&str> = Vec::new();
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end && !list.status().ended {
        if let Some(InputEvent::Video(v)) = rx.recv(Duration::from_millis(20)) {
            let (y, cb) = (&v.picture.planes[0], &v.picture.planes[1]);
            let c = name(
                y.data[y.height / 2 * y.width + y.width / 2],
                cb.data[cb.height / 2 * cb.width + cb.width / 2],
            );
            if seen.last() != Some(&c) && c != "other" {
                seen.push(c);
            }
        }
    }
    assert_eq!(seen, ["red", "blue", "green"], "in turn");
    let s = list.status();
    assert!(s.ended && s.index == 2, "{s:?}");
    // By hand: back to the second.
    list.goto(1);
    let end = Instant::now() + Duration::from_secs(5);
    let mut back = false;
    while Instant::now() < end && !back {
        if let Some(InputEvent::Video(v)) = rx.recv(Duration::from_millis(20)) {
            let (y, cb) = (&v.picture.planes[0], &v.picture.planes[1]);
            back = name(
                y.data[y.height / 2 * y.width + y.width / 2],
                cb.data[cb.height / 2 * cb.width + cb.width / 2],
            ) == "blue";
        }
    }
    assert!(back, "blue again after goto(1)");
    assert_eq!(list.status().index, 1);
}

/// An item that can't be played is still told, with why, once the next one has played.
#[test]
fn a_skipped_item_is_told_after_the_next_one_played() {
    use idn_ffmpeg::player::{ListConfig, ListItem, ListPlayer};
    let d = dir("a_skipped_item_is_told");
    let green = d.join("green.bmp");
    write_bmp(&green, [0, 200, 0]);
    let item = |path: std::path::PathBuf| ListItem {
        path: path.to_string_lossy().into_owned(),
        seconds: 0.3,
        id: None,
    };
    let p = publisher();
    let list = ListPlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Skips one")
        },
        vec![item(d.join("not-there.mp4")), item(green)],
        Arc::new(Ffmpeg::probe()),
        ListConfig {
            looped: false,
            ..Default::default()
        },
    )
    .unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !list.status().ended && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let s = list.status();
    assert!(s.ended && s.index == 1 && s.error.is_none(), "{s:?}");
    let skipped = s.skipped.expect("told");
    assert_eq!(Some(skipped.id), list.items()[0].id);
    assert!(skipped.path.ends_with("not-there.mp4"), "{skipped:?}");
    assert!(!skipped.error.is_empty());
    // Out of the list: no longer told.
    list.set_items(list.items().split_off(1)).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while list.status().skipped.is_some() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(list.status().skipped, None);
}

/// A list that doesn't loop isn't over because its last item can't be played just now: it is
/// tried again, and played once it is there.
#[test]
fn a_list_waits_for_its_last_item() {
    use idn_ffmpeg::player::{ListConfig, ListItem, ListPlayer};
    let d = dir("a_list_waits_for_its_last");
    let late = d.join("late.bmp");
    let p = publisher();
    let list = ListPlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Late")
        },
        vec![ListItem {
            path: late.to_string_lossy().into_owned(),
            seconds: 0.3,
            id: None,
        }],
        Arc::new(Ffmpeg::probe()),
        ListConfig {
            looped: false,
            ..Default::default()
        },
    )
    .unwrap();
    let until = |what: &str, is: &dyn Fn() -> bool| {
        idn_common::testing::wait_for(what, Duration::from_secs(20), is)
    };
    until("it is skipped", &|| list.status().skipped.is_some());
    std::thread::sleep(Duration::from_millis(700));
    assert!(!list.status().ended, "{:?}", list.status());
    write_bmp(&late, [0, 200, 0]);
    until("it is played to its end", &|| {
        let s = list.status();
        s.ended && s.skipped.is_none()
    });
}

/// A file that isn't looped is shown to its last picture: the decoder holds that one (it
/// came with B-frames before it) until it is told that nothing more comes.
#[test]
fn the_last_picture_of_a_file_is_shown() {
    let path_dir = dir("the_last_picture_of_a_fi");
    let path = path_dir.join("ends-white.mkv");
    // Black, its last picture white.
    let ok = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("color=black:s=320x180:r=25:d=1,drawbox=c=white:t=fill:enable='gte(n,24)'")
        .args(["-c:v", "mpeg2video", "-bf", "2", "-q:v", "2"])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        idn_common::testing::skip("ffmpeg", "no ffmpeg here");
        return;
    }
    let p = publisher();
    let player = FilePlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Ends white")
        },
        &path,
        Arc::new(Ffmpeg::probe()),
        PlayerConfig {
            paused: true,
            ..Default::default()
        },
    )
    .unwrap();
    let rx = input(player.output().port(), None);
    let end = Instant::now() + Duration::from_secs(10);
    while player.output().receivers() == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    player.resume();
    let (mut black, mut white) = (0, 0);
    let end = Instant::now() + Duration::from_secs(10);
    while white == 0 && Instant::now() < end {
        if let Some(InputEvent::Video(v)) = rx.recv(Duration::from_millis(50)) {
            let y = &v.picture.planes[0].data;
            match y.iter().map(|&b| b as u64).sum::<u64>() / y.len().max(1) as u64 {
                0..=128 => black += 1,
                _ => white += 1,
            }
        }
    }
    println!("{black} black pictures, {white} white");
    assert!(black > 0, "the file played");
    assert_eq!(white, 1, "its last picture");
}

/// Each item of a list goes out described in its own file's colours and bits: a 10-bit HDR
/// clip, a BT.601 photo, and BT.709 SDR again for an RGB picture after them.
#[test]
fn a_lists_items_keep_their_own_colours() {
    use idn_ffmpeg::player::{ListConfig, ListItem, ListPlayer};
    let d = dir("a_lists_items_keep_their");
    let make = |name: &str, graph: &str, args: &[&str]| {
        let path = d.join(name);
        std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", graph])
            .args(args)
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success())
            .then(|| path.to_string_lossy().into_owned())
    };
    let hdr = make(
        "hdr.mkv",
        "color=red:s=320x180:r=25:d=1,format=yuv420p10le,\
         setparams=range=tv:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
        &[
            "-c:v",
            "ffv1",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
        ],
    );
    let photo = make(
        "photo.jpg",
        "color=red:s=1280x720",
        &["-frames:v", "1", "-pix_fmt", "yuvj420p"],
    );
    let (Some(hdr), Some(photo)) = (hdr, photo) else {
        idn_common::testing::skip("ffmpeg", "no ffmpeg here");
        return;
    };
    let rgb = d.join("rgb.bmp");
    write_bmp(&rgb, [0, 200, 0]);
    let item = |path: String| ListItem {
        path,
        seconds: 1.0,
        id: None,
    };
    let p = publisher();
    let list = ListPlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Colours")
        },
        vec![
            item(hdr),
            item(photo),
            item(rgb.to_string_lossy().into_owned()),
        ],
        Arc::new(Ffmpeg::probe()),
        ListConfig {
            looped: true,
            ..Default::default()
        },
    )
    .unwrap();
    let rx = input(list.output().port(), None);
    // The colours said, in order (a run of the same counted once).
    let mut seen: Vec<(String, String)> = Vec::new();
    // The bits said with each (told beside the pictures: right within a picture or two).
    let mut with_bits = std::collections::BTreeSet::new();
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end && seen.len() < 5 {
        if let Some(InputEvent::Video(v)) = rx.recv(Duration::from_millis(20)) {
            let c = (v.color.matrix.clone(), v.color.transfer.clone());
            with_bits.insert((c.0.clone(), v.color.bits));
            if seen.last() != Some(&c) {
                seen.push(c);
            }
        }
    }
    // (Whatever was showing when the input connected: from the HDR clip on.)
    let turn = [
        ("bt_2020", "bt_2100_pq"),
        ("bt_601", "bt_709"),
        ("bt_709", "bt_709"),
    ];
    let first = seen.iter().position(|c| c.0 == "bt_2020");
    let from: Vec<(&str, &str)> = seen[first.expect("the HDR clip said so")..]
        .iter()
        .map(|c| (c.0.as_str(), c.1.as_str()))
        .collect();
    assert!(from.len() >= 3, "{seen:?}");
    assert_eq!(from[..3], turn, "{seen:?}");
    for (matrix, bits) in [("bt_2020", 10), ("bt_601", 8), ("bt_709", 8)] {
        assert!(
            with_bits.contains(&(matrix.to_owned(), bits)),
            "{matrix}, {bits} bits: {with_bits:?}"
        );
    }
}

/// A 10-bit file's ramp reaches a receiver that asks for more than 8 bits with levels
/// between the 8-bit ones, and as an 8-bit picture with the setting off.
#[test]
fn a_10_bit_file_plays_in_10_bits() {
    let d = dir("a_10_bit_file_plays_in_10");
    let path = d.join("ramp.mkv");
    // Flat steps of one 10-bit level, 16 samples wide.
    let ok = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(
            "color=black:s=320x176:r=25:d=2,format=yuv422p10le,\
             geq=lum='400+floor(X/16)':cb=512:cr=512",
        )
        .args(["-c:v", "ffv1"])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        idn_common::testing::skip("ffmpeg", "no ffmpeg here");
        return;
    }
    let p = publisher();
    for ten_bit in [true, false] {
        let player = FilePlayer::open(
            &p,
            OutputConfig {
                port: free_port(),
                ..OutputConfig::new("Ramp")
            },
            &path,
            Arc::new(Ffmpeg::probe()),
            PlayerConfig {
                looped: true,
                ten_bit,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            player.output().color_info().bits,
            if ten_bit { 10 } else { 8 }
        );
        let rx = Input::open(InputConfig {
            machine: false,
            link: Some(LinkConfig::ephemeral()),
            precise: true,
            ..InputConfig::new(&format!("127.0.0.1:{}", player.output().port()))
        })
        .unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        let mut got = None;
        while got.is_none() && Instant::now() < end {
            if let Some(InputEvent::Video(v)) = rx.recv(Duration::from_millis(50)) {
                got = Some(v);
            }
        }
        let v = got.expect("a picture");
        assert_eq!(v.picture.high_precision, ten_bit);
        if !ten_bit {
            continue;
        }
        let y = &v.picture.precise.as_ref().expect("precise planes")[0];
        // The middle of each step, away from its edges, in 10-bit levels.
        let exact = (0..20)
            .filter(|s| y.data[80 * y.width + s * 16 + 8].abs_diff((400 + *s as u16) << 6) < 32)
            .count();
        assert_eq!(exact, 20, "every 10-bit level");
    }
}

/// A file's pictures kept on the GPU have the samples those going through memory have: 10
/// bits as 16 bits a sample, or rounded there with the setting off, and 8 bits as 8; and
/// they are described alike.
#[cfg(all(feature = "gpu", target_os = "linux"))]
#[test]
fn a_files_pictures_on_the_gpu_are_those_through_memory() {
    use idn_ffmpeg::DecoderChoice;
    use idn_open_protocol::api::TappedFrame;
    use idn_open_protocol::color::Transfer;
    use idn_open_protocol::gpu::{ReadBuffers, open_device};
    use idn_open_protocol::picture::Depth;
    // Above 1080p: 4:2:0 both ways. Each picture is two 8-bit levels from the one before.
    const PICTURES: usize = 6;
    let Some(hand) = open_device("player test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let d = dir("a_files_pictures_on_the_gpu");
    let ff = Arc::new(Ffmpeg::probe());
    for (format, ten_bit) in [
        ("yuv420p10le", true),
        ("yuv420p10le", false),
        ("yuv420p", true),
    ] {
        let what = format!("{format}, ten_bit {ten_bit}");
        let deep = format == "yuv420p10le";
        let path = d.join(format!("{format}.mkv"));
        // (Levels for 10 bits; an 8-bit file's are a quarter of them.)
        let by = if deep { 1 } else { 4 };
        let graph = format!(
            "color=black:s=2560x1440:r=10,format={format},\
             geq=lum='(64+X/4+8*N)/{by}':cb='(400+X/8)/{by}':cr='(600-Y/8)/{by}',\
             setparams=range=tv:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc"
        );
        let made = path.exists()
            || std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &graph])
                .args(["-frames:v", &PICTURES.to_string()])
                .args(["-c:v", "libx265", "-preset", "ultrafast"])
                .args(["-x265-params", "lossless=1:log-level=none"])
                .arg(&path)
                .status()
                .is_ok_and(|s| s.success());
        if !made {
            idn_common::testing::skip("ffmpeg", "no ffmpeg with libx265 here");
            return;
        }
        let p = publisher();
        // The first `n` pictures `take` keeps, played with `decoder`, or fewer in `secs`.
        let play = |decoder: DecoderChoice, n: usize, secs: u64, take: fn(&TappedFrame) -> bool| {
            let player = FilePlayer::open(
                &p,
                OutputConfig {
                    port: free_port(),
                    ..OutputConfig::new("Kept")
                },
                &path,
                ff.clone(),
                PlayerConfig {
                    looped: true,
                    pass_through: false,
                    remember_decoder: false,
                    decoder: Some(decoder),
                    ten_bit,
                    ..Default::default()
                },
            )
            .unwrap();
            if decoder == DecoderChoice::Gpu {
                player.use_gpu(Some(hand.clone()));
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let _tap = player.output().tap_gpu_precise_while(
                || true,
                move |f: &TappedFrame| {
                    if f.width > 0 && take(f) {
                        let _ = tx.send(f.clone());
                    }
                },
            );
            let end = Instant::now() + Duration::from_secs(secs);
            let mut got = Vec::new();
            while got.len() < n
                && let Ok(f) = rx.recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                got.push(f);
            }
            got
        };
        // Planes of 16 bits a sample, an 8-bit `v` as `v << 8`.
        let kept = ReadBuffers::default();
        let samples = |f: &TappedFrame| -> Vec<Vec<u16>> {
            match (&f.gpu, &f.precise) {
                (Some(g), _) => g.read_planes16_kept(&hand, &kept).unwrap(),
                (None, Some(p)) => p.iter().map(|p| p.data.clone()).collect(),
                (None, None) => {
                    let up =
                        |d: &[u8]| -> Vec<u16> { d.iter().map(|v| u16::from(*v) << 8).collect() };
                    f.planes.iter().map(|p| up(&p.data)).collect()
                }
            }
        };
        // Every picture of the file, whichever comes first.
        let memory = play(DecoderChoice::Software, PICTURES + 1, 30, |f| {
            f.gpu.is_none()
        });
        assert_eq!(
            memory.len(),
            PICTURES + 1,
            "{what}: pictures through memory"
        );
        let memory: Vec<_> = memory.iter().map(|f| (samples(f), f.color)).collect();
        let there = play(DecoderChoice::Gpu, 3, 8, |f| f.gpu.is_some());
        if there.is_empty() {
            let why = format!("no {format} picture stayed on the GPU");
            idn_common::testing::skip("gpu-feature", why);
            continue;
        }
        // (FFmpeg's scaler and the GPU may round a half apart.)
        let apart = if deep && !ten_bit { 1 << 8 } else { 0 };
        for f in &there {
            let g = f.gpu.as_ref().unwrap();
            let sixteen = deep && ten_bit;
            assert_eq!(g.desc.depth == Depth::Sixteen, sixteen, "{what}");
            assert_eq!(g.desc.bits, if sixteen { 10 } else { 8 }, "{what}");
            assert_eq!(g.desc.color.transfer, Transfer::Pq, "{what}");
            assert!(!f.planes.has_samples(), "{what}: downloaded too");
            let got = samples(f);
            let same = memory.iter().any(|(m, color)| {
                assert_eq!(*color, f.color, "{what}");
                m.len() == got.len()
                    && m.iter().zip(&got).all(|(a, b)| {
                        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= apart)
                    })
            });
            assert!(same, "{what}: a picture memory never had");
        }
    }
}

/// A looped file that can't be opened at its end (its network share went away) plays on
/// once it is back; it ended the player for good.
#[test]
fn a_looped_file_comes_back_after_an_outage() {
    let d = dir("outage");
    let (path, gone) = (d.path().join("tone.wav"), d.path().join("gone.wav"));
    // 0.3 s of 48 kHz mono, 16 bits.
    let samples = 14_400u32;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // channels
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&96_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(samples * 2).to_le_bytes());
    for i in 0..samples {
        let x = if i / 50 % 2 == 0 { 8000i16 } else { -8000 };
        wav.extend_from_slice(&x.to_le_bytes());
    }
    std::fs::write(&path, &wav).unwrap();
    let p = publisher();
    let player = FilePlayer::open(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Outage")
        },
        &path,
        Arc::new(Ffmpeg::probe()),
        PlayerConfig {
            looped: true,
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::rename(&path, &gone).unwrap();
    idn_common::testing::wait_for("the file missed", Duration::from_secs(10), || {
        matches!(player.status().state, PlayerState::Failed(_))
    });
    std::fs::rename(&gone, &path).unwrap();
    idn_common::testing::wait_for("the file played again", Duration::from_secs(10), || {
        player.status().state == PlayerState::Playing
    });
    // Its sound too, not the word alone.
    let rx = input(player.output().port(), None);
    let end = Instant::now() + Duration::from_secs(10);
    while !matches!(
        rx.recv(Duration::from_millis(100)),
        Some(InputEvent::Audio(_))
    ) {
        assert!(Instant::now() < end, "no sound after the file came back");
    }
}
