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

use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

/// A backlog is sent this many times faster than real time.
const PACE_SPEED: u32 = 4;
/// Talk waiting up to which it goes at once (live talk), not paced, ms.
const LIVE_MS: u64 = 40;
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
    /// Each `ping` not yet answered, oldest first: the count sent then, when it went and
    /// the bytes written up to it (for how long its answer may take, session's `drive`).
    marks: VecDeque<(u64, Instant, u64)>,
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
    /// packets held (a frame length changed with packets of the old one waiting; bug run
    /// 2026-12); packets waiting and unconfirmed, and the time of those waiting, ms.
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
        let clear = || {
            self.waiting_sounds == 0 && self.queue.iter().all(|i| matches!(i, Item::Cmd(_)))
        };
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

    /// A `ping` goes now (`at`), `bytes` written up to it.
    pub fn ping(&mut self, at: Instant, bytes: u64) {
        self.marks.push_back((self.sent, at, bytes));
        self.pinged_at = Some(self.sent);
    }

    /// The oldest `ping` not yet answered: when it went, and the bytes written up to it.
    pub fn oldest_ping(&self) -> Option<(Instant, u64)> {
        self.marks.front().map(|(_, at, bytes)| (*at, *bytes))
    }

    /// Its `pong` came: what was sent before that `ping` arrived. That ping's time and
    /// bytes; `None` for a `pong` of no ping of ours.
    pub fn pong(&mut self) -> Option<(Instant, u64)> {
        let (m, at, bytes) = self.marks.pop_front()?;
        while self.unconfirmed.front().is_some_and(|(n, _)| *n <= m) {
            if let Some((_, i)) = self.unconfirmed.pop_front()
                && i.is_sound()
            {
                self.unconfirmed_sounds -= 1;
            }
        }
        Some((at, bytes))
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
    queue.iter().position(|i| {
        matches!(i, Item::Cmd(c) if c.droppable() && (c.kind == CmdKind::Sos) == sos)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: &str = r#"{"t":"talk","on":true,"channel":3}"#;
    const ON7: &str = r#"{"t":"talk","on":true,"channel":7}"#;
    const OFF: &str = r#"{"t":"talk","on":false}"#;

    fn on(o: &mut Outbox, json: &str) -> TalkId {
        let id = o.new_talk(json);
        o.push(Item::Talk {
            id,
            json: json.into(),
            on: true,
        });
        id
    }

    fn off(id: TalkId) -> Item {
        Item::Talk {
            id,
            json: OFF.into(),
            on: false,
        }
    }

    /// A 20 ms packet (as queued in a 20 ms outbox; [`Outbox::push`] sets its length).
    fn snd(talk: TalkId, n: u8) -> Item {
        Item::Sound {
            talk,
            bytes: vec![1, n],
            ms: 20,
        }
    }

    /// Sends everything waiting: what went, in order (talks as "on N"/"off", packets as
    /// their byte, commands as "cmd").
    fn send_all(o: &mut Outbox) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(i) = o.front().cloned() {
            o.sent();
            out.push(match i {
                Item::Talk { id, on: true, .. } => format!("on {id}"),
                Item::Talk { on: false, .. } => "off".into(),
                Item::Sound { bytes, .. } => bytes[1].to_string(),
                Item::Cmd(_) => "cmd".into(),
            });
        }
        out
    }

    #[test]
    fn what_a_pong_confirms_is_let_go_and_the_rest_is_sent_again_after_a_drop() {
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        o.push(snd(t, 1));
        o.push(snd(t, 2));
        o.push_cmd(Cmd::new(r#"{"t":"join","channel":3}"#.into()));
        assert_eq!(send_all(&mut o).len(), 4);
        o.talking_on(None);
        o.ping(Instant::now(), 0);
        o.push(snd(t, 3));
        o.push(snd(t, 4));
        send_all(&mut o);
        o.ping(Instant::now(), 0);
        // The first ping answered: the talk, packets 1–2 and the join arrived; 3–4 not known.
        let _ = o.pong();
        assert_eq!(o.held(), 2);
        // The link dies; packet 5 is made while away.
        o.push(snd(t, 5));
        o.requeue(Some(t));
        assert_eq!(
            send_all(&mut o),
            ["on 1", "3", "4", "5"],
            "the talk again first, then everything not confirmed, in order"
        );
        // An unanswered ping from the dead link doesn't confirm anything later.
        o.ping(Instant::now(), 0);
        let _ = o.pong();
        assert_eq!((o.held(), o.dropped), (0, 0));
    }

    #[test]
    fn a_talk_released_while_away_still_sends_its_packets_then_ends() {
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        send_all(&mut o);
        o.ping(Instant::now(), 0);
        let _ = o.pong();
        // Away: the driver talks, then lets go of the button.
        o.push(snd(t, 1));
        o.push(snd(t, 2));
        o.push(off(t));
        o.requeue(None);
        assert_eq!(send_all(&mut o), ["on 1", "1", "2", "off"]);
        // Confirmed off: a later drop starts nothing (nothing held).
        o.ping(Instant::now(), 0);
        let _ = o.pong();
        o.requeue(None);
        assert_eq!(o.waiting(), 0);
        // A held talk with no packets waiting is started again at the end.
        o.requeue(Some(t));
        assert_eq!(send_all(&mut o), ["on 1"]);
    }

    #[test]
    fn a_drop_while_restarting_starts_the_talk_once() {
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        o.push(snd(t, 1));
        o.push(snd(t, 2));
        // Sent, then the link dies: [on, 1, 2] again.
        send_all(&mut o);
        o.requeue(Some(t));
        // Half of that sent again, then the link dies once more.
        o.sent();
        o.sent();
        o.push(snd(t, 3));
        o.requeue(Some(t));
        assert_eq!(
            send_all(&mut o),
            ["on 1", "1", "2", "3"],
            "one start, in front"
        );
    }

    #[test]
    fn a_restart_uses_the_talk_its_packets_belong_to() {
        let mut o = Outbox::new(30, 20);
        let a = on(&mut o, ON);
        o.push(snd(a, 1));
        o.push(off(a));
        let b = on(&mut o, ON7);
        o.push(snd(b, 2));
        send_all(&mut o);
        o.requeue(Some(b));
        let q: Vec<Item> = o.queue.iter().cloned().collect();
        assert_eq!(
            q[0],
            Item::Talk {
                id: a,
                json: ON.into(),
                on: true
            }
        );
        assert_eq!(send_all(&mut o), ["on 1", "1", "off", "on 2", "2"]);
    }

    #[test]
    fn a_quiet_end_while_connected_sends_the_dropped_packets_again() {
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        send_all(&mut o);
        o.talking_on(None);
        o.push_cmd(Cmd::new(r#"{"t":"sos"}"#.into()));
        o.push(snd(t, 1));
        o.push(snd(t, 2));
        send_all(&mut o);
        o.ping(Instant::now(), 0);
        // A dead zone on QUIC: the server ended the talk ("no sound") and dropped 1–2.
        assert_eq!(o.server_ended(), Some(t));
        assert!(o.interrupted(t, None));
        assert_eq!(
            send_all(&mut o),
            ["on 1", "1", "2"],
            "the sos isn't sent twice"
        );
        // The ping's pong confirms the sos, not the packets sent again after it.
        let _ = o.pong();
        assert_eq!(o.held(), 2);
        // A late "link lost" for an older talk: nothing on, nothing ended.
        assert_eq!(o.server_ended(), None);
    }

    #[test]
    fn a_held_talk_ended_by_a_move_starts_again_with_nothing_waiting() {
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        o.push(snd(t, 1));
        send_all(&mut o);
        o.talking_on(None);
        o.ping(Instant::now(), 0);
        let _ = o.pong();
        // Everything confirmed; the session moves to QUIC between two packets and the
        // server ends the talk ("link lost").
        assert_eq!(o.server_ended(), Some(t));
        assert!(!o.interrupted(t, None), "not held: over");
        assert_eq!(o.waiting(), 0);
        assert!(o.interrupted(t, Some(t)), "held: started again");
        assert_eq!(send_all(&mut o), ["on 1"]);
    }

    #[test]
    fn a_late_end_of_an_old_talk_leaves_a_newer_one() {
        let mut o = Outbox::new(30, 20);
        let a = on(&mut o, ON);
        send_all(&mut o);
        o.talking_on(None);
        o.push(snd(a, 1));
        o.push(off(a));
        let b = on(&mut o, ON7);
        o.push(snd(b, 2));
        // The server's time limit for a, before any of this was sent.
        assert_eq!(o.server_ended(), Some(a));
        o.end_talk(a);
        assert_eq!(o.dropped, 1);
        assert_eq!(send_all(&mut o), ["on 2", "2"]);
        // b is refused (busy): its packets go too.
        assert_eq!(o.refused(), Some(b));
    }

    #[test]
    fn a_start_with_nothing_before_its_end_is_not_sent_again() {
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        o.push(off(t));
        o.requeue(None);
        assert_eq!(o.waiting(), 0);
    }

    #[test]
    fn the_hold_is_bounded_and_counts_only_what_never_went() {
        let mut o = Outbox::new(1, 20);
        let t = on(&mut o, ON);
        for n in 0..60u8 {
            o.push(snd(t, n));
        }
        assert_eq!(o.held(), 50);
        assert_eq!(o.dropped, 10);
        // The oldest went; the talk command stays.
        assert!(matches!(o.front(), Some(Item::Talk { on: true, .. })));
        o.sent();
        assert_eq!(o.front(), Some(&snd(t, 10)));
        // A talk ended for good drops what waits of it.
        o.end_talk(t);
        assert_eq!((o.held(), o.dropped), (0, 60));
    }

    #[test]
    fn channels_joined_again_go_before_a_held_talk() {
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        o.push(snd(t, 1));
        send_all(&mut o);
        o.requeue(Some(t));
        o.push_front_cmds(vec!["a".into(), "b".into()]);
        assert_eq!(send_all(&mut o), ["cmd", "cmd", "on 1", "1"]);
    }

    /// Each start sent carries a new number `n`; a `datagram` site's packets go as
    /// datagrams only once the server's `talking on` names the start sent last and
    /// nothing of the talk waits on the stream, each numbered after every packet of the
    /// start before it, on the stream or not.
    #[test]
    fn each_start_sent_is_numbered_and_its_packets_counted() {
        let n_of = |j: String| serde_json::from_str::<serde_json::Value>(&j).unwrap()["n"].clone();
        let mut o = Outbox::new(30, 20);
        let t = on(&mut o, ON);
        o.push(snd(t, 1));
        assert_eq!(o.datagram_slot(t), None, "not sent");
        assert_eq!(n_of(o.start_json(ON)), 1);
        send_all(&mut o);
        assert_eq!(o.datagram_slot(t), None, "not answered");
        // The answer to an older start: still the stream.
        o.awaiting.push_front(t);
        o.talking_on(Some(9));
        assert_eq!(o.datagram_slot(t), None);
        o.talking_on(Some(1));
        // Packet 0 went on the stream and isn't confirmed: no datagram may overtake it.
        assert_eq!(o.datagram_slot(t), None, "packet 0 unconfirmed");
        assert!(o.sound_unconfirmed(t) && o.needs_ping());
        o.ping(Instant::now(), 0);
        let _ = o.pong();
        assert!(!o.needs_ping());
        // Confirmed: the first datagram is 1.
        assert_eq!(o.datagram_slot(t), Some((1, 1)));
        o.datagram_sent();
        assert_eq!(o.datagram_slot(t + 1), None, "another talk's");
        // One too big for a datagram, on the stream: the stream until it went.
        o.push(snd(t, 2));
        assert_eq!(o.datagram_slot(t), None);
        send_all(&mut o);
        assert_eq!(o.datagram_slot(t), None, "packet 2 unconfirmed");
        o.ping(Instant::now(), 0);
        let _ = o.pong();
        assert_eq!(o.datagram_slot(t), Some((1, 3)));
        // Another on the stream, not confirmed when the link drops: the start goes again
        // with a new number, counted from 0 again, and that packet after it.
        o.push(snd(t, 3));
        send_all(&mut o);
        o.requeue(Some(t));
        assert_eq!(o.datagram_slot(t), None);
        assert_eq!(n_of(o.start_json(ON)), 2);
        assert_eq!(send_all(&mut o), ["on 1", "3"]);
        o.talking_on(Some(2));
        assert_eq!(o.datagram_slot(t), None, "3 unconfirmed");
        o.ping(Instant::now(), 0);
        let _ = o.pong();
        assert_eq!(o.datagram_slot(t), Some((2, 1)));
        // Its end waits, then went: no more datagrams.
        o.push(off(t));
        assert_eq!(o.datagram_slot(t), None);
        send_all(&mut o);
        assert_eq!(o.datagram_slot(t), None);
        // Released, then a quiet end of the server's own: nothing on.
        o.released();
        assert_eq!(o.server_ended(), None);
    }

    #[test]
    fn ten_ms_packets_keep_the_same_times() {
        let mut o = Outbox::new(1, 10);
        assert_eq!(o.pace(), Duration::from_micros(2_500));
        let t = on(&mut o, ON);
        for n in 0..120u8 {
            o.push(snd(t, n));
        }
        // A second of 10 ms packets kept.
        assert_eq!((o.held(), o.dropped), (100, 20));
        // Live: up to 40 ms waiting goes at once.
        let mut o = Outbox::new(30, 10);
        let t = on(&mut o, ON);
        send_all(&mut o);
        for n in 0..4u8 {
            o.push(snd(t, n));
        }
        assert!(!o.backlog());
        o.push(snd(t, 4));
        assert!(o.backlog());
        // Back at 20 ms: the hold counted in 20 ms packets again.
        o.set_frame_ms(20);
        assert_eq!(o.pace(), Duration::from_millis(5));
    }

    /// The hold is a time across a change of frame length: 10 ms packets held, then a
    /// 20 ms talk; none of the held goes, and the hold fills to the same time (bug run
    /// 2026-12).
    #[test]
    fn a_frame_length_change_keeps_the_held_time() {
        let mut o = Outbox::new(1, 10);
        let a = on(&mut o, ON);
        for n in 0..100u8 {
            o.push(snd(a, n));
        }
        assert_eq!((o.held(), o.dropped), (100, 0));
        o.set_frame_ms(20);
        assert_eq!((o.held(), o.dropped), (100, 0), "a second held: kept");
        let b = on(&mut o, ON7);
        // 200 ms more at 20 ms: the 200 ms oldest (20 packets of 10 ms) go.
        for n in 0..10u8 {
            o.push(snd(b, n));
        }
        assert_eq!((o.held(), o.dropped), (90, 20));
        // From 20 ms to 10: a second held, then 100 ms more of 10 ms packets; no more
        // than a second waits (50 ms of the 20 ms packets goes, not none).
        let mut o = Outbox::new(1, 20);
        let a = on(&mut o, ON);
        for n in 0..50u8 {
            o.push(snd(a, n));
        }
        o.set_frame_ms(10);
        let b = on(&mut o, ON7);
        for n in 0..10u8 {
            o.push(snd(b, n));
        }
        assert_eq!((o.held(), o.dropped), (55, 5));
    }

    /// Each ping's mark keeps when it went and the bytes written up to it: the oldest one
    /// unanswered is what the link's dead time counts from, and its `pong` gives them back.
    /// A drop forgets them all.
    #[test]
    fn a_ping_s_mark_has_its_time_and_bytes() {
        let mut o = Outbox::new(30, 20);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(o.oldest_ping(), None);
        o.ping(t0, 100);
        o.ping(t1, 250);
        assert_eq!(o.oldest_ping(), Some((t0, 100)));
        assert_eq!(o.pong(), Some((t0, 100)));
        assert_eq!(o.oldest_ping(), Some((t1, 250)));
        o.requeue(None);
        assert_eq!(o.oldest_ping(), None);
        assert_eq!(o.pong(), None, "a pong of a ping before the drop");
    }

    fn whats(d: Vec<DroppedCmd>) -> Vec<String> {
        d.into_iter().map(|d| d.what).collect()
    }

    /// A command that waited past its kind's age (the link down) is dropped when it would
    /// go, not sent late, and told once; a message and an SOS may wait longer; a join
    /// never goes.
    #[test]
    fn a_command_past_its_age_is_dropped_not_sent_late() {
        let limits = CmdLimits {
            cmd: Duration::from_secs(30),
            message: Duration::from_secs(600),
            sos: Duration::from_secs(3600),
            count: 100,
        };
        let mut o = Outbox::new(30, 20).with_cmd_limits(limits);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        o.push_cmd(Cmd::at(r#"{"t":"call","user":"ann"}"#.into(), t0));
        o.push_cmd(Cmd::at(r#"{"t":"message","channel":3,"text":"hi"}"#.into(), t0));
        o.push_cmd(Cmd::at(r#"{"t":"sos"}"#.into(), t0));
        o.push_cmd(Cmd::at(r#"{"t":"join","channel":3}"#.into(), t0));
        assert!(!o.expire_cmds(at(30)), "not past it yet");
        assert!(o.take_dropped_cmds().is_empty());
        assert!(o.expire_cmds(at(31)));
        let gone = o.take_dropped_cmds();
        assert!(gone[0].why.contains("30 s"), "{}", gone[0].why);
        assert_eq!(whats(gone), ["call"]);
        assert!(o.take_dropped_cmds().is_empty(), "told once");
        assert!(o.expire_cmds(at(601)));
        assert_eq!(whats(o.take_dropped_cmds()), ["message"]);
        assert!(o.expire_cmds(at(3601)));
        assert_eq!(whats(o.take_dropped_cmds()), ["sos"]);
        assert!(!o.expire_cmds(at(100_000)), "a join is never dropped");
        assert_eq!(o.waiting(), 1);
    }

    /// A command sent and not confirmed when the link died goes back in front with the
    /// age it had: past it, it is dropped, not sent again.
    #[test]
    fn a_command_sent_again_after_a_drop_keeps_its_age() {
        let mut o = Outbox::new(30, 20);
        let t0 = Instant::now();
        o.push_cmd(Cmd::at(
            r#"{"t":"answer","call":1,"accept":true}"#.into(),
            t0,
        ));
        assert_eq!(send_all(&mut o), ["cmd"]);
        o.requeue(None);
        assert_eq!(o.waiting(), 1, "not confirmed: back");
        assert!(o.expire_cmds(t0 + Duration::from_secs(31)), "the default: 30 s");
        assert_eq!(o.waiting(), 0);
        assert_eq!(whats(o.take_dropped_cmds()), ["answer"]);
    }

    /// Past the count limit the oldest command waiting goes, an SOS only when no other
    /// is left; joins are neither counted nor dropped.
    #[test]
    fn past_the_count_the_oldest_command_goes_sos_last() {
        let limits = CmdLimits {
            count: 3,
            ..CmdLimits::default()
        };
        let mut o = Outbox::new(30, 20).with_cmd_limits(limits);
        let cmd = |t: &str| Cmd::new(format!(r#"{{"t":"{t}"}}"#));
        assert!(!o.push_cmd(cmd("sos")));
        assert!(!o.push_cmd(cmd("call")));
        assert!(!o.push_cmd(cmd("join")), "a join isn't counted");
        assert!(!o.push_cmd(cmd("message")));
        assert!(o.push_cmd(cmd("hangup")));
        assert_eq!(whats(o.take_dropped_cmds()), ["call"], "the oldest not an SOS");
        for _ in 0..3 {
            assert!(o.push_cmd(cmd("sos")));
        }
        assert_eq!(
            whats(o.take_dropped_cmds()),
            ["message", "hangup", "sos"],
            "an SOS only when no other is left"
        );
        let left: Vec<String> = o
            .queue
            .iter()
            .map(|i| match i {
                Item::Cmd(c) => c.what.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(left, ["join", "sos", "sos", "sos"]);
    }
}
