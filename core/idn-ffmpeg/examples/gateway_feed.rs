//! Feeds a recording gateway directly, inside this one program (no IDN connection), with
//! correctly stamped pictures and sound, and writes an MP4 file: for measuring where the
//! sound lands in it. The sound may begin before the first picture and may be handed over
//! late; its stamps are right all the same.
//! Run: gateway_feed --out FILE.mp4 --sound-early 33 --sound-late 34
//!      [--block MS] [--size WxH] [--encoder NAME]
//!
//! Media timeline: 5.5 s; picture n is at n/30 s, sound sample s at s/48000 s. The pictures
//! are black, frames 30, 75 and 120 (1.0, 2.5, 4.0 s) white; a 1 kHz beep (100 ms, −12 dBFS,
//! stereo) starts with each of them, at sample 1600·n, phase 0 at its first sample.
//!
//! - `--sound-early MS` (default 0): the sound begins MS before the first picture, with
//!   silence stamped so.
//! - `--sound-late MS` (default 0): every block of sound is handed over MS after it is due.
//!   A block is due at the time of its first sample, as a picture is at its own.
//!   (A program that hands a block over once its last sample is there is late by a block:
//!   for sound from 10 ms before the first picture, given just after that picture,
//!   `--sound-early 10 --sound-late 11`.)
//! - `--block MS` (default 10): the length of a block of sound.
//! - `--size WxH` (default 1920x1080): the pictures' size, even numbers.
//! - `--encoder NAME` (default `cpu`): the H.264 encoder: `cpu` (OpenH264, else libx264),
//!   `gpu` (this machine's), or one by its name (`openh264`, `x264`, `vaapi`, `nvenc`, …).
//!
//! Expected in the file, whatever the options: beep onset − flash = 0 at all three flashes.
//! (Times within the file: it may start a few pictures into the media, on the first keyframe
//! that has its sound.) A file that is there already isn't written over: the line at the
//! end says which was written.

use idn_ffmpeg::gateway::{Container, Destination, Gateway, State};
use idn_ffmpeg::{Backend, Ffmpeg};
use idn_open_protocol::api::{TappedFrame, timestamp_now};
use idn_open_protocol::codec::Codec;
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::Arc;
use std::time::{Duration, Instant};

const RATE: i64 = 48_000;
const FPS: i64 = 30;
const PER_FRAME: i64 = RATE / FPS;
const FRAMES: i64 = 165; // 5.5 s
const FLASHES: [i64; 3] = [30, 75, 120];

struct Options {
    out: String,
    early_ms: i64,
    late_ms: i64,
    block_ms: i64,
    size: (usize, usize),
    encoder: String,
}

fn usage(why: &str) -> ! {
    eprintln!(
        "{why}\nusage: gateway_feed --out FILE.mp4 [--sound-early MS] [--sound-late MS] \
         [--block MS] [--size WxH] [--encoder cpu|gpu|NAME]"
    );
    std::process::exit(2);
}

