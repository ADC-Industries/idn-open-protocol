//! What several of this crate's tests need: a recording made on the spot, an offline desk
//! on it, an export waited for, and a WAV read back.

use crate::Console;
use crate::engine::OfflineConfig;
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A sine of `n` samples, its peak `amp`.
pub(crate) fn sine(freq: f32, amp: f32, n: usize, rate: u32) -> Vec<f32> {
    (0..n)
        .map(|k| amp * (std::f32::consts::TAU * freq * k as f32 / rate as f32).sin())
        .collect()
}

pub(crate) fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// A mono float WAV of `samples`.
fn track(path: &Path, rate: u32, samples: &[f32]) {
    let mut w = WavWriter::create(path, Pcm::F32, 1, rate).unwrap();
    w.write(samples).unwrap();
    w.sync().unwrap();
}

/// A recording `name` in `root` of two mono tracks (`01 Pastor.wav`, `02 Keys.wav`, on
/// inputs 1 and 2, named in its `session.json`): its folder.
pub(crate) fn recording(root: &Path, name: &str, rate: u32, tracks: [&[f32]; 2]) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, t) in ["01 Pastor.wav", "02 Keys.wav"].iter().zip(tracks) {
        track(&dir.join(file), rate, t);
    }
    let session = json!({"rate": rate, "started": "2026-01-01 10:00:00", "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    dir
}

/// A folder of mono tracks alone (`01.wav`, `02.wav`…: desk inputs 1, 2…), nothing else
/// said of them.
pub(crate) fn tracks_alone(name: &str, rate: u32, tracks: &[Vec<f32>]) -> TempDir {
    let dir = TempDir::new(name);
    for (k, t) in tracks.iter().enumerate() {
        track(&dir.join(format!("{:02}.wav", k + 1)), rate, t);
    }
    dir
}

/// An offline desk on the recording `dir`, its state and exports in `root`, with the edit
/// list `edit` open.
pub(crate) fn offline(root: &Path, dir: &Path, edit: Option<&str>) -> Console {
    Console::start_offline(OfflineConfig {
        recording: dir.to_owned(),
        state_dir: Some(root.join("state")),
        exports: Some(root.join("exports")),
        mdns: Some(false),
        edit: edit.map(str::to_owned),
        ..Default::default()
    })
    .unwrap()
}

/// The export `id`'s end, waited for.
pub(crate) fn ended(c: &Console, id: &Value) -> Value {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let s = c.render_state();
        if s["last"]["id"] == id["id"] {
            return s["last"].clone();
        }
        assert!(Instant::now() < end, "the export did not end: {s}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A WAV read back whole: its rate and its channels.
pub(crate) fn read_wav(p: &Path) -> (u32, Vec<Vec<f32>>) {
    let mut w = crate::record::WavIn::open(p).unwrap();
    let mut out = vec![Vec::new(); usize::from(w.channels)];
    let n = w.frames as usize;
    assert_eq!(w.read(n, &mut out).unwrap(), n, "{}", p.display());
    (w.rate, out)
}
