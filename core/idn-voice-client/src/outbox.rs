//! What the client sends besides pings, in order: the talk commands, the microphone's
//! packets between them, and the app's other commands. Nothing of a talk is lost to a
//! dead zone:
//!
//! - **Held while away**: while not connected the packets wait here, up to the
//!   configuration's `hold_mic_s` (30 s); past it the oldest waiting packet goes, counted.
//! - **Kept until confirmed**: a packet or command written into a link that then dies
//!   without a word (cellular) never arrived. So what was sent is kept until a `pong`
//!   confirms it: the server handles a connection's messages in order, so a `pong` means
//!   everything sent before its `ping` arrived. While anything is unconfirmed the session
//!   pings every second, so at most about a second is sent twice after a silent drop.
//! - **After a reconnect** the unconfirmed go back in front of the rest and the queue is
//!   put right for a server with no talk on ([`Outbox::normalize`]): each talk is started
//!   (again) before its first packet, once, with its own command. The same when the
//!   server ends a talk of ours while we are connected and its packets were still coming
//!   ("no sound" after a dead zone on QUIC, where the connection survives): the packets
//!   it dropped for want of a talk go again. Then everything goes in order, a backlog at
//!   [`Outbox::pace`] (4× real time; the server takes packets as they come and has no
//!   mark for late ones: listeners get a late burst, which their jitter buffers play in
//!   full and then catch up on).
//! - **Times, not packets**: its limits are times turned into packets of the talk's frame
//!   length ([`Outbox::set_frame_ms`]: 20 ms, or 10 ms in a low-latency mode).
//! - **Datagram sound** (a `datagram` talk on QUIC): each start sent carries a new number
//!   `n` ([`Outbox::start_json`]); its packets go here, on the stream, until the server's
//!   `talking on` with that `n` has come and nothing of the talk waits here
//!   ([`Outbox::datagram_slot`]), then as datagrams (session/state.rs), sent at once or dropped.
//!   Every packet of a start, on the stream or as a datagram, counts one in its `seq` (the
//!   server counts its stream packets the same way), so the server sees a datagram lost as
//!   a gap, and one late as late.
//! - **Which talk the server means**: its `talking` messages name no talk of the app's,
//!   so the talks started are numbered: a `talking on`, `busy` or refusal answers the
//!   oldest start sent and not yet answered; a `talking off` of the server's own (a time
//!   limit, taken, no sound) ends the talk it last confirmed. Only that talk's waiting
//!   packets go; a newer talk the app started meanwhile is untouched.
//! - **Commands are bounded too** ([`CmdLimits`]): one that waited past its kind's age
//!   (`hold_cmd_s`, `hold_message_s`, `hold_sos_s`: the link down that long) is dropped
//!   when it would go, not sent late (an hour-old `call` or `answer`); past `hold_cmds`
//!   waiting, the oldest goes, an SOS only when no other can. Joins and leaves are never
//!   dropped (the session puts its channels right after a reconnect). Each one dropped is
//!   kept for [`Outbox::take_dropped_cmds`]: the app is told with an `Error` event.

use crate::uplink::Ping;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

/// A backlog is sent this many times faster than real time.
const PACE_SPEED: u32 = 4;
/// Talk waiting up to which it goes at once (live talk), not paced, ms.
const LIVE_MS: u64 = 40;
/// Kept beyond `hold_mic_s`, seconds: the time a reconnect takes after the outage itself,
/// so that an outage as long as the hold loses nothing of the talk (without it the oldest
/// half second went while the link came back).
const HOLD_MARGIN_S: u64 = 5;
/// Talk waiting kept at least, whatever `hold_mic_s`, ms (a second of live talk).
const KEEP_AT_LEAST_MS: u64 = 1_000;
/// Sent talk kept unconfirmed at most, ms (a link stalled that long without dropping);
/// past it the oldest packet is let go (not counted as dropped: it was sent).
const UNCONFIRMED_MAX_MS: u64 = 30_000;
/// Talk commands remembered for starting their talk again.
const TALKS_KEPT: usize = 8;

