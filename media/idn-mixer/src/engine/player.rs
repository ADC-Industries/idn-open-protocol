//! The track player on the desk (§M.32): a set list of tracks from the desk's tracks
//! folder played onto the channels the player patch gives each stem role, in place of
//! their inputs; its commands, its state, and its part of the clock's block.

use super::*;
use crate::player::track::Cache;
use crate::player::{Player, PlayerConfig, PlayerEvent, PlayerFeed, Route};

#[cfg(test)]
mod tests;

/// Refused to a soundcheck while the player is loaded.
pub(super) const BUSY_PLAYER: &str =
    "the track player is loaded (player_load with no tracks unloads it)";
/// Refused to the player while a soundcheck is loaded.
const BUSY_SOUNDCHECK: &str = "a soundcheck is loaded (soundcheck with no name ends it)";

/// The player's commands.
const COMMANDS: [&str; 9] = [
    "player_load",
    "player_play",
    "player_pause",
    "player_stop",
    "player_next",
    "player_jump",
    "player_loop",
    "player_count_in",
    "player_patch",
];

/// Whether `cmd` is one of them.
pub(super) fn is_player_command(cmd: &str) -> bool {
    COMMANDS.contains(&cmd)
}

/// The player's commands that run while the desk is locked: all but its patch (they
/// change no setting of the desk's; a service is played through a locked desk).
pub(super) fn works_locked(cmd: &str) -> bool {
    cmd != "player_patch" && is_player_command(cmd)
}

/// How much of the tracks converted to the desk's rate is kept, GB, when
/// `IDN_MIXER_PLAYER_CACHE_GB` doesn't say.
const CACHE_GB: u64 = 20;

/// The most kept of the tracks converted to the desk's rate, bytes. (A number that can't
/// be read is said, and the default taken: the player plays all the same.)
fn cache_max() -> u64 {
    const NAME: &str = "IDN_MIXER_PLAYER_CACHE_GB";
    let gb = idn_common::switches::value(NAME).and_then(|v| {
        let n = v.trim().parse().ok();
        if n.is_none() {
            idn_open_protocol::log::log(&format!("mixer: {NAME}: a whole number, not {v:?}"));
        }
        n
    });
    gb.unwrap_or(CACHE_GB).saturating_mul(1_000_000_000)
}

impl Console {
    /// Where the player's tracks are (§M.32): the configured folder, else `tracks` in the
    /// desk's state folder, else in the desk program's own folder.
    pub fn tracks_dir(&self) -> PathBuf {
        let c = &self.shared.cfg;
        c.tracks
            .clone()
            .unwrap_or_else(|| self.state_or_program_dir().join("tracks"))
    }

    fn state_or_program_dir(&self) -> PathBuf {
        self.shared
            .cfg
            .state_dir
            .clone()
            .unwrap_or_else(|| idn_common::paths::program_dir("mixer"))
    }

    /// The desk's rate, for the player.
    fn player_rate(&self) -> u32 {
        self.shared.rate
    }

    /// The tracks in the tracks folder, by folder name: each with its name, length, tempo,
    /// stems and sections (or why it can't be played).
    pub fn tracks(&self) -> Vec<Value> {
        crate::player::tracks(&self.tracks_dir(), self.player_rate())
    }

    /// Loads set list `tracks` (folders in the tracks folder) into the player, cued at the
    /// first track's start; an empty list unloads it (the channels take their inputs
    /// again). Refused while a soundcheck is loaded.
    pub fn player_load(&self, tracks: &[String]) -> Result<(), String> {
        let sh = &self.shared;
        if tracks.is_empty() {
            let old = {
                let mut slot = sh.player.lock_ok();
                beside::player(sh, None);
                slot.take()
            };
            drop(old);
            self.bump();
            return Ok(());
        }
        if sh.soundcheck.lock_ok().is_some() {
            return Err(BUSY_SOUNDCHECK.into());
        }
        let events = sh.events.clone();
        let p = Player::open(
            PlayerConfig {
                root: self.tracks_dir(),
                tracks: tracks.to_vec(),
                rate: self.player_rate(),
                block: sh.said.block(),
                cache: Cache {
                    dir: self.state_or_program_dir().join("player-cache"),
                    max: cache_max(),
                },
            },
            Box::new(move |e: PlayerEvent| {
                events.put(idn_web::problems::event(e.name, e.level, &e.text, e.fields));
            }),
        )?;
        p.set_routes(p.routes_for(&self.player_patch_now()));
        // The one before let go outside the lock: its drop joins its threads.
        let old = {
            let mut slot = sh.player.lock_ok();
            beside::player(sh, Some(&p));
            slot.replace(Arc::new(p))
        };
        drop(old);
        self.bump();
        Ok(())
    }

