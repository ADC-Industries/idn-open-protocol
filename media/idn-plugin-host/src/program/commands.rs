//! A chain's commands, run on its main thread: its plugins opened, asked, told, saved and
//! let go of.

use super::cost::Listed;
use super::fade::Place;
use super::runloop::RunLoop;
use super::window::{self, HostWindow, Parent};
use super::{ABSENT, AudioJob, Chain, Levels, Param, Plugin, RATE, Slot, Ui, mark_busy};
use super::{clap, vst3};
use crate::protocol::busy_mark;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::rc::Rc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

/// Opens a plugin by its key (`clap:PATH#ID`, `vst3:PATH#CLASS`) for `channels` channels.
fn open(
    key: &str,
    channels: usize,
    rate: f64,
    block: usize,
    ui: Ui,
) -> Result<Box<dyn Plugin>, String> {
    let (format, rest) = key
        .split_once(':')
        .ok_or("a plugin key is FORMAT:PATH#ID")?;
    let (path, id) = rest
        .rsplit_once('#')
        .ok_or("a plugin key is FORMAT:PATH#ID")?;
    match format {
        "clap" => clap::open(path, id, channels, rate, block, ui),
        "vst3" => vst3::open(path, id, channels, rate, block, ui),
        f => Err(format!("unknown plugin format {f:?}")),
    }
}

/// Plugin `p` of a `chain` command, or of a `fit` (`{"key", "state"}`), with its saved state
/// in it.
fn load_one(
    p: &Value,
    channels: usize,
    rate: f64,
    block: usize,
    ui: Ui,
) -> Result<Box<dyn Plugin>, String> {
    let key = p["key"].as_str().ok_or("plugins: each with a key")?;
    let mut plugin = open(key, channels, rate, block, ui).map_err(|e| format!("{key}: {e}"))?;
    if let Some(s) = p["state"].as_str().filter(|s| !s.is_empty()) {
        let bytes = idn_common::text::unbase64_r(s).map_err(|e| format!("{key}: state: {e}"))?;
        plugin
            .load(&bytes)
            .map_err(|e| format!("{key}: state: {e}"))?;
    }
    Ok(plugin)
}