/// A talk's number (the app's starts, counted from 1; 0: none).
pub(crate) type TalkId = u64;

/// One thing to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Item {
    /// A `talk` command: started (`on`) or ended, for talk `id`.
    Talk { id: TalkId, json: String, on: bool },
    /// A microphone message (a `1`, then the Opus packet) of talk `talk`, `ms` long (the
    /// frame length when it was queued: [`Outbox::push`] sets it).
    Sound {
        talk: TalkId,
        bytes: Vec<u8>,
        ms: u32,
    },
    /// Any other command of the app's (join, message, sos…).
    Cmd(Cmd),
}

/// What limits a waiting command: its `t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmdKind {
    Sos,
    Message,
    /// `join`, `leave`: never dropped.
    Channel,
    /// Any other (call, answer, hangup…).
    Other,
}

/// A command of the app's, as JSON, with when the app gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cmd {
    pub json: String,
    kind: CmdKind,
    /// Its `t` (for the app's `Error` when it is dropped).
    what: String,
    at: Instant,
}

impl Cmd {
    /// Command `json`, given now.
    pub fn new(json: String) -> Cmd {
        Cmd::at(json, Instant::now())
    }

    /// Command `json`, given at `at`.
    pub fn at(json: String, at: Instant) -> Cmd {
        let what = serde_json::from_str::<serde_json::Value>(&json)
            .ok()
            .and_then(|v| v["t"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let kind = match what.as_str() {
            "sos" => CmdKind::Sos,
            "message" => CmdKind::Message,
            "join" | "leave" => CmdKind::Channel,
            _ => CmdKind::Other,
        };
        Cmd {
            json,
            kind,
            what,
            at,
        }
    }

    /// Whether the limits may drop it.
    fn droppable(&self) -> bool {
        self.kind != CmdKind::Channel
    }
}

/// How long each kind of command may wait to be sent, and how many may wait (the
/// client's configuration: `hold_cmd_s`, `hold_message_s`, `hold_sos_s`, `hold_cmds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CmdLimits {
    pub cmd: Duration,
    pub message: Duration,
    pub sos: Duration,
    /// Droppable commands waiting at most.
    pub count: usize,
}

impl CmdLimits {
    /// The configuration's.
    pub fn of(c: &crate::Config) -> CmdLimits {
        CmdLimits {
            cmd: Duration::from_secs(c.hold_cmd_s),
            message: Duration::from_secs(c.hold_message_s),
            sos: Duration::from_secs(c.hold_sos_s),
            count: usize::try_from(c.hold_cmds).unwrap_or(usize::MAX).max(1),
        }
    }

    /// How long a command of `kind` may wait (none: for ever).
    fn age(&self, kind: CmdKind) -> Option<Duration> {
        match kind {
            CmdKind::Sos => Some(self.sos),
            CmdKind::Message => Some(self.message),
            CmdKind::Channel => None,
            CmdKind::Other => Some(self.cmd),
        }
    }
}

impl Default for CmdLimits {
    /// [`crate::Config::new`]'s.
    fn default() -> CmdLimits {
        CmdLimits::of(&crate::Config::new("-"))
    }
}

/// A command dropped by the limits, for the app's `Error` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DroppedCmd {
    /// Its `t`.
    pub what: String,
    pub why: String,
}

impl Item {
    /// A microphone message of talk `talk` (its length set when it is queued).
    pub fn sound(talk: TalkId, bytes: Vec<u8>) -> Item {
        Item::Sound { talk, bytes, ms: 0 }
    }

    fn is_sound(&self) -> bool {
        matches!(self, Item::Sound { .. })
    }

