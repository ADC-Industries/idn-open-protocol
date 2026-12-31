//! A chain's main thread: its commands one after another, and between them its plugins'
//! timers, descriptors, windows and restarts.

use super::commands::command;
use super::runloop::{Fired, RunLoop};
use super::window;
use super::{AudioJob, Chain, Job, Levels, Note, mark_busy};
use crate::protocol::{Msg, busy_mark, made};
use idn_common::backoff::Backoff;
use idn_common::rt as priority;
use serde_json::json;
use std::rc::Rc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

/// The first and the longest wait before a plugin that couldn't be started again is tried
/// again by itself.
pub(super) const TRY_AGAIN: (Duration, Duration) =
    (Duration::from_secs(5), Duration::from_secs(60));

/// A plugin is stopped and started at most this often (one that asks each time it is
/// started would never play).
const RESTART_EVERY: Duration = Duration::from_secs(1);

/// Starts a chain's main thread; it ends (closing windows, dropping its plugins there,
/// after their audio sides) when its sender is dropped. It notes the plugin it calls in
/// `note`.
pub(super) fn main_worker(
    id: u32,
    audio: Sender<AudioJob>,
    events: Sender<Msg>,
    levels: Levels,
    note: Option<Note>,
) -> Sender<Job> {
    let (tx, rx): (Sender<Job>, Receiver<Job>) = channel();
    std::thread::Builder::new()
        .name(format!("chain {id}"))
        .spawn(move || {
            // Below the audio threads. (On any CPU until its first window: a thread a plugin
            // starts as it is made has this one's CPUs, and a plugin's own sound threads were
            // all kept on one, the one its window draws on.)
            priority::background_this_thread();
            let mut drew = false;
            let cell = note.as_ref().and_then(Note::cell);
            let rl = Rc::new(RunLoop::default());
            let mut chain: Option<Chain> = None;
            let mut next_owner = 1u64;
            loop {
                let busy = rl.busy()
                    || chain
                        .as_ref()
                        .is_some_and(|c| c.plugins.iter().any(|p| p.window.is_some()));
                // With a window open: the run loop's timers, descriptors and window events
                // every few milliseconds between commands.
                let job = if busy {
                    match rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(j) => Some(j),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match rx.recv() {
                        Ok(j) => Some(j),
                        Err(_) => break,
                    }
                };
                if let Some(f) = job {
                    // (Looked into here: a state's megabytes held up every chain's blocks
                    // while the thread that hands them out read through it.)
                    let Ok(Msg::Json(v)) = f.parse() else {
                        continue;
                    };
                    drop(f);
                    let request = v["id"].clone();
                    let plugin = v["index"].as_u64().map(|i| i as usize);
                    // Plugins' windows draw here: on one CPU from the first one on, so a busy
                    // interface never keeps the audio threads waiting for theirs.
                    if !drew && v["cmd"].as_str() == Some("editor") {
                        drew = true;
                        priority::lower_this_thread();
                    }
                    mark_busy(cell, busy_mark(id, plugin, true));
                    let mut r = match command(
                        &v,
                        &mut chain,
                        &rl,
                        &mut next_owner,
                        &audio,
                        id,
                        &levels,
                        cell,
                    ) {
                        Ok(r) => r,
                        Err(e) => json!({"error": e}),
                    };
                    mark_busy(cell, 0);
                    r["id"] = request;
                    // (Made into bytes here too, not on the thread that writes the sound.)
                    let _ = events.send(made(&r).unwrap_or(Msg::Json(r)));
                }
                if let Some(c) = chain.as_mut() {
                    service(id, c, &rl, &events, cell);
                    restarts(id, c, &audio, &events, cell);
                }
            }
            // The audio side goes first, then the plugins (CLAP deactivates with it back).
            // An audio thread stuck in a plugin still holds their processors: they are
            // kept for good then, never unloaded under a running call.
            mark_busy(cell, busy_mark(id, None, true));
            let (ack, done) = channel();
            let freed = audio.send(AudioJob::Install(0, Vec::new(), ack)).is_err()
                || done.recv_timeout(Duration::from_secs(2)).is_ok();
            if freed {
                drop(chain);
            } else {
                if let Some(c) = chain.as_mut() {
                    c.listed = None;
                }
                std::mem::forget(chain);
            }
            mark_busy(cell, 0);
        })
        .expect("a thread for a chain");
    tx
}