    /// The loaded player (a copy: its slot let go at once).
    fn player(&self) -> Option<Arc<Player>> {
        self.shared.player.lock_ok().clone()
    }

    /// The player patch now.
    fn player_patch_now(&self) -> std::collections::BTreeMap<String, usize> {
        self.shared.said.settings().player_patch.clone()
    }

    /// Runs `f` on the loaded player, the state moved on after.
    fn with_player(&self, f: impl FnOnce(&Player) -> Result<(), String>) -> Result<(), String> {
        let p = self.player().ok_or("no tracks loaded (player_load)")?;
        let r = f(&p);
        self.bump();
        r
    }

    /// Plays: from where it is, or from `track` (its folder or name, at its start) and/or
    /// `section`.
    pub fn player_play(&self, track: Option<&str>, section: Option<&str>) -> Result<(), String> {
        self.with_player(|p| p.play(track, section))
    }

    pub fn player_pause(&self) -> Result<(), String> {
        self.with_player(Player::pause)
    }

    /// Stops with a fade of `fade_s` (absent: 0.05 s), back to the track's start.
    pub fn player_stop(&self, fade_s: Option<f64>) -> Result<(), String> {
        self.with_player(|p| p.stop(fade_s))
    }

    /// The set list's next track: at once with no gap while playing, else cued.
    pub fn player_next(&self) -> Result<(), String> {
        self.with_player(Player::next)
    }

    /// To `section`: at the end of the bar, or at once with `now`.
    pub fn player_jump(&self, section: &str, now: bool) -> Result<(), String> {
        self.with_player(|p| p.jump(section, now))
    }

    /// Loops the section playing (or `section`) until `on` is false.
    pub fn player_loop(&self, section: Option<&str>, on: bool) -> Result<(), String> {
        self.with_player(|p| p.set_loop(section, on))
    }

    /// A count-in of `bars` bars clicked by the desk, then play.
    pub fn player_count_in(&self, bars: u32) -> Result<(), String> {
        self.with_player(|p| p.count_in(bars))
    }

    /// The player patch: stem role `role` onto channel `channel` (from 1; a stereo role on
    /// a linked pair's first channel), or off it (`None`). Kept with the desk.
    pub fn player_patch(&self, role: &str, channel: Option<usize>) -> Result<(), String> {
        let role = crate::player::track::role_key(role);
        if role.is_empty() || role.chars().count() > 64 || role.chars().any(char::is_control) {
            return Err("role: a stem's role (1 to 64 characters)".into());
        }
        self.edit(false, |s| {
            match channel {
                Some(c) if (1..=s.channels.len()).contains(&c) => {
                    s.player_patch.insert(role.clone(), c);
                }
                Some(_) => return Err(format!("channel: 1 to {}", s.channels.len())),
                None => {
                    s.player_patch.remove(&role);
                }
            }
            Ok(())
        })?;
        if let Some(p) = self.player() {
            p.set_routes(p.routes_for(&self.player_patch_now()));
        }
        Ok(())
    }

    /// The player's state (null while nothing is loaded): the set list, where it is, the
    /// patch and the roles it leaves unpatched.
    pub fn player_state(&self) -> Value {
        let Some(p) = self.player() else {
            return Value::Null;
        };
        let patch = self.player_patch_now();
        let mut v = p.status();
        v["unpatched"] = json!(
            p.roles()
                .names()
                .iter()
                .filter(|r| !patch.contains_key(*r))
                .collect::<Vec<_>>()
        );
        v
    }

    /// The push channel's `player` topic: where it is, while it plays (null otherwise:
    /// nothing sent).
    pub(super) fn player_topic_for(&self, who: &idn_web::Who) -> Value {
        if scoped::limited(who) {
            return Value::Null;
        }
        match self.player() {
            Some(p) => {
                let v = p.position();
                if v["playing"] == true { v } else { Value::Null }
            }
            None => Value::Null,
        }
    }

    /// A player command by name and JSON body.
    pub(super) fn player_command(&self, cmd: &str, v: &Value) -> Result<(), String> {
        let text = |k: &str| v[k].as_str().filter(|t| !t.is_empty());
        match cmd {
            "player_load" => {
                let list: Vec<String> = v["tracks"]
                    .as_array()
                    .ok_or("tracks: the set list, track folders in order")?
                    .iter()
                    .map(|t| t.as_str().map(str::to_owned))
                    .collect::<Option<_>>()
                    .ok_or("tracks: folder names")?;
                self.player_load(&list)
            }
            "player_play" => self.player_play(text("track"), text("section")),
            "player_pause" => self.player_pause(),
            "player_stop" => self.player_stop(v["fade_s"].as_f64()),
            "player_next" => self.player_next(),
            "player_jump" => self.player_jump(
                text("section").ok_or("section: the section's name")?,
                v["now"].as_bool().unwrap_or(false),
            ),
            "player_loop" => self.player_loop(text("section"), v["on"].as_bool().unwrap_or(true)),
            "player_count_in" => {
                let bars = v["bars"]
                    .as_u64()
                    .and_then(|b| u32::try_from(b).ok())
                    .ok_or("bars: the count-in's bars")?;
                self.player_count_in(bars)
            }
            "player_patch" => self.player_patch(
                v["role"].as_str().unwrap_or(""),
                match &v["channel"] {
                    Value::Null => None,
                    c => Some(c.as_u64().ok_or("channel: from 1, or null")? as usize),
                },
            ),
            other => Err(format!("{other}: not a player command")),
        }
    }
}