/// A chain's command on its main thread (`cell`: its note, for the plugin being made).
#[allow(clippy::too_many_arguments)]
pub(super) fn command(
    v: &Value,
    chain: &mut Option<Chain>,
    rl: &Rc<RunLoop>,
    next_owner: &mut u64,
    audio: &Sender<AudioJob>,
    id: u32,
    levels: &Levels,
    cell: Option<&AtomicU64>,
) -> Result<Value, String> {
    let index = || {
        v["index"]
            .as_u64()
            .map(|i| i as usize)
            .ok_or("index: a number")
    };
    fn place(chain: &mut Option<Chain>, i: usize) -> Result<&mut Slot, String> {
        let c = chain.as_mut().ok_or("no such chain")?;
        c.plugins
            .get_mut(i)
            .ok_or_else(|| "no such plugin".to_owned())
    }
    // One with its plugin.
    fn slot(chain: &mut Option<Chain>, i: usize) -> Result<&mut Slot, String> {
        let s = place(chain, i)?;
        if s.empty { Err(ABSENT.into()) } else { Ok(s) }
    }
    let latency = |chain: &mut Option<Chain>| chain.as_mut().map_or(0, Chain::latency);
    match v["cmd"].as_str().unwrap_or("") {
        "chain" => {
            let channels = v["channels"].as_u64().unwrap_or(2).clamp(1, 8) as usize;
            let rate = v["rate"].as_f64().unwrap_or(48_000.0);
            if (8_000.0..=384_000.0).contains(&rate) {
                RATE.store(rate as u32, std::sync::atomic::Ordering::Relaxed);
            }
            let block = v["block"].as_u64().unwrap_or(96).clamp(1, 8192) as usize;
            let leave_out = v["leave_out"].as_bool().unwrap_or(false);
            let mut plugins: Vec<Slot> = Vec::new();
            let mut failed = Vec::new();
            for (i, p) in v["plugins"].as_array().into_iter().flatten().enumerate() {
                mark_busy(cell, busy_mark(id, Some(i), true));
                let owner = *next_owner;
                *next_owner += 1;
                let bypass = p["bypass"].as_bool().unwrap_or(false);
                if p["empty"].as_bool() == Some(true) {
                    plugins.push(Slot::new(None, owner, bypass));
                    continue;
                }
                let ui = Ui {
                    runloop: rl.clone(),
                    owner,
                };
                match load_one(p, channels, rate, block, ui) {
                    Ok(plugin) => plugins.push(Slot::new(Some(plugin), owner, bypass)),
                    // (With its place: the desk says which of the strip's plugins it was.)
                    Err(e) => {
                        // (What it had registered before it failed.)
                        rl.remove_owner(owner);
                        if !leave_out {
                            drop_slots(plugins, rl);
                            return Ok(json!({"error": e, "index": i}));
                        }
                        failed.push(json!({"index": i, "error": e}));
                        plugins.push(Slot::new(None, owner, bypass));
                    }
                }
            }
            mark_busy(cell, busy_mark(id, None, true));
            let procs: Vec<Place> = plugins
                .iter_mut()
                .map(|s| Place::new(s.plugin.processor(), s.bypass))
                .collect();
            let costs = procs.iter().map(Place::cost).collect();
            // The new audio side in place (the old one dropped there), then the old plugins.
            let (ack, done) = channel();
            audio
                .send(AudioJob::Install(channels, procs, ack))
                .map_err(|_| "the chain's audio thread stopped")?;
            if done.recv_timeout(Duration::from_secs(5)).is_err() {
                // The audio thread is stuck in a plugin and takes the new processors when
                // it frees itself: their plugins must outlive them, so they are kept for
                // good rather than dropped here under a running processor. Rare, and
                // the desk builds the chain again.
                std::mem::forget(plugins);
                return Err("the chain's audio thread didn't answer".into());
            }
            let mut c = Chain::new(plugins, channels, rate, block);
            c.listed = Some(Listed::new(id, costs));
            let (latency, tails) = (c.latency(), c.tails());
            let described: Vec<Value> = c
                .plugins
                .iter_mut()
                .map(|p| json!({"name": p.plugin.name(), "params": params_json(p.plugin.params())}))
                .collect();
            drop_chain(chain, rl);
            *chain = Some(c);
            let mut r = json!({"latency": latency, "tails": tails, "plugins": described});
            if leave_out {
                r["failed"] = Value::Array(failed);
            }
            Ok(r)
        }
        // A plugin for an empty place of a chain that plays: made here while the sound goes
        // on, then faded in.
        "fit" => {
            let i = index()?;
            if !place(chain, i)?.empty {
                return Err("that place has its plugin".into());
            }
            let c = chain.as_mut().ok_or("no such chain")?;
            let owner = *next_owner;
            *next_owner += 1;
            let ui = Ui {
                runloop: rl.clone(),
                owner,
            };
            let within = v["within_ms"].as_u64().map(Duration::from_millis);
            let began = Instant::now();
            let made = load_one(v, c.channels, c.rate, c.block, ui).and_then(|p| {
                // (The desk has given up on it: put in now, it would play unknown to it.)
                match within.filter(|w| began.elapsed() > *w) {
                    Some(w) => Err(format!("it took more than {} s to load", w.as_secs())),
                    None => Ok(p),
                }
            });
            let mut plugin = made.inspect_err(|_| rl.remove_owner(owner))?;
            let bypass = v["bypass"].as_bool().unwrap_or(false);
            let (processor, latency) = (plugin.processor(), plugin.latency());
            let put = AudioJob::Put(i, processor, bypass, c.fades.make(latency));
            // (Never sent: the processor goes with the error, before its plugin.)
            audio
                .send(put)
                .map_err(|_| "the chain's audio thread stopped")?;
            let described = json!({"name": plugin.name(), "params": params_json(plugin.params())});
            c.plugins[i] = Slot::new(Some(plugin), owner, bypass);
            Ok(json!({"latency": c.latency(), "plugin": described}))
        }
        "remove" => {
            let (ack, done) = channel();
            let freed = audio.send(AudioJob::Install(0, Vec::new(), ack)).is_err()
                || done.recv_timeout(Duration::from_secs(5)).is_ok();
            if !freed {
                // Stuck in a plugin: the plugins outlive their processors, kept for good
                // (as for "chain").
                if let Some(mut c) = chain.take() {
                    c.listed = None;
                    for s in &c.plugins {
                        rl.remove_owner(s.owner);
                    }
                    std::mem::forget(c);
                }
                return Err("the chain's audio thread didn't answer".into());
            }
            drop_chain(chain, rl);
            Ok(json!({}))
        }
        // A chain's latency now: many plugins know it only once they run (
        // LSP's limiters said 0 when built, then delayed by their look-ahead).
        // Its plugins' tails with it: a parameter (a reverb's time) changes them.
        "latency" => {
            let tails = chain.as_mut().map(Chain::tails).unwrap_or_default();
            Ok(json!({"latency": latency(chain), "tails": tails}))
        }
        // Each plugin's output peak since the last time (cleared now), in dBFS.
        "levels" => {
            let mut l = levels.lock_ok();
            let db: Vec<f64> = l
                .iter()
                .map(|&v| {
                    if v > 1e-7 {
                        (20.0 * f64::from(v).log10() * 10.0).round() / 10.0
                    } else {
                        -144.0
                    }
                })
                .collect();
            l.iter_mut().for_each(|v| *v = 0.0);
            Ok(json!({ "levels": db }))
        }
        "params" => {
            let p = &mut slot(chain, index()?)?.plugin;
            Ok(json!({"name": p.name(), "params": params_json(p.params()), "latency": p.latency()}))
        }
        "set" => {
            let i = index()?;
            let p = &mut slot(chain, i)?.plugin;
            let id = v["param"].as_u64().ok_or("param: a parameter id")? as u32;
            p.set_param(id, v["value"].as_f64().ok_or("value: a number")?);
            Ok(json!({"latency": latency(chain)}))
        }
        "bypass" => {
            let i = index()?;
            let on = v["on"].as_bool().ok_or("on: true or false")?;
            let s = place(chain, i)?;
            s.bypass = on;
            // (One that couldn't be started again passes the sound with no latency.)
            let lat = match s.restart.failed {
                Some(_) => 0,
                None => s.plugin.latency(),
            };
            if let Some(c) = chain.as_ref() {
                let _ = audio.send(AudioJob::Bypass(i, on, c.fades.make(lat)));
            }
            Ok(json!({"latency": latency(chain)}))
        }
        "load" => {
            let i = index()?;
            let bytes = idn_common::text::unbase64_r(v["state"].as_str().unwrap_or(""))
                .map_err(|e| format!("state: {e}"))?;
            slot(chain, i)?.plugin.load(&bytes)?;
            Ok(json!({"latency": latency(chain)}))
        }
        "state" => {
            let p = &mut slot(chain, index()?)?.plugin;
            Ok(json!({"state": idn_common::text::base64(p.save()?)}))
        }
        // Its own interface: in a window of the application's (`parent`) or its own.
        "editor" => {
            let parent = Parent::parse(v["parent"].as_str())?;
            let s = slot(chain, index()?)?;
            if s.window.is_none() {
                if !s.plugin.has_editor() {
                    return Err("this plugin has no window of its own".into());
                }
                let title = v["title"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| s.plugin.name());
                let (w, h) = s.plugin.editor_size().unwrap_or((640, 480));
                let win = HostWindow::open(parent, &title, w, h)?;
                let (w, h) = s.plugin.open_editor(&win)?;
                win.resize(w, h);
                s.window = Some(win);
            }
            let handle = s.window.as_ref().map_or(0, HostWindow::handle);
            Ok(json!({"open": true, "platform": window::PLATFORM, "window": handle}))
        }
        "editor_close" => {
            let s = slot(chain, index()?)?;
            if s.window.is_some() {
                s.plugin.close_editor();
                s.window = None;
            }
            Ok(json!({"open": false}))
        }
        other => Err(format!("no command {other:?}")),
    }
}

/// Lets go of a chain's plugins (their audio side already gone), and of what they had
/// registered in the run loop.
fn drop_chain(chain: &mut Option<Chain>, rl: &RunLoop) {
    if let Some(old) = chain.take() {
        drop_slots(old.plugins, rl);
    }
}

/// [`drop_chain`] for plugins in no chain (yet).
fn drop_slots(slots: Vec<Slot>, rl: &RunLoop) {
    let owners: Vec<u64> = slots.iter().map(|s| s.owner).collect();
    drop(slots);
    for o in owners {
        rl.remove_owner(o);
    }
}

fn params_json(ps: Vec<Param>) -> Value {
    Value::Array(
        ps.into_iter()
            .map(|p| json!({"id": p.id, "name": p.name, "min": p.min, "max": p.max, "default": p.default, "value": p.value, "text": p.text}))
            .collect(),
    )
}
