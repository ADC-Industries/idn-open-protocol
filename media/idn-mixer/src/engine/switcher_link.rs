//! The desk and switchers: their inputs as the desk's, and the desk's feeds to them
//! (§M.22).

use super::*;
use idn_audio::timed_desk::Unnumbered;

/// The name of the host's feed `name` among the sources the desk plays, apart from the
/// transmitters' (and as the problems name it).
pub(super) fn feed_key(name: &str) -> String {
    format!("feed {name}")
}

/// The host's feed `name` of which nothing has come yet.
fn new_feed(name: &str) -> HostFeed {
    (feed_key(name).into(), Vec::new().into(), FeedRoom::Desk)
}

impl Console {
    /// Brings switcher output `name` (its full source name) onto two free desk inputs, or
    /// takes it off them (it stays off until brought in again).
    pub fn switcher_input(&self, name: &str, on: bool) -> Result<(), String> {
        use crate::switchers::{Known, free_pair, routes_for};
        file_known(&self.shared, SWITCHERS_FILE)?;
        let rx = self
            .shared
            .receiver
            .lock_ok()
            .clone()
            .ok_or("no IDN Node: no routing")?;
        // (Its turn, from the copy to the write: see `switchers_turn`.)
        let _turn = self.shared.switchers_turn.lock_ok();
        let mut saved = self.shared.switchers.lock_ok().clone();
        let cur = saved.outputs.get(name).and_then(|k| k.inputs);
        if on && cur.is_none() {
            let taken: Vec<u16> = saved
                .outputs
                .values()
                .filter_map(|k| k.inputs)
                .flatten()
                .collect();
            let pair =
                free_pair(&rx.routes(), rx.channels(), &taken).ok_or("no two desk inputs free")?;
            send_routes(&self.shared, &routes_for(rx.name(), name, pair, true))?;
            let k = saved.outputs.entry(name.to_owned()).or_insert(Known {
                inputs: None,
                seen: unix_now(),
                confirmed: false,
                takes_feed: false,
            });
            k.inputs = Some(pair);
            k.confirmed = false;
        } else if !on {
            if let Some(pair) = cur {
                send_routes(&self.shared, &routes_for(rx.name(), name, pair, false))?;
            }
            let k = saved.outputs.entry(name.to_owned()).or_insert(Known {
                inputs: None,
                seen: unix_now(),
                confirmed: false,
                takes_feed: false,
            });
            k.inputs = None;
            k.confirmed = false;
        }
        {
            // (The channels parked meanwhile are noted there, not in this copy.)
            let mut now = self.shared.switchers.lock_ok();
            saved.parked = std::mem::take(&mut now.parked);
            *now = saved;
        }
        save_switchers(&self.shared);
        self.changed();
        Ok(())
    }

    /// A switcher output's sound from a desk bus (§M.18): `main`, `aux:N`, `group:N`,
    /// `matrix:N`, or `None` (back to the switcher's own). The bus goes on two free desk
    /// outputs (from the top) if the output patch has it on none; the switcher routes
    /// those to the output itself.
    pub fn switcher_feed(&self, name: &str, bus: Option<&str>) -> Result<(), String> {
        file_known(&self.shared, SWITCHERS_FILE)?;
        if let Some(bus) = bus {
            let j =
                crate::switchers::bus_pair(bus).ok_or("bus: main, aux:N, group:N or matrix:N")?;
            if feed_outputs(&self.settings(), bus).is_none() {
                let s = self.settings();
                let free: Vec<usize> = (0..s.outputs.len())
                    .rev()
                    .filter(|&o| s.outputs[o].is_empty())
                    .take(2)
                    .collect();
                let [r, l] = free[..] else {
                    return Err("no two free desk outputs for it (Routing → Output patch)".into());
                };
                self.patch_output(l + 1, &format!("bus:{j}"))?;
                self.patch_output(r + 1, &format!("bus:{}", j + 1))?;
            }
        }
        // (Its turn: the watcher's copy, written back meanwhile, lost it.)
        let _turn = self.shared.switchers_turn.lock_ok();
        {
            let mut sw = self.shared.switchers.lock_ok();
            match bus {
                Some(b) => sw.feeds.insert(name.to_owned(), b.to_owned()),
                None => sw.feeds.remove(name),
            };
        }
        save_switchers(&self.shared);
        send_feeds(&self.shared);
        self.changed();
        Ok(())
    }

    /// Switchers' outputs as desk inputs by themselves (§M.17): on or off (those already
    /// in stay).
    pub fn switcher_inputs(&self, on: bool) {
        let _turn = self.shared.switchers_turn.lock_ok();
        self.shared.switchers.lock_ok().on = on;
        save_switchers(&self.shared);
        self.changed();
    }