fn options() -> Options {
    let mut o = Options {
        out: String::new(),
        early_ms: 0,
        late_ms: 0,
        block_ms: 10,
        size: (1920, 1080),
        encoder: "cpu".into(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let Some(v) = args.next() else {
            usage(&format!("{a}: unknown, or its value is missing"));
        };
        let ms = |least: i64| match v.parse::<i64>() {
            Ok(n) if (least..=2_000).contains(&n) => n,
            _ => usage(&format!("{a} {v}: {least} to 2000 ms")),
        };
        match a.as_str() {
            "--out" => o.out = v,
            "--sound-early" => o.early_ms = ms(0),
            "--sound-late" => o.late_ms = ms(0),
            "--block" => o.block_ms = ms(1),
            "--size" => {
                o.size = v
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                    .filter(|&(w, h): &(usize, usize)| {
                        w >= 16 && h >= 16 && w % 2 == 0 && h % 2 == 0
                    })
                    .unwrap_or_else(|| usage(&format!("--size {v}: WxH, even, 16 at least")));
            }
            "--encoder" => o.encoder = v.to_lowercase(),
            _ => usage(&format!("{a}: unknown")),
        }
    }
    if o.out.is_empty() {
        usage("--out FILE.mp4 is needed");
    }
    o
}

/// This machine's FFmpeg with the H.264 encoder `name` says.
fn ffmpeg(name: &str) -> Ffmpeg {
    let ff = Ffmpeg::probe();
    let h264 = |list: &[(Codec, Backend)]| -> Vec<Backend> {
        let of_h264 = list.iter().filter(|e| e.0 == Codec::H264);
        of_h264.map(|e| e.1).collect()
    };
    let gpu = h264(ff.encoders());
    let mut all = gpu.clone();
    all.extend(h264(ff.gpu_alternatives()));
    all.extend(h264(ff.cpu_encoders()));
    let chosen = match name {
        "cpu" => ff.cpu_h264(),
        "gpu" => gpu.first().copied(),
        _ => all
            .iter()
            .copied()
            .find(|b| format!("{b:?}").to_lowercase() == name),
    };
    let Some(b) = chosen else {
        eprintln!("no H.264 encoder \"{name}\" here; there are: {all:?}");
        std::process::exit(1);
    };
    println!("H.264 encoder: {b:?}");
    ff.with_encoder(Codec::H264, b)
}

/// The samples `from..from + n` of the media timeline (stereo).
fn samples(from: i64, n: i64) -> Vec<Vec<f32>> {
    let ch: Vec<f32> = (from..from + n)
        .map(|s| {
            let mut into = FLASHES.iter().map(|f| s - f * PER_FRAME);
            into.find(|i| (0..RATE / 10).contains(i)).map_or(0.0, |i| {
                let t = i as f64 / RATE as f64;
                // 0.25: −12 dBFS.
                (0.25 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()) as f32
            })
        })
        .collect();
    vec![ch.clone(), ch]
}

/// A picture of one grey, 4:2:2.
fn picture((w, h): (usize, usize), y: u8) -> Arc<Vec<Plane>> {
    let plane = |width: usize, v: u8| Plane {
        width,
        height: h,
        data: vec![v; width * h],
    };
    Arc::new(vec![plane(w, y), plane(w / 2, 128), plane(w / 2, 128)])
}

fn sleep_until(t: Instant) {
    std::thread::sleep(t.saturating_duration_since(Instant::now()));
}

fn main() -> std::io::Result<()> {
    idn_open_protocol::log::set_logger(idn_open_protocol::log::print_logger);
    let o = options();
    let (w, h) = o.size;
    let (black, white) = (picture(o.size, 16), picture(o.size, 235));
    let gw = Arc::new(Gateway::new(Arc::new(ffmpeg(&o.encoder))));
    let id = gw.add(Destination::File(o.out.clone().into(), Container::Mp4))?;

    // The media timeline's zero, as an instant and as a stamp (100 ns): far enough ahead for
    // the sound that comes before it.
    let lead_ms = 200 + o.early_ms;
    let start = Instant::now() + Duration::from_millis(lead_ms as u64);
    let t0 = timestamp_now() + lead_ms * 10_000;

    let sound = {
        let gw = gw.clone();
        let block = o.block_ms * RATE / 1000;
        let first = -o.early_ms * RATE / 1000;
        // When the first block is handed over: `lead_ms` is longer than `early_ms`, so this
        // is never before now.
        let begin = start - Duration::from_millis(o.early_ms as u64)
            + Duration::from_millis(o.late_ms as u64);
        std::thread::spawn(move || {
            let mut s = first;
            while s < FRAMES * PER_FRAME {
                let at = (s * 10_000_000).div_euclid(RATE);
                let f = TappedFrame::sound(
                    samples(s, block),
                    RATE as u32,
                    (FPS as u32, 1),
                    at,
                    t0 + at,
                );
                sleep_until(begin + Duration::from_secs_f64((s - first) as f64 / RATE as f64));
                gw.send(&f);
                s += block;
            }
        })
    };

    let status = || gw.status().into_iter().find(|s| s.id == id);
    // The furthest the sound was from its place, as the gateway saw it.
    let mut most_move_us = 0i32;
    for n in 0..FRAMES {
        let planes = if FLASHES.contains(&n) { &white } else { &black };
        let at = n * 10_000_000 / FPS;
        let f = TappedFrame::picture(
            Fourcc::Shq2,
            w,
            h,
            planes.clone(),
            (FPS as u32, 1),
            at,
            t0 + at,
        );
        sleep_until(start + Duration::from_secs_f64(n as f64 / FPS as f64));
        gw.send(&f);
        if let Some(s) = status()
            && s.sound_move_us.abs() > most_move_us.abs()
        {
            most_move_us = s.sound_move_us;
        }
    }
    sound.join().expect("the sound's thread");
    // What waits for the encoders is encoded before the gateway is closed (closing it
    // finishes the file with what is encoded by then).
    std::thread::sleep(Duration::from_millis(500));
    let last = status().expect("the recording's status");
    gw.close(Duration::from_secs(30));
    if !gw.unfinished().is_empty() {
        return Err(std::io::Error::other("the file wasn't finished in 30 s"));
    }
    if let Some(State::Failed(why)) = status().map(|s| s.state) {
        return Err(std::io::Error::other(why));
    }
    if last.state != State::Live {
        return Err(std::io::Error::other(format!(
            "nothing was recorded: {:?}",
            last.state
        )));
    }
    println!(
        "sound_move_us {} at the end, {most_move_us} at most; pictures skipped {}, packets \
         dropped {}; written: {}",
        last.sound_move_us, last.skipped_pictures, last.dropped, last.target
    );
    Ok(())
}