/// The clock's part (§M.32): each block, the player's lanes onto the inputs of the
/// channels it is patched to (silence while it doesn't play), and which channels are for
/// the musicians' ears only (kept out of a recording). Its lists are made once, with room
/// for every channel: nothing is allocated on the clock.
pub(super) struct ClockFeed {
    /// Each channel's desk input, and its pair's second's when it is a linked pair's first.
    inputs: Vec<(Option<usize>, Option<usize>)>,
    quiet: Vec<bool>,
}

/// Channels the clock's lists have room for.
const MAX_CHANNELS: usize = 256;

impl ClockFeed {
    pub(super) fn new() -> ClockFeed {
        ClockFeed {
            inputs: Vec::with_capacity(MAX_CHANNELS),
            quiet: Vec::with_capacity(MAX_CHANNELS),
        }
    }

    /// The desk's channels as they are now, for the blocks from here on. Called where the
    /// clock holds the desk anyway, as each block ends (and once before its first): the
    /// player's part took the desk a time more each block for it. `inputs`: the desk's.
    pub(super) fn look(&mut self, d: &Desk, inputs: usize) {
        let s = d.settings();
        let n = s.channels.len().min(MAX_CHANNELS);
        self.inputs.clear();
        self.quiet.clear();
        let input_of = |i: usize| {
            let c = &s.channels[i];
            let k = if d.uses_b(i) {
                c.input_b
            } else {
                c.source.unwrap_or(i + 1)
            };
            k.checked_sub(1).filter(|&k| k < inputs)
        };
        for i in 0..n {
            let c = &s.channels[i];
            self.quiet.push(s.channels[s.lead_of(i)].iem_only);
            let pair = (c.link && i % 2 == 0 && i + 1 < n).then(|| input_of(i + 1));
            self.inputs.push((input_of(i), pair.flatten()));
        }
    }

    /// The channels for the ears only, by channel (from 0), as last looked at.
    pub(super) fn quiet(&self) -> &[bool] {
        &self.quiet
    }

    /// This block: the player's (`p`) put on `planar` (the desk inputs), on the channels as
    /// last looked at.
    pub(super) fn run(&self, p: &mut PlayerFeed, planar: &mut [Vec<f32>]) {
        let ins = &self.inputs;
        p.tick(|routes, lanes| place(routes, lanes, ins, planar));
    }
}

/// The player's lanes onto the routes' inputs: each first silenced (the player plays in
/// place of them), then each role added: mono onto a pair's both sides, stereo onto its
/// two, stereo onto a single channel as their mean.
fn place(
    routes: &[Route],
    lanes: Option<&[Vec<f32>]>,
    ins: &[(Option<usize>, Option<usize>)],
    planar: &mut [Vec<f32>],
) {
    for r in routes {
        if let Some(&(a, b)) = ins.get(r.channel) {
            for k in [a, b].into_iter().flatten() {
                if let Some(p) = planar.get_mut(k) {
                    p.fill(0.0);
                }
            }
        }
    }
    let Some(lanes) = lanes else {
        return;
    };
    let mut add = |k: Option<usize>, from: &[f32], gain: f32| {
        if let Some(p) = k.and_then(|k| planar.get_mut(k)) {
            for (o, v) in p.iter_mut().zip(from) {
                *o += v * gain;
            }
        }
    };
    for r in routes {
        let (Some((first, count)), Some(&(a, b))) = (r.lanes, ins.get(r.channel)) else {
            continue;
        };
        let (Some(l), r_lane) = (lanes.get(first), lanes.get(first + 1)) else {
            continue;
        };
        match (count, b, r_lane) {
            (2, Some(b), Some(rl)) => {
                add(a, l, 1.0);
                add(Some(b), rl, 1.0);
            }
            (2, None, Some(rl)) => {
                add(a, l, 0.5);
                add(a, rl, 0.5);
            }
            (_, b, _) => {
                add(a, l, 1.0);
                add(b, l, 1.0);
            }
        }
    }
}