    /// The user said whether channels `ns` (from 1) are on the desk: one the desk had parked
    /// for a switcher's output is the user's from now on, and a route no longer brings it on.
    pub(super) fn placed_by_hand(&self, ns: &[usize]) {
        let s = self.shared.said.settings();
        // (A linked pair's second is its first's.)
        let theirs = |i: usize| {
            ns.iter()
                .filter(|&&n| (1..=s.channels.len()).contains(&n))
                .any(|&n| i == n - 1 || i == s.lead_of(n - 1))
        };
        let changed = {
            let mut switchers = self.shared.switchers.lock_ok();
            let before = switchers.parked.len();
            switchers.parked.retain(|&i, _| !theirs(i));
            switchers.parked.len() != before
        };
        if changed {
            save_switchers(&self.shared);
        }
    }

    /// Feeds audio this process holds straight into the desk's inputs, with no network hop
    /// and no routing matrix — program sound as a mixer channel, say. `name` identifies the
    /// feed (reuse the same name for the same source, so what was learned of it carries
    /// over); `channels` is one `Vec` of samples per channel; they land on desk
    /// inputs from `first` (1-based, as a channel's `source` patch counts). Call it per
    /// block at the desk's rate. It plays by its count of samples, as late as its blocks are
    /// found to come, or with the room given to it ([`feed_room`](Self::feed_room)). A
    /// channel plays a fed input when its `source` points at that desk input and the
    /// channel is shown (without a Node every channel is shown by default).
    pub fn feed(
        &self,
        name: &str,
        first: usize,
        sample_rate: u32,
        channels: &[Vec<f32>],
    ) -> Result<(), String> {
        if first == 0 {
            return Err("desk inputs are 1-based".into());
        }
        if channels.is_empty() {
            return Ok(());
        }
        let last = first - 1 + channels.len();
        let inputs = self.shared.said.io().0;
        if last > inputs {
            return Err(format!(
                "the desk has {inputs} inputs; this feed reaches {last}"
            ));
        }
        // (The feed's name and its map made only when new or changed: nothing allocated
        // per block. Both taken out, and pushed with the feeds let go: the state's reader
        // and the other feeds waited for the whole push.)
        let (key, map, room) = {
            let mut feeds = self.shared.feeds.lock_ok();
            let f = match feeds.get_mut(name) {
                Some(f) => f,
                None => feeds
                    .entry(name.to_owned())
                    .or_insert_with(|| new_feed(name)),
            };
            let at = (first - 1) as u16;
            if f.1.len() != channels.len() || f.1.first().is_some_and(|m| m.1 != at) {
                f.1 = (0..channels.len())
                    .map(|i| (i, (first - 1 + i) as u16))
                    .collect();
            }
            f.clone()
        };
        // A host gives its sound no numbers and no stamps: its samples are counted.
        let block = Unnumbered {
            rate: sample_rate,
            stamp: None,
            room,
        };
        // (Its latency is the desk's own matter, none of the site's: no floor.)
        self.shared
            .card_engine
            .unnumbered_arrived(&key, block, channels, &map, Some(0));
        Ok(())
    }

    /// How much room feed `name` ([`feed`](Self::feed)) has for blocks that come late: as the
    /// desk waits for its network sources (`net_wait`; so until this is called), never less
    /// than a figure, or exactly a figure with nothing learned. In milliseconds, 0 to 1000;
    /// more counts as 1000. With [`FeedRoom::AtLeast`] what was learned may still add to it, as
    /// far as `net_wait` lets it. A program that knows how long its own threads may be held up
    /// says so here: what is learned falls again on a quiet machine, and the next late block
    /// then loses sound.
    ///
    /// The feed is played that much later than its blocks come. Call it before the first
    /// block, or at any time: it counts from the feed's next block on, with one short
    /// cross-fade (or, where the room becomes only a little larger, by playing slightly slower
    /// for a moment); a room made smaller again within a few seconds of the last time is gone to
    /// gradually. It is forgotten with [`feed_stop`](Self::feed_stop).
    pub fn feed_room(&self, name: &str, room: FeedRoom) {
        let room = room.within();
        let before = {
            let mut feeds = self.shared.feeds.lock_ok();
            let feed = feeds
                .entry(name.to_owned())
                .or_insert_with(|| new_feed(name));
            std::mem::replace(&mut feed.2, room)
        };
        if before != room {
            self.changed();
        }
    }

    /// Drops a feed added with [`feed`](Self::feed), so what plays it is freed.
    pub fn feed_stop(&self, name: &str) {
        self.shared.feeds.lock_ok().remove(name);
        self.shared.card_engine.net_gone(&feed_key(name));
    }
}
