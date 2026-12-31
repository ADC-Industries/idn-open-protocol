//! A chain's audio thread: it only processes, each plugin in its turn, and keeps the
//! plugins' output peaks and how long each takes ([`super::cost`]).

use super::fade::Place;
use super::{AudioJob, Levels, Note, RATE, mark_busy};
use crate::protocol::{ChainAudio, busy_mark};
use idn_common::rt as priority;
use idn_common::sync::LockOk as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// Starts a chain's audio thread; it notes the plugin it processes in `note`.
pub(super) fn audio_worker(
    id: u32,
    done: Sender<(u64, ChainAudio)>,
    levels: Levels,
    note: Option<Note>,
) -> Sender<AudioJob> {
    let (tx, rx): (Sender<AudioJob>, Receiver<AudioJob>) = channel();
    std::thread::Builder::new()
        .name(format!("chain {id} audio"))
        .spawn(move || {
            priority::audio_this_thread();
            priority::flush_denormals();
            let cell = note.as_ref().and_then(Note::cell);
            let mut channels = 0usize;
            let mut procs: Vec<Place> = Vec::new();
            let mut buf: Vec<Vec<f32>> = Vec::new();
            while let Ok(job) = rx.recv() {
                match job {
                    AudioJob::Install(ch, p, ack) => {
                        // (The old processors are dropped here: their plugins' code runs.)
                        mark_busy(cell, busy_mark(id, None, false));
                        procs = p;
                        mark_busy(cell, 0);
                        channels = ch;
                        buf = vec![Vec::new(); ch];
                        *levels.lock_ok() = vec![0.0; procs.len()];
                        let _ = ack.send(());
                    }
                    AudioJob::Bypass(i, on, fade) => {
                        if let Some(p) = procs.get_mut(i) {
                            p.bypass(on, fade);
                        }
                    }
                    AudioJob::Take(i, ack) => {
                        if let Some(p) = procs.get_mut(i) {
                            mark_busy(cell, busy_mark(id, Some(i), false));
                            p.take();
                            mark_busy(cell, 0);
                        }
                        let _ = ack.send(());
                    }
                    AudioJob::Put(i, new, bypass, fade) => {
                        if let Some(p) = procs.get_mut(i) {
                            p.put(new, bypass, fade);
                        }
                    }
                    AudioJob::Block(seq, b) => {
                        let out = if procs.is_empty() {
                            b
                        } else {
                            process(channels, &mut procs, &mut buf, b, &levels, cell)
                        };
                        let _ = done.send((seq, out));
                    }
                }
            }
        })
        .expect("a thread for a chain");
    tx
}

/// A block through its chain, each plugin noted in `cell` while it runs.
fn process(
    channels: usize,
    procs: &mut [Place],
    buf: &mut [Vec<f32>],
    b: ChainAudio,
    levels: &Levels,
    cell: Option<&AtomicU64>,
) -> ChainAudio {
    let frames = b.frames as usize;
    let chain = b.chain;
    // How long the block lasts, at the desk's rate.
    let rate = u64::from(RATE.load(Ordering::Relaxed).max(8_000));
    let period = Duration::from_nanos(u64::from(b.frames) * 1_000_000_000 / rate);
    // The block into the chain's buffers (missing channels silent).
    for (ch, x) in buf.iter_mut().enumerate() {
        x.clear();
        if ch < b.channels as usize {
            x.extend_from_slice(b.channel(ch));
        } else {
            x.resize(frames, 0.0);
        }
    }
    // Each plugin's output peak, kept until read (never waiting for the reader: a busy
    // lock skips this block's). Taken after each plugin, never held while one runs: a
    // plugin hung in its processing held it, and the chain's main thread waited for it
    // for good at the next "levels".
    for (i, p) in procs.iter_mut().enumerate() {
        if p.runs() {
            mark_busy(cell, busy_mark(chain, Some(i), false));
            p.process_timed(buf, frames, period);
        }
        if let Some(mut held) = levels.try_lock_ok()
            && let Some(l) = held.get_mut(i)
        {
            let peak = buf
                .iter()
                .flat_map(|x| x[..frames].iter())
                .fold(0f32, |m, v| m.max(v.abs()));
            *l = l.max(peak);
        }
    }
    mark_busy(cell, 0);
    // Into the block's own buffer (no allocation per block when the channels match).
    let mut data = b.data;
    data.clear();
    for x in buf.iter() {
        data.extend_from_slice(&x[..frames]);
    }
    ChainAudio {
        chain: b.chain,
        channels: channels as u16,
        frames: b.frames,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::Processor;
    use std::sync::{Arc, Mutex};

    /// The levels aren't held while a plugin processes: one hung in its processing kept
    /// them, and the chain's main thread waited for them for good.
    #[test]
    fn the_levels_are_free_while_a_plugin_processes() {
        struct Waits(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>);
        impl Processor for Waits {
            fn process(&mut self, _io: &mut [Vec<f32>], _frames: usize) {
                let _ = self.1.send(());
                let _ = self.0.recv();
            }
        }
        let (go, wait) = channel::<()>();
        let (inside, entered) = channel::<()>();
        let levels: Levels = Arc::new(Mutex::new(vec![0.0]));
        let l = levels.clone();
        let t = std::thread::spawn(move || {
            let p: Box<dyn Processor> = Box::new(Waits(wait, inside));
            let mut procs = vec![Place::new(p, false)];
            let mut buf: Vec<Vec<f32>> = vec![Vec::new()];
            let b = ChainAudio {
                chain: 1,
                channels: 1,
                frames: 4,
                data: vec![0.5; 4],
            };
            process(1, &mut procs, &mut buf, b, &l, None)
        });
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(levels.try_lock().is_ok(), "held while the plugin runs");
        go.send(()).unwrap();
        let out = t.join().unwrap();
        assert_eq!(out.data, vec![0.5; 4]);
        assert_eq!(levels.lock().unwrap()[0], 0.5);
    }
}