    /// A microphone message's length, ms (0: not one).
    fn ms(&self) -> u64 {
        match self {
            Item::Sound { ms, .. } => u64::from(*ms),
            _ => 0,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Outbox {
    queue: VecDeque<Item>,
    /// Sent, numbered, not yet confirmed.
    unconfirmed: VecDeque<(u64, Item)>,
    /// Each `ping` not yet answered, oldest first, with the count sent then.
    marks: VecDeque<(u64, Ping)>,
    /// The count sent at the last `ping` (answered or not).
    pinged_at: Option<u64>,
    sent: u64,
    /// Talk starts sent and not yet answered (`talking on`, `busy`, an error), oldest
    /// first; the talk the server has on (answered `talking on`).
    awaiting: VecDeque<TalkId>,
    server_talk: Option<TalkId>,
    /// The talk start sent last and its number `n` (none once its end went); whether the
    /// server's `talking on` with that `n` came; the number the next start sent gets
    /// (nonzero, wrapping); the packets of the start sent so far, the next one's `seq`.
    started: Option<(TalkId, u32)>,
    confirmed: bool,
    next_n: u32,
    up_seq: u32,
    /// Each talk's start command, the newest few.
    talks: VecDeque<(TalkId, String)>,
    next_talk: TalkId,
    /// Talk waiting kept at most, ms (`hold_mic_s`): a time, whatever the length of the
    /// packets held (a frame length changed with packets of the old one waiting);
    /// packets waiting and unconfirmed, and the time of those waiting, ms.
    max_ms: u64,
    /// A packet's length (ms), and the limits in packets of that length.
    frame_ms: u32,
    live: usize,
    unconfirmed_max: usize,
    waiting_sounds: usize,
    unconfirmed_sounds: usize,
    waiting_ms: u64,
    pub dropped: u64,
    /// The commands' limits, and the commands they dropped, not yet told.
    cmd_limits: CmdLimits,
    dropped_cmds: Vec<DroppedCmd>,
}

impl Outbox {
    /// The seconds of talk to hold for a configured `hold_mic_s`: a margin more for the
    /// reconnect (0 stays 0: nothing held).
    pub fn held_for(hold_mic_s: u64) -> u64 {
        match hold_mic_s {
            0 => 0,
            s => s.saturating_add(HOLD_MARGIN_S),
        }
    }

    /// Holding `hold_mic_s` of packets of `frame_ms`.
    pub fn new(hold_mic_s: u64, frame_ms: u32) -> Outbox {
        let mut o = Outbox {
            queue: VecDeque::new(),
            unconfirmed: VecDeque::new(),
            marks: VecDeque::new(),
            pinged_at: None,
            sent: 0,
            awaiting: VecDeque::new(),
            server_talk: None,
            started: None,
            confirmed: false,
            next_n: 1,
            up_seq: 0,
            talks: VecDeque::new(),
            next_talk: 0,
            max_ms: hold_mic_s.saturating_mul(1_000).max(KEEP_AT_LEAST_MS),
            frame_ms: 0,
            live: 0,
            unconfirmed_max: 0,
            waiting_sounds: 0,
            unconfirmed_sounds: 0,
            waiting_ms: 0,
            dropped: 0,
            cmd_limits: CmdLimits::default(),
            dropped_cmds: Vec::new(),
        };
        o.set_frame_ms(frame_ms);
        o
    }

    /// With these limits on commands (else [`CmdLimits::default`]).
    pub fn with_cmd_limits(mut self, limits: CmdLimits) -> Outbox {
        self.cmd_limits = limits;
        self
    }

    /// The microphone's packets are `ms` long from now on (`hello`'s `frame_ms`): the
    /// limits counted again in packets of that length (the hold is a time, kept as it is).
    pub fn set_frame_ms(&mut self, ms: u32) {
        let ms = ms.max(1);
        if ms == self.frame_ms {
            return;
        }
        self.frame_ms = ms;
        let packets = |t: u64| (t / u64::from(ms)).max(1) as usize;
        self.live = packets(LIVE_MS);
        self.unconfirmed_max = packets(UNCONFIRMED_MAX_MS);
    }

    /// One packet a pace while a backlog is sent ([`PACE_SPEED`] × real time).
    pub fn pace(&self) -> Duration {
        Duration::from_micros(u64::from(self.frame_ms) * 1_000 / u64::from(PACE_SPEED))
    }

    /// More waits than live talk: a backlog, sent at the pace.
    pub fn backlog(&self) -> bool {
        self.queue.len() > self.live
    }

    /// A new talk's number, its start command kept.
    pub fn new_talk(&mut self, json: &str) -> TalkId {
        self.next_talk += 1;
        self.talks.push_back((self.next_talk, json.to_owned()));
        while self.talks.len() > TALKS_KEPT {
            self.talks.pop_front();
        }
        self.next_talk
    }

    fn talk_json(&self, id: TalkId) -> Option<String> {
        self.talks
            .iter()
            .find(|(t, _)| *t == id)
            .map(|(_, j)| j.clone())
    }

    /// Packets held (waiting or unconfirmed).
    pub fn held(&self) -> usize {
        self.waiting_sounds + self.unconfirmed_sounds
    }

    /// Items to send.
    pub fn waiting(&self) -> usize {
        self.queue.len()
    }

    pub fn unconfirmed(&self) -> bool {
        !self.unconfirmed.is_empty()
    }

    /// Past the hold, the oldest waiting packets go, counted.
    fn trim(&mut self) {
        while self.waiting_ms > self.max_ms {
            let Some(k) = self.queue.iter().position(Item::is_sound) else {
                break;
            };
            if let Some(i) = self.queue.remove(k) {
                self.waiting_ms -= i.ms();
            }
            self.waiting_sounds -= 1;
            self.dropped += 1;
        }
    }

    /// Queued behind what waits (a command through [`Outbox::push_cmd`]); a microphone
    /// message is of the frame length now.
    pub fn push(&mut self, mut item: Item) {
        if let Item::Sound { ms, .. } = &mut item {
            *ms = self.frame_ms;
            self.waiting_sounds += 1;
            self.waiting_ms += u64::from(self.frame_ms);
        }
        self.queue.push_back(item);
        self.trim();
    }

    /// Command `c` queued behind what waits; past the count limit the oldest droppable
    /// command waiting goes (an SOS only when no other can), kept for
    /// [`Outbox::take_dropped_cmds`]. Whether one went.
    pub fn push_cmd(&mut self, c: Cmd) -> bool {
        self.queue.push_back(Item::Cmd(c));
        self.limit_cmd_count()
    }

    /// Past the count limit, the oldest droppable commands waiting go (SOS last).
    /// Whether any went.
    fn limit_cmd_count(&mut self) -> bool {
        let mut waiting = self
            .queue
            .iter()
            .filter(|i| matches!(i, Item::Cmd(c) if c.droppable()))
            .count();
        let mut any = false;
        while waiting > self.cmd_limits.count {
            let Some(k) = oldest_cmd(&self.queue, false).or_else(|| oldest_cmd(&self.queue, true))
            else {
                break;
            };
            if let Some(Item::Cmd(c)) = self.queue.remove(k) {
                let why = format!(
                    "not sent: more than {} commands were waiting (the oldest goes)",
                    self.cmd_limits.count
                );
                self.dropped_cmds.push(DroppedCmd { what: c.what, why });
            }
            waiting -= 1;
            any = true;
        }
        any
    }

    /// Commands waiting longer than their kind may (at `now`) taken out, not sent late,
    /// kept for [`Outbox::take_dropped_cmds`]. Called before what waits is sent. Whether
    /// any dropped command is still to be told (these, or ones the count limit dropped
    /// at a reconnect).
    pub fn expire_cmds(&mut self, now: Instant) -> bool {
        let limits = self.cmd_limits;
        let mut gone = Vec::new();
        self.queue.retain(|i| {
            let Item::Cmd(c) = i else {
                return true;
            };
            match limits.age(c.kind) {
                Some(max) if now.saturating_duration_since(c.at) > max => {
                    gone.push(DroppedCmd {
                        what: c.what.clone(),
                        why: format!(
                            "not sent: it waited more than {} s to go (the link was down)",
                            max.as_secs()
                        ),
                    });
                    false
                }
                _ => true,
            }
        });
        self.dropped_cmds.extend(gone);
        !self.dropped_cmds.is_empty()
    }

    /// The commands the limits dropped since the last call, oldest first.
    pub fn take_dropped_cmds(&mut self) -> Vec<DroppedCmd> {
        std::mem::take(&mut self.dropped_cmds)
    }

    /// Commands in front of everything waiting, in this order (the channels joined
    /// again on a fresh session, before a held talk starts again).
    pub fn push_front_cmds(&mut self, cmds: Vec<String>) {
        let now = Instant::now();
        for c in cmds.into_iter().rev() {
            self.queue.push_front(Item::Cmd(Cmd::at(c, now)));
        }
    }

    /// A talk start as it goes on the wire: its command with the number `n` the start
    /// gets when it goes ([`Outbox::sent`]), a new one each time a start is sent (again).
    pub fn start_json(&self, json: &str) -> String {
        match serde_json::from_str::<serde_json::Value>(json) {
            Ok(mut v) if v.is_object() => {
                v["n"] = serde_json::Value::from(self.next_n);
                v.to_string()
            }
            _ => json.to_owned(),
        }
    }

    /// The header of talk `talk`'s next packet as a datagram (its start's `n`, the
    /// packet's `seq`), when it may go as one: the server has the start sent last on,
    /// it is `talk`'s, and nothing of a talk waits here (a packet behind on the stream,
    /// or a start or end not yet gone). None: the stream.
    pub fn datagram_slot(&self, talk: TalkId) -> Option<(u32, u32)> {
        let (id, n) = self.started?;
        // (The counted tests first: the queues are scanned only when they can't say. Called
        // for every microphone packet, under the outbox's lock.)
        let clear =
            || self.waiting_sounds == 0 && self.queue.iter().all(|i| matches!(i, Item::Cmd(_)));
        // (A datagram never overtakes this talk's packets still on the stream: they're
        // confirmed first, so the server takes them in order.)
        (self.confirmed && id == talk && clear() && !self.sound_unconfirmed(talk))
            .then_some((n, self.up_seq))
    }

    /// Whether a packet of talk `talk` was sent on the stream and not yet confirmed.
    pub fn sound_unconfirmed(&self, talk: TalkId) -> bool {
        // (None unconfirmed, the usual case: no scan. Newest first: a talk's own packets
        // are the latest sent.)
        self.unconfirmed_sounds > 0
            && self
                .unconfirmed
                .iter()
                .rev()
                .any(|(_, i)| matches!(i, Item::Sound { talk: t, .. } if *t == talk))
    }

    /// Whether something went since the last `ping`: a new one would confirm it.
    pub fn needs_ping(&self) -> bool {
        self.pinged_at.is_none_or(|m| m < self.sent)
    }

    /// A packet went as a datagram (or was lost trying): its `seq` used.
    pub fn datagram_sent(&mut self) {
        self.up_seq = self.up_seq.wrapping_add(1);
    }

    /// A packet that couldn't be held at all (holding is off and the link is down).
    pub fn drop_one(&mut self) {
        self.dropped += 1;
    }

    /// The next to send (left in place until [`Outbox::sent`]).
    pub fn front(&self) -> Option<&Item> {
        self.queue.front()
    }

    /// The front one went into the connection.
    pub fn sent(&mut self) {
        let Some(i) = self.queue.pop_front() else {
            return;
        };
        match &i {
            Item::Sound { .. } => {
                self.waiting_sounds -= 1;
                self.waiting_ms -= i.ms();
                self.unconfirmed_sounds += 1;
                self.up_seq = self.up_seq.wrapping_add(1);
            }
            Item::Talk { id, on: true, .. } => {
                self.awaiting.push_back(*id);
                let n = self.next_n;
                self.next_n = match n.wrapping_add(1) {
                    0 => 1,
                    m => m,
                };
                self.started = Some((*id, n));
                self.confirmed = false;
                self.up_seq = 0;
            }
            Item::Talk { on: false, .. } => {
                self.started = None;
                self.confirmed = false;
            }
            Item::Cmd(_) => {}
        }
        self.sent += 1;
        self.unconfirmed.push_back((self.sent, i));
        // A link stalled for long: the oldest sent packet is let go (it was sent).
        while self.unconfirmed_sounds > self.unconfirmed_max {
            let Some(k) = self.unconfirmed.iter().position(|(_, i)| i.is_sound()) else {
                break;
            };
            self.unconfirmed.remove(k);
            self.unconfirmed_sounds -= 1;
        }
    }

    /// `ping` goes now.
    pub fn ping(&mut self, ping: Ping) {
        self.marks.push_back((self.sent, ping));
        self.pinged_at = Some(self.sent);
    }

    /// The oldest `ping` not yet answered.
    pub fn oldest_ping(&self) -> Option<Ping> {
        self.marks.front().map(|(_, ping)| *ping)
    }

    /// Its `pong` came: what was sent before that `ping` arrived. That ping;
    /// `None` for a `pong` of no ping of ours.
    pub fn pong(&mut self) -> Option<Ping> {
        let (m, ping) = self.marks.pop_front()?;
        while self.unconfirmed.front().is_some_and(|(n, _)| *n <= m) {
            if let Some((_, i)) = self.unconfirmed.pop_front()
                && i.is_sound()
            {
                self.unconfirmed_sounds -= 1;
            }
        }
        Some(ping)
    }

    /// `talking on` with the start's number `n`: the oldest start sent is the server's
    /// talk now; if it is the start sent last, its packets may go as datagrams.
    pub fn talking_on(&mut self, n: Option<u32>) {
        self.server_talk = self.awaiting.pop_front().or(self.server_talk);
        self.confirmed = n.is_some() && self.started.map(|(_, s)| s) == n;
    }

    /// The talk ended by the app's own doing (released, replaced).
    pub fn released(&mut self) {
        self.server_talk = None;
        self.confirmed = false;
    }

    /// A start refused (`busy`, an error): which talk.
    pub fn refused(&mut self) -> Option<TalkId> {
        self.awaiting.pop_front()
    }

    /// The server ended its talk for a reason of its own: which talk (none if none was
    /// on: an end of an older one, e.g. "link lost" for the connection before).
    pub fn server_ended(&mut self) -> Option<TalkId> {
        self.confirmed = false;
        self.server_talk.take()
    }

    /// Unconfirmed talk items and packets back in front (`all`: commands too).
    fn take_back(&mut self, all: bool) {
        let mut keep = VecDeque::new();
        let mut back = Vec::new();
        for (n, i) in self.unconfirmed.drain(..) {
            if all || !matches!(i, Item::Cmd(_)) {
                back.push(i);
            } else {
                keep.push_back((n, i));
            }
        }
        self.unconfirmed = keep;
        for i in back.into_iter().rev() {
            if i.is_sound() {
                self.unconfirmed_sounds -= 1;
                self.waiting_sounds += 1;
                self.waiting_ms += i.ms();
            }
            self.queue.push_front(i);
        }
    }

    /// The queue put right for a server with no talk of ours on: a talk started before
    /// its first packet (again, with its own command; once), an end with nothing on
    /// dropped, a start ended before any packet dropped with its end. `held`: the talk
    /// the app holds, started at the end if nothing before did (its packets come later).
    pub fn normalize(&mut self, held: Option<TalkId>) {
        let mut cur: Option<TalkId> = None;
        let mut out: VecDeque<Item> = VecDeque::new();
        for i in std::mem::take(&mut self.queue) {
            match i {
                Item::Talk { id, on: true, .. } if cur == Some(id) => {}
                Item::Talk { id, on: true, .. } => {
                    cur = Some(id);
                    out.push_back(i);
                }
                Item::Talk { on: false, .. } if cur.is_none() => {}
                Item::Talk { on: false, .. } => {
                    // A start with nothing after it: neither goes.
                    if matches!(out.back(), Some(Item::Talk { on: true, .. })) {
                        out.pop_back();
                    } else {
                        out.push_back(i);
                    }
                    cur = None;
                }
                Item::Sound { talk, .. } => {
                    if cur != Some(talk) {
                        match self.talk_json(talk) {
                            Some(json) => out.push_back(Item::Talk {
                                id: talk,
                                json,
                                on: true,
                            }),
                            None => {
                                // (A talk too old to start again: its packets go.)
                                self.waiting_sounds -= 1;
                                self.waiting_ms -= i.ms();
                                self.dropped += 1;
                                continue;
                            }
                        }
                        cur = Some(talk);
                    }
                    out.push_back(i);
                }
                Item::Cmd(_) => out.push_back(i),
            }
        }
        if let Some(h) = held
            && cur != Some(h)
            && let Some(json) = self.talk_json(h)
        {
            out.push_back(Item::Talk {
                id: h,
                json,
                on: true,
            });
        }
        self.queue = out;
    }

    /// The connection is gone: everything unconfirmed goes again, in front, and the
    /// queue is put right (the server ended our talk).
    pub fn requeue(&mut self, held: Option<TalkId>) {
        self.marks.clear();
        self.pinged_at = None;
        self.awaiting.clear();
        self.server_talk = None;
        self.started = None;
        self.confirmed = false;
        self.take_back(true);
        self.normalize(held);
        self.trim();
        // (Commands sent and not confirmed are back among those waiting.)
        self.limit_cmd_count();
    }

    /// The server ended talk `t` while connected ("no sound", "link lost"): its packets
    /// it dropped go again after a new start, and a talk the app still holds (`held`) is
    /// started again even with none waiting (a move between connections ends it at the
    /// server between two packets). False when neither: the talk is over then.
    pub fn interrupted(&mut self, t: TalkId, held: Option<TalkId>) -> bool {
        // (Commands stay: they arrived, and their pongs will say so.)
        self.take_back(false);
        let pending = self
            .queue
            .iter()
            .any(|i| matches!(i, Item::Sound { talk, .. } if *talk == t));
        self.normalize(held);
        pending || held == Some(t)
    }

    /// Talk `t` ended for good (refused, taken, its time limit): what waits of it goes,
    /// counted; what was sent of it is let go.
    pub fn end_talk(&mut self, t: TalkId) {
        let mine = |i: &Item| match i {
            Item::Talk { id, .. } => *id == t,
            Item::Sound { talk, .. } => *talk == t,
            Item::Cmd(_) => false,
        };
        self.queue.retain(|i| !mine(i));
        let sounds_now = self.queue.iter().filter(|i| i.is_sound()).count();
        self.dropped += (self.waiting_sounds - sounds_now) as u64;
        self.waiting_sounds = sounds_now;
        self.waiting_ms = self.queue.iter().map(Item::ms).sum();
        self.unconfirmed.retain(|(_, i)| !mine(i));
        self.unconfirmed_sounds = self
            .unconfirmed
            .iter()
            .filter(|(_, i)| i.is_sound())
            .count();
        self.awaiting.retain(|a| *a != t);
        if self.server_talk == Some(t) {
            self.server_talk = None;
        }
        if self.started.is_some_and(|(id, _)| id == t) {
            self.started = None;
            self.confirmed = false;
        }
    }

    /// Takes the waiting commands `which` picks out of the queue (in their order).
    pub fn take_cmds(&mut self, which: impl Fn(&str) -> bool) -> Vec<String> {
        let mut taken = Vec::new();
        self.queue.retain(|i| match i {
            Item::Cmd(c) if which(&c.json) => {
                taken.push(c.json.clone());
                false
            }
            _ => true,
        });
        taken
    }

    /// Whether this command waits to be sent.
    pub fn queued_cmd(&self, json: &str) -> bool {
        self.queue
            .iter()
            .any(|i| matches!(i, Item::Cmd(c) if c.json == json))
    }
}

/// Where the oldest droppable command waiting is: an SOS (`sos`) or one of the others.
fn oldest_cmd(queue: &VecDeque<Item>, sos: bool) -> Option<usize> {
    queue
        .iter()
        .position(|i| matches!(i, Item::Cmd(c) if c.droppable() && (c.kind == CmdKind::Sos) == sos))
}

#[cfg(test)]
mod tests;