/// Timers, descriptors, windows closed or resized, and parameters moved in windows; the
/// plugin called noted in `cell` (the chain's main thread's note).
fn service(id: u32, c: &mut Chain, rl: &RunLoop, events: &Sender<Msg>, cell: Option<&AtomicU64>) {
    for f in rl.due() {
        match f {
            Fired::Func(f) => {
                mark_busy(cell, busy_mark(id, None, true));
                f();
            }
            Fired::Timer(owner, t) => {
                if let Some((i, s)) = c
                    .plugins
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| s.owner == owner)
                {
                    mark_busy(cell, busy_mark(id, Some(i), true));
                    s.plugin.on_timer(t);
                }
            }
            Fired::Fd(owner, fd, flags) => {
                if let Some((i, s)) = c
                    .plugins
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| s.owner == owner)
                {
                    mark_busy(cell, busy_mark(id, Some(i), true));
                    s.plugin.on_fd(fd, flags);
                }
            }
        }
    }
    mark_busy(cell, busy_mark(id, None, true));
    window::pump();
    for (i, s) in c.plugins.iter_mut().enumerate() {
        mark_busy(cell, busy_mark(id, Some(i), true));
        if let Some(w) = s.window.as_mut() {
            if w.closed() || s.plugin.editor_gone() {
                s.plugin.close_editor();
                s.window = None;
                let _ = events.send(Msg::Json(
                    json!({"event": "editor_closed", "chain": id, "index": i}),
                ));
            } else if let Some((width, height)) = s.plugin.take_resize() {
                w.resize(width, height);
            }
        }
        for (param, value) in s.plugin.edits() {
            let _ = events.send(Msg::Json(
                json!({"event": "param", "chain": id, "index": i, "param": param, "value": value}),
            ));
        }
    }
    mark_busy(cell, 0);
}

/// The plugins that asked for it stopped and started, their chain playing on without them
/// meanwhile; the desk reads the chain's latency again by itself. (Not acted on, a plugin
/// whose look-ahead was changed kept the old one, or its sound was out of line.) One that
/// couldn't be started again is told to the desk by its place, tried again by itself
/// ([`TRY_AGAIN`]; its place in the chain passes the sound meanwhile), and told again once a
/// later restart of it works.
pub(super) fn restarts(
    id: u32,
    c: &mut Chain,
    audio: &Sender<AudioJob>,
    events: &Sender<Msg>,
    cell: Option<&AtomicU64>,
) {
    let Chain { plugins, fades, .. } = c;
    for (i, s) in plugins.iter_mut().enumerate() {
        let r = &mut s.restart;
        r.asked |= s.plugin.take_restart();
        let now = Instant::now();
        r.asked |= r.stopping.is_none() && r.again.as_ref().is_some_and(|(_, at)| now >= *at);
        if r.stopping.is_none() && r.asked && r.last.is_none_or(|t| t.elapsed() >= RESTART_EVERY) {
            let (ack, stopping) = channel();
            if audio.send(AudioJob::Take(i, ack)).is_ok() {
                (r.asked, r.last, r.stopping) = (false, Some(Instant::now()), Some(stopping));
            }
        }
        let Some(stopping) = &r.stopping else {
            continue;
        };
        match stopping.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => r.stopping = None,
            // (The audio thread is busy in a plugin: looked at again next time.)
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                r.stopping = None;
                continue;
            }
        }
        mark_busy(cell, busy_mark(id, Some(i), true));
        match s.plugin.restart() {
            Ok(p) => {
                let fade = fades.make(s.plugin.latency());
                let _ = audio.send(AudioJob::Put(i, p, s.bypass, fade));
                s.restart.again = None;
                if s.restart.failed.take().is_some() {
                    let _ = events.send(Msg::Json(
                        json!({"event": "plugin_running", "chain": id, "index": i}),
                    ));
                }
            }
            // (Not "failed": the chain goes on, and the desk would set it aside.)
            Err(e) => {
                let e = format!(
                    "{} couldn't be started again ({e}): this strip plays without it",
                    s.plugin.name()
                );
                // (Said once while it goes on failing for the same reason.)
                if s.restart.failed.as_ref() != Some(&e) {
                    eprintln!("idn-plugin-host: chain {id}: {e}");
                    let _ = events.send(Msg::Json(
                        json!({"event": "plugin_failed", "chain": id, "index": i, "error": e}),
                    ));
                }
                s.restart.failed = Some(e);
                let mut waits = match s.restart.again.take() {
                    Some((waits, _)) => waits,
                    None => Backoff::new(TRY_AGAIN.0, TRY_AGAIN.1),
                };
                let at = Instant::now() + waits.next();
                s.restart.again = Some((waits, at));
            }
        }
        mark_busy(cell, 0);
    }
}
