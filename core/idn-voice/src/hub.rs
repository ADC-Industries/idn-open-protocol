//! The live side (§V.4–§V.8): who is connected, in which channels, who talks where (the
//! half-duplex floor, priority, limits), calls and instant talk, and the forwarding of each
//! talker's Opus packets to the others — unchanged, never mixed — with their recording.

use crate::Host;
use crate::model::{
    Access, Channel, Features, Handset, InstantFrom, Latency, Settings, Switches, UserSettings,
};
use crate::record::{self, Recorder};
use crate::store::{self, Store, Transmission};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod calls;
mod channels;
mod cleanup;
mod data;
mod drivers;
mod enrol;
pub mod frames;
mod guests;
mod handsets;
mod line;
mod messages;
pub(crate) mod out;
mod people;
mod presence;
mod publish;
mod restart;
mod sessions;
mod signin;
mod sos;
mod switches;
mod talk;
mod tick;
pub use frames::{Budget, FRAME_QUEUE_MAX, FrameQueue};
pub use handsets::CREDENTIAL_PREFIX;
pub(crate) use messages::Sound;
pub use people::PERSON_PREFIX;
use publish::QueuedHost;
pub use publish::is_sos;
pub use restart::SetAside;
pub use switches::VOICE_OFF;

/// A connected session's number.
pub type Sid = u32;

/// The longest talk, whatever the channel (§V.12).
const MAX_TALK: Duration = Duration::from_secs(600);
/// A feed's talk this old is started again when it isn't recorded as its channel says.
const FEED_FOLLOWS: Duration = Duration::from_secs(5);
/// The wait doubles after each such start whose recording didn't start either (a disk that
/// hangs), up to this.
const FEED_WAIT_MAX: Duration = Duration::from_secs(600);
/// A call that isn't answered in this long is missed (§V.5).
const RING_FOR: Duration = Duration::from_secs(30);
/// After instant talk, the one spoken to may answer into it for this long (§V.5).
const ANSWER_WINDOW: Duration = Duration::from_secs(10);
/// Members a channel takes (§V.12).
pub const MAX_MEMBERS: usize = 200;

/// Who a session is.
#[derive(Debug, Clone, Default)]
pub struct Who {
    /// Shown. A site user's is also who they are; a handset's isn't (see [`Who::key`]).
    pub name: String,
    /// A handset's identity, apart from the name shown (§V.13.3): `driver:<id>` (the
    /// site program's id for the driver) or `handset:<id>`. Two drivers of one name, or
    /// a driver named as a site user, are never each other.
    pub ident: Option<String>,
    /// A site user (else a guest, or a program). A handset counts as one (§V.13).
    pub user: bool,
    pub admin: bool,
    pub roles: Vec<String>,
    /// A program of a channel (§V.9, §V.10): `Some(channel id)`, with its kind.
    pub feed: Option<u32>,
    pub program: Program,
    /// A handset's session (§V.13): `name` is then its driver's, or "Handset NAME".
    pub handset: Option<HandsetTag>,
    /// Channels its driver was put in by the site's program: entered past their Password
    /// or Auth gate (those alone).
    pub granted: Vec<u32>,
    /// A handset's channels where its talk is switched off ([`crate::model::Handset`]'s
    /// `talk_off`): there it listens only, whatever else would let it talk.
    pub talk_off: Vec<u32>,
    /// Signed in with the site program's credential ([`crate::Host::is_program`]): no
    /// person's account, so not checked against the site's users (the Site Manager's API
    /// key, user `api`, was signed out within seconds).
    pub api: bool,
    /// A signed-in user's [`crate::Host::password_stamp`] when the session started: the
    /// session ends once the stamp is another (the password changed).
    pub password_stamp: Option<u64>,
    /// A guest's address (behind a trusted proxy, the client's): guests are counted by
    /// it (`guests_per_address`).
    pub guest_from: Option<std::net::IpAddr>,
    /// The client's own address (behind a trusted proxy, as it says): what a channel
    /// password's tries count against; `None`: the connection's.
    pub client: Option<std::net::IpAddr>,
    /// The site token it signed in with ([`crate::Host::site_token`]): checked again
    /// every few seconds instead of the site's user list and password stamps; the
    /// session ends once it no longer holds.
    pub site_token: Option<SiteToken>,
    /// The site program's key it signed in with (its Bearer, with [`Who::api`]): asked
    /// about again every few seconds ([`crate::Host::is_program`]); the session ends once
    /// the key no longer holds (changed or withdrawn).
    pub program_key: Option<SiteToken>,
    /// The login it signed in with (Voice's own, or the host's session), asked about
    /// again every few seconds; the session ends once it is logged out or past its time.
    pub login: Option<StillIn>,
    /// A person the site's program signed in ([`crate::model::Person`]): `name` is the
    /// name it gave, `ident` `person:<its id>`.
    pub person: Option<PersonTag>,
    /// The dispatch permission given by the site's program with a person (the site's
    /// `dispatch` list counts too).
    pub host_dispatch: bool,
    /// Channels its assignment (a driver's, a person's) lets it listen in only.
    pub listen_only: Vec<u32>,
    /// Its assignment's default talk channel, by name: found among the channels as they
    /// are when it is told.
    pub talk_default: Option<String>,
    /// Its assignment's direct-talk rules.
    pub direct: crate::model::DirectRules,
    /// Its own switches ([`Hub::set_switches`]), read as its session is made.
    pub switches: Switches,
}

/// Which person (of the site's program) a session is, and the credential it signed in
/// with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PersonTag {
    /// The program's id for them.
    pub id: String,
    /// The credential's hash: a session is made only while it is still the person's.
    pub secret: String,
}

/// A site token, or the program's key, a session signed in with: never shown (its
/// `Debug` hides it).
#[derive(Clone, PartialEq, Eq)]
pub struct SiteToken(pub String);

impl std::fmt::Debug for SiteToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SiteToken(…)")
    }
}

/// Whether the login a session was opened with still holds.
#[derive(Clone)]
pub struct StillIn(pub idn_web::StillAllowed);

impl std::fmt::Debug for StillIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StillIn(…)")
    }
}

impl Who {
    /// Who the session is, for everything that is someone's (direct messages, calls,
    /// instant talk, recordings, settings, presence): a site user's name, a handset's
    /// `ident`.
    pub fn key(&self) -> &str {
        self.ident.as_deref().unwrap_or(&self.name)
    }

    /// Whether `target` (a name or handset key, as calls and direct messages give it) is
    /// this session: a site user by name, a handset or a person by its key alone.
    pub fn answers_to(&self, target: &str) -> bool {
        self.user
            && self.feed.is_none()
            && self.key() == target
            && !target.starts_with(store::FORMER_PREFIX)
            && self.handset.is_some() == is_handset_key(target)
            && self.person.is_some() == is_person_key(target)
    }
}

/// Whether a key is a handset's (`driver:…`, `handset:…`).
pub fn is_handset_key(k: &str) -> bool {
    k.starts_with("driver:") || k.starts_with("handset:")
}

/// Whether a key is a person's of the site's program (`person:…`).
pub fn is_person_key(k: &str) -> bool {
    k.starts_with("person:")
}

/// Which handset a session is, and its driver.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HandsetTag {
    pub id: String,
    pub name: String,
    /// The driver's id (the program's), if one is assigned.
    pub driver: Option<String>,
    /// The credential's hash it signed in with: a session is only made, or resumed, while
    /// it is still the handset's (not revoked, not enrolled again since).
    pub secret: String,
}

/// What a channel's program does there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Program {
    #[default]
    None,
    /// An IEM feed: talks all the time.
    Feed,
    /// A source talking while it has sound (talkback): starts and ends its own talks.
    Vox,
    /// The channel as an IDN source: listens.
    Out,
}

/// The largest sound packet taken, bytes.
pub const MAX_PACKET: usize = 4000;

/// What a session's connection is sent.
#[derive(Debug)]
pub enum Out {
    Json(Value),
    /// A binary WebSocket message (§V.8): kind, talker, channel, seq, the packet.
    Frame(Vec<u8>),
    Close(String),
}

/// Where a talk goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Channel(u32),
    /// One driver of a dispatch line, by key (§V.4; a dispatcher's): the driver and the
    /// line's other dispatchers.
    Driver(u32, String),
    /// Every channel the talker is in and may talk into (all-call, dispatch).
    All,
    /// A person (instant talk) or the other side of a call: their sessions.
    User(String),
    Call(u64),
}

impl Target {
    /// The one channel it is in, for a channel or a driver of a line.
    pub fn channel(&self) -> Option<u32> {
        match self {
            Target::Channel(c) | Target::Driver(c, _) => Some(*c),
            _ => None,
        }
    }
}

struct Talk {
    target: Target,
    /// In a dispatch line: the driver whose conversation it is in, fixed at its start.
    /// None for an announcement, and outside a line.
    conversation: Option<store::Conversation>,
    /// Whether the talker had the dispatch permission when it started.
    dispatch: bool,
    started: Instant,
    /// Half duplex: when the talk must end.
    until: Option<Instant>,
    /// Its last sound packet (the site's `talk_silence_s`).
    heard: Option<Instant>,
    /// Its transmissions being recorded (each recorded channel it reaches, or one for a
    /// person or a call), indexed when it ends.
    recordings: Vec<Transmission>,
    /// Their files, written by the hub's [`record::Writer`] (none: nothing recorded).
    rec: Option<Recorder>,
    /// A guest's: how long it counts as recorded so far, and its bytes.
    guest_ms: u64,
    guest_bytes: u64,
    /// The client's number for this talk (`talk`'s `n`; 0: none given): its datagrams
    /// carry it, and only those of the talk in progress are taken (§V.14).
    n: u32,
    /// The client's last packet number taken for this talk: from its datagrams, and
    /// counted on from 0 by its stream packets until its first datagram (§V.14).
    up_seq: Option<u32>,
    /// Whether a datagram of this talk has come yet.
    up_datagrams: bool,
    /// Stream packets since its last datagram, once datagrams came (the path's too-large
    /// fallback, or stream packets from before the switch arriving late): taken off the
    /// next datagram's gap, as they filled it.
    up_streamed: u32,
    /// An all-call's channels: those it started in (whose floors, recordings and talker
    /// lists it has), less those left or with the talk right taken since. A channel joined
    /// during it isn't reached. Empty for any other talk.
    reach: BTreeSet<u32>,
}

impl Talk {
    /// Whether it is heard in `channel`: talked there, or an all-call that reaches it.
    fn is_in(&self, channel: u32) -> bool {
        self.target.channel() == Some(channel)
            || (self.target == Target::All && self.reach.contains(&channel))
    }

    /// The driver's key, for a talk in a dispatch line's conversation.
    fn conversation_key(&self) -> Option<&str> {
        self.conversation.as_ref().map(|c| c.key.as_str())
    }
}

/// What half duplex keeps to one talker at a time: a channel, or in a dispatch line one
/// driver's conversation (by their key).
type Floor = (u32, Option<String>);

struct Session {
    who: Who,
    /// What is on for it, whatever the channel, as it was last told: worked out again at
    /// each change of a switch, of its roles or of who it is ([`Hub::switches_follow`]), so
    /// each sound packet asks nothing more.
    features: Features,
    /// Its JSON (and replays): none dropped for a client that reads (one that falls too far
    /// behind, in messages or bytes, is closed instead: [`out`]).
    tx: out::OutTx,
    /// Its WebSocket's sound (the fallback and reliable path).
    frames: Arc<FrameQueue>,
    /// Which connection it is on: a resumed handset's goes up by one, so the connection
    /// it left can't end it (§V.13).
    conn: u64,
    /// A handset whose link dropped: since when it waits for its resume (§V.13).
    away: Option<Instant>,
    /// A handset's resume tokens: the one it last resumed with (or its first) and those
    /// sent since in `hello`s it may not have got (a driver change on a dead link).
    resume: Vec<String>,
    /// Channels it was put in by its driver's assignment (left when that changes).
    by_driver: BTreeSet<u32>,
    channels: BTreeMap<u32, bool>,
    talk: Option<Talk>,
    /// An IEM feed's: how old its talk is before it is started again for a recording that
    /// isn't there ([`FEED_FOLLOWS`], longer after each try that got none).
    feed_wait: Duration,
    seq: u32,
    /// Its connection on IDN's link, when that takes QUIC datagrams: a talk whose mode is
    /// `datagram` (its channel's, else the site's) comes to it as datagrams there, not
    /// through `frames` (§V.14).
    datagram: Option<quinn::Connection>,
    /// Its last messages: [`MESSAGES_PER_MINUTE`] at most (each kept on disk).
    sent: RateWindow,
    /// Its last talk starts: [`TALK_STARTS_PER_MINUTE`] at most (each ends the last talk
    /// and queues its recordings under the hub's lock, which carries everyone's sound).
    talks: RateWindow,
    /// Its last calls: [`CALLS_PER_MINUTE`] at most (each rings the callee and writes the
    /// audit).
    calls: RateWindow,
    /// Its sound's bytes lately: [`SOUND_BYTES_PER_S`] at most, a feed's
    /// [`FEED_BYTES_PER_S`].
    sound: ByteRate,
    /// A guest's talk recorded so far, ms ([`guests`]).
    guest_recorded: u64,
    /// Its last joins: [`JOINS_PER_MINUTE`] at most, or twice the site's channels (each
    /// goes through every session under the hub's lock).
    joins: RateWindow,
    /// What it last had read for it from the store or the site's users (histories, missed
    /// talks, the users): [`LOOKUPS_PER_MINUTE`] at most.
    lookups: RateWindow,
    /// Its last replays: [`REPLAYS_PER_MINUTE`] at most.
    replays: RateWindow,
    /// The recordings whose replay by it was audited, and when: once a minute each.
    replays_audited: HashMap<u64, Instant>,
    /// Its app data's last requests: the site's `data_per_min` at most.
    asked: RateWindow,
    /// The app data that waits for its connection (a new one at each resume: of what
    /// waited only the pushes kept in its stream are in it).
    data: Arc<crate::data::DataQueue>,
    /// Its app's stream of pushes, where its client acknowledges them ([`State::pushes`]).
    pushes: Option<u64>,
}

/// The times of a session's last events of one kind (messages, talk starts, calls), to
/// hold it to a number a minute.
#[derive(Default)]
struct RateWindow(std::collections::VecDeque<Instant>);

impl RateWindow {
    /// Whether nothing was counted in the last minute.
    fn is_idle(&mut self) -> bool {
        while self
            .0
            .front()
            .is_some_and(|t| t.elapsed() > Duration::from_secs(60))
        {
            self.0.pop_front();
        }
        self.0.is_empty()
    }

    /// Whether one more is allowed now, `limit` in the last minute at most (`None`: no
    /// limit, a channel's program); if so, it is counted.
    fn allow(&mut self, limit: Option<usize>) -> bool {
        self.is_idle();
        if limit.is_some_and(|l| self.0.len() >= l) {
            return false;
        }
        self.0.push_back(Instant::now());
        true
    }
}

/// The bytes of a session's sound lately, to hold it to so many a second: a bucket that
/// empties at that rate and holds [`SOUND_BURST_S`] of it.
#[derive(Default)]
struct ByteRate {
    held: f64,
    at: Option<Instant>,
}

impl ByteRate {
    /// Whether `n` more are taken now, at `per_s` a second; if so, they are counted.
    fn allow(&mut self, n: usize, per_s: f64) -> bool {
        let now = Instant::now();
        if let Some(at) = self.at.replace(now) {
            let gone = now.duration_since(at).as_secs_f64() * per_s;
            self.held = (self.held - gone).max(0.0);
        }
        if self.held + n as f64 > per_s * SOUND_BURST_S {
            return false;
        }
        self.held += n as f64;
        true
    }
}

/// Bytes of sound a second taken from a talker: four times real time (a handset's backlog
/// after a dead zone) at 128 kbit/s. More is dropped, counted: each packet goes to every
/// listener's queue and into the recordings.
const SOUND_BYTES_PER_S: f64 = 64_000.0;
/// The same from a channel's program (an in-ear feed in stereo).
const FEED_BYTES_PER_S: f64 = 256_000.0;
/// How many seconds of it may come at once.
const SOUND_BURST_S: f64 = 2.0;

/// Messages a session may send in a minute (§V.2).
pub(crate) const MESSAGES_PER_MINUTE: usize = 30;

/// Talk starts a session may make in a minute: far more than anyone presses a talk key,
/// few enough that a client flipping it can't hold up everyone's sound.
pub(crate) const TALK_STARTS_PER_MINUTE: usize = 120;

/// Calls a session may make in a minute, as many as messages (§V.2).
pub(crate) const CALLS_PER_MINUTE: usize = 30;

/// Joins a session may make in a minute, where the site's channels don't ask for more: a
/// client coming back joins each of its channels again.
pub(crate) const JOINS_PER_MINUTE: usize = 120;

/// Histories, missed talks and user lists a session may ask for in a minute: each reads the
/// store or the site's users.
pub(crate) const LOOKUPS_PER_MINUTE: usize = 120;
/// The same for a guest.
pub(crate) const GUEST_LOOKUPS_PER_MINUTE: usize = 60;

/// Replays a session may start in a minute: each reads a recording whole.
pub(crate) const REPLAYS_PER_MINUTE: usize = 30;

struct Call {
    a: Sid,
    /// The callee's key ([`Who::key`]: any of their sessions may answer) and, once
    /// answered, the one.
    b_name: String,
    b: Option<Sid>,
    since: Instant,
}

/// A recording a session replays.
struct Replay {
    /// Its number: a replay that was ended finds another's here, or none.
    n: u64,
    /// The recording's.
    tid: u64,
}

#[derive(Default)]
struct State {
    /// Voice stops ([`Hub::finish_recordings`]): no talk starts any more.
    stopping: bool,
    sessions: BTreeMap<Sid, Session>,
    next_sid: Sid,
    channels: BTreeMap<u32, Channel>,
    /// Half duplex: who has each floor.
    floor: HashMap<Floor, Sid>,
    calls: BTreeMap<u64, Call>,
    next_call: u64,
    /// (spoken to, from) keys → when: instant talk to answer back into.
    answerable: HashMap<(String, String), Instant>,
    /// Sessions replaying a recording now (one each: a replay reads its file whole; a bug
    /// round). Who takes one out tells its `replay_end` ([`Hub::end_replay_locked`]): told
    /// once, however it ends.
    replaying: HashMap<Sid, Replay>,
    /// App data pushed and not yet acknowledged, and what became of the last pushes.
    pushes: crate::pushes::Pushes,
    /// The next replay's number ([`Replay::n`]).
    next_replay: u64,
    settings: Settings,
    /// People's own switches set since the start, by key: a session made while one is set
    /// may have read their record before the change.
    switched: HashMap<String, Switches>,
    /// Channels whose member list changed since the last tick: sent then, once (a list to
    /// each member at each join made 200 joining cost 40,000 lists, profile round 8).
    members_dirty: BTreeSet<u32>,
    /// Who is on changed since the last tick: the presence list sent then, once (a list
    /// of everyone to everyone at each connect and drop, under the lock all sound takes,
    /// made a site's handsets coming back after a restart cost N lists of N each).
    presence_dirty: bool,
    /// SOS alerts not yet acknowledged, by number (§V.13).
    alerts: BTreeMap<u64, sos::Alert>,
    next_alert: u64,
    /// The times dispatch was last told of an SOS, by whose it is (`sos_per_min`).
    sos_told: HashMap<String, RateWindow>,
    /// Sound frames dropped for WebSocket listeners too far behind, since the start.
    frames_dropped: u64,
    /// Guests' talk recorded today.
    guests_recorded: guests::GuestsRecorded,
    /// Where Voice's QUIC is offered (§V.14), if its listener runs.
    link_offer: Option<crate::link::LinkOffer>,
    /// The number of the last offer made: a listener clears the offer only if it is still
    /// its own (two listeners on one Voice: dropping either cleared the other's).
    link_offer_id: u64,
    /// Where the host's door is reached from outside, as last asked ([`Host::link_addrs`]):
    /// in the offer's addresses as it is told ([`State::link_offer_now`]).
    link_outside: Vec<String>,
}

impl State {
    /// The offer as told: its addresses with the door's outside ones in place of a
    /// configured host's at the door's port, the rest of them after.
    fn link_offer_now(&self) -> Option<crate::link::LinkOffer> {
        let mut o = self.link_offer.clone()?;
        if !self.link_outside.is_empty() {
            o.addrs = crate::link::addrs_outside(
                o.port,
                o.addrs.iter().map(String::as_str),
                &self.link_outside,
            );
        }
        Some(o)
    }

    /// Whether `who` talking to `name` now answers instant talk just had from them.
    fn answering(&self, who: &Who, name: &str) -> bool {
        let me = who.key();
        who.answers_to(me)
            && self
                .answerable
                .get(&(me.to_owned(), name.to_owned()))
                .is_some_and(|t| t.elapsed() < ANSWER_WINDOW)
    }

    /// The calls session `sid` is in.
    fn calls_of(&self, sid: Sid) -> Vec<u64> {
        self.calls
            .iter()
            .filter(|(_, c)| c.a == sid || c.b == Some(sid))
            .map(|(k, _)| *k)
            .collect()
    }
}

pub struct Hub {
    st: Mutex<State>,
    /// Held by whoever writes a handset's or a person's record, from reading it through its
    /// store write to `hs` or `people`: the store and those two then agree though the
    /// clean-up writes with both let go ([`Hub::expire`]). Taken before `hs`, `people` and
    /// `st`, never under them.
    records: Mutex<()>,
    /// Handsets (§V.13) by id, as stored. Taken before `st` when both are (a session of
    /// a handset made under both, so a revoke can't slip between), never after.
    hs: Mutex<BTreeMap<String, Handset>>,
    /// People the site's program signed in, by its id for them, as stored. Taken before
    /// `st` when both are, never after (as `hs`).
    people: Mutex<BTreeMap<String, crate::model::Person>>,
    /// WebSocket connections still to sign in by their first message (the site's
    /// `auth_waiting` in all, `auth_waiting_per_address` from one address).
    pub(crate) signing_in: idn_web::limits::ConnSlots,
    /// The site's byte budget for queued sound (`frame_budget_mb`).
    pub budget: Arc<Budget>,
    /// Wrong enrolment codes (§V.13.1): by address (IPv6 by /64) and site-wide.
    pub(crate) enrols: Mutex<enrol::EnrolTries>,
    pub store: Store,
    /// The one thread writing every recording's file (§V.7), made with the hub.
    recorder: record::Writer,
    /// The sender of recordings to the site's bucket, which reads and removes those put
    /// elsewhere too; none when they go to none and no other place can be opened.
    clips: Option<crate::clips::Clips>,
    /// Where recordings are kept, as the status names it.
    recordings_store: &'static str,
    /// The thread making each recording's waveform and loudness once its talk ended.
    #[cfg(feature = "opus")]
    analyser: crate::analyse::Analyser,
    /// An export of recordings is being made (one at a time, [`Hub::export_slot`]).
    exporting: AtomicBool,
    /// Transcript jobs and the host's transcriber (§V.7).
    pub(crate) transcripts: Arc<crate::transcripts::Transcripts>,
    /// Held while a message is given its number, handed to the store, to its listeners
    /// and to the site's broker, so what a client and the broker see is in the order the
    /// numbers were given. (The store's write itself doesn't wait here: the store hands it
    /// to its writer thread and returns at once.) `st` is let go before this is taken, and
    /// may be taken again under it (to read who hears the message); nothing takes this one
    /// under `st` or `hs`.
    messages: Mutex<()>,
    /// Held by a channel or settings change from its store write through the running
    /// hub's update, so two at once leave the store and the hub agreeing.
    /// Taken before `hs` and `st`, never under them.
    admin: Mutex<()>,
    /// Held by the API's channel and settings changes from reading the record to writing
    /// it: each writes the whole record, and two at once lost one's change.
    /// Taken before `admin`, `hs` and `st`, never under them.
    pub edits: Mutex<()>,
    /// Why the site's settings can't be read, while they can't ([`Hub::settings_error`]).
    settings_error: Mutex<Option<String>>,
    /// The sound files without an entry, set aside ([`Hub::set_aside`]).
    set_aside: Mutex<SetAside>,
    pub dir: PathBuf,
    /// Its Voice's name in log lines ([`crate::VoiceConfig::log_name`]).
    pub(crate) log_name: Option<String>,
    pub host: Arc<dyn Host>,
    /// When the signed-in sessions were last checked against the site's users.
    users_checked: Mutex<Instant>,
    /// When a guest from each address was last audited (once a minute an address).
    guest_audits: Mutex<HashMap<std::net::IpAddr, Instant>>,
    /// The site's `link` setting, watched by the sessions on the link (§V.14): turned
    /// off, they end and their clients go to the WebSocket.
    link_on: tokio::sync::watch::Sender<bool>,
    /// Bumped when what `hello`'s `link` block says of QUIC changes (the setting, the
    /// listener's offer): the sessions on the WebSocket get a `link` message.
    link_changed: tokio::sync::watch::Sender<u64>,
    /// Whether any sound may come as datagrams: the site's `latency` or a channel's is
    /// `datagram` (kept with the settings and channels, under `st`). Read without `st`, so
    /// a datagram where no mode takes them is dropped without the lock every talker's
    /// sound takes.
    pub(crate) datagrams_used: AtomicBool,
    /// Sound datagrams from clients not taken (another latency mode, malformed, over a
    /// session's rate, no talk or another talk's number, late or repeated), since the
    /// start (§V.14). Counted without `st`.
    datagrams_dropped: AtomicU64,
    /// Sound packets on sessions' streams (WebSocket or link) past
    /// [`MAX_STREAM_SOUND_PER_S`] and its burst, since the start. Counted without `st`.
    stream_sound_dropped: AtomicU64,
    /// The program that takes app data, and what it is to be told.
    data: data::DataSide,
    /// Other origins whose pages may use this Voice ([`crate::VoiceConfig::origins`]), each
    /// in [`crate::origin_form`].
    origins: Mutex<Vec<String>>,
    /// The thread that removes what is past its time ([`Hub::start_cleaner`]).
    cleaner: cleanup::Cleaner,
    /// The store didn't take what is past its expiry: when it is written again.
    expiring: Mutex<Option<(idn_common::backoff::Backoff, Instant)>>,
    /// The hub's own work that panicked, said once until it runs through ([`Hub::guarded`]).
    panicked: idn_common::log::Troubles,
}

/// Sound datagrams a session's link connection may send a second (§V.14); the rest are
/// dropped (and counted) before anything is locked. Twice the `datagram` mode's 10 ms
/// frames (100 a second): room for a burst after a stall, not for a flood.
pub const MAX_DATAGRAMS_PER_S: u32 = 200;

/// Sound packets a session's stream (its WebSocket, or its stream on the link) may carry a
/// second (§V.8); the rest are dropped (and counted) before anything is locked, as each
/// takes the hub's lock. A handset's backlog after a dead zone goes at 4× real time, 400
/// a second in 10 ms frames: room for that, not for a flood.
pub const MAX_STREAM_SOUND_PER_S: u32 = 500;

/// Sound packets a session's stream may bring at once beyond that rate (10 s of 10 ms
/// frames): what a link held up for some seconds delivers in one go. (More than a second's
/// worth of it was dropped, and a talker's words with it: what the server has read is
/// never sent again.)
pub const MAX_STREAM_SOUND_BURST: u32 = 1000;

/// [`Hub::export_slot`] held: let go when dropped.
pub struct ExportSlot(Arc<Hub>);

impl Drop for ExportSlot {
    fn drop(&mut self) {
        self.0.exporting.store(false, Ordering::Release);
    }
}

/// Milliseconds since 1970.
pub(crate) fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

/// The refusal of a change the store didn't take: a failure here, never the caller's mistake
/// nor "no such thing", and nothing is changed. (Revoking a handset was answered "not found"
/// then, while the handset stayed signed in.)
pub(crate) fn unkept(e: std::io::Error) -> Refusal {
    Code::Internal.why(format!("not kept: {e}"))
}

/// The refusal of a session that is no more.
fn gone() -> Refusal {
    Code::NotSignedIn.why("gone")
}

fn send(s: &Session, v: Value) {
    let _ = s.tx.send(Out::Json(v));
}

/// The frame a WebSocket listener is sent (§V.8), in the clients' own reading of it.
fn frame(kind: u8, talker: Sid, channel: u32, seq: u32, packet: &[u8]) -> Vec<u8> {
    idn_voice_audio::AudioFrame {
        kind,
        talker,
        channel,
        seq,
        packet,
    }
    .to_bytes()
}

/// Whether any sound may come as datagrams: the site's latency mode or a channel's is
/// `datagram` (§V.8).
fn uses_datagrams<'a>(
    settings: &Settings,
    mut channels: impl Iterator<Item = &'a Channel>,
) -> bool {
    settings.latency == Latency::Datagram || channels.any(|c| c.latency == Some(Latency::Datagram))
}

/// Whether `who` has the dispatch permission under `settings`.
fn is_dispatch(who: &Who, settings: &Settings) -> bool {
    who.admin || who.host_dispatch || listed(who, &settings.dispatch).is_some()
}

/// Whether `who` matches an entry of a list of users and roles.
fn listed(who: &Who, list: &[crate::model::Allowed]) -> Option<bool> {
    let mut talk = None;
    for a in list {
        // (A user entry names a site user: never a handset or a program's person,
        // whatever its name.)
        let hit = (who.handset.is_none()
            && who.person.is_none()
            && a.user.as_deref() == Some(who.name.as_str()))
            || a.role
                .as_deref()
                .is_some_and(|r| who.roles.iter().any(|x| x == r));
        if who.user && hit {
            talk = Some(talk.unwrap_or(false) || a.talk);
        }
    }
    talk
}

/// What `who` may do in `c`: (listen, talk), or none.
pub fn may(who: &Who, c: &Channel, password_ok: bool) -> Option<bool> {
    if who.feed.is_some() {
        return (who.feed == Some(c.id)).then_some(who.program != Program::Out);
    }
    let talk_kind =
        !c.is_iem() && !who.talk_off.contains(&c.id) && !who.listen_only.contains(&c.id);
    if who.admin || who.granted.contains(&c.id) {
        return Some(talk_kind);
    }
    let ok = match &c.access {
        Access::Guest => Some(true),
        Access::Open => who.user.then_some(true),
        Access::Password { .. } => password_ok.then_some(true),
        Access::Auth { allow } => listed(who, allow),
    };
    ok.map(|talk| talk && talk_kind)
}

impl Hub {
    pub fn new(
        store: Store,
        dir: PathBuf,
        host: Arc<dyn Host>,
        log_name: Option<String>,
    ) -> std::io::Result<Arc<Hub>> {
        Hub::with_recordings(
            store,
            dir,
            host,
            log_name,
            crate::Recordings::Database,
            None,
        )
    }

    /// [`new`](Self::new) with its recordings kept as `recordings` says: sent to a bucket
    /// once each talk has ended, those not sent before a stop sent now; `places` opens where
    /// earlier ones were put ([`crate::VoiceConfig::places`]).
    pub fn with_recordings(
        store: Store,
        dir: PathBuf,
        host: Arc<dyn Host>,
        log_name: Option<String>,
        recordings: crate::Recordings,
        places: Option<crate::ClipPlaces>,
    ) -> std::io::Result<Arc<Hub>> {
        // Exports cut short by a stop: their files removed.
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.filter_map(Result::ok) {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("export-") && name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let recordings_store = recordings.name();
        let (into, settings) = match recordings {
            crate::Recordings::Bucket(cfg) => (Some((cfg.store, cfg.place)), cfg.settings),
            // (Nothing is sent then; what was put elsewhere before is read and removed there.)
            crate::Recordings::Database | crate::Recordings::Folder => {
                let settings = crate::ClipSettings {
                    name: recordings_store,
                    ..Default::default()
                };
                (None, settings)
            }
        };
        let sends = into.is_some();
        let clips = if sends || places.is_some() {
            let log_name = log_name.clone();
            let c = crate::clips::Clips::start(into, settings, places, dir.clone(), log_name)?;
            Some(c)
        } else {
            None
        };
        // Each recording indexed from now on is marked and queued to be sent.
        if let Some(c) = clips.as_ref().filter(|_| sends) {
            store.on_recorded(c.uploader());
        }
        let channels: BTreeMap<u32, Channel> =
            store.channels()?.into_iter().map(|c| (c.id, c)).collect();
        // Not read, Voice runs on the defaults, removes nothing by itself, and tries again
        // ([`Hub::read_settings_again`]).
        let (settings, settings_error) = match store.settings() {
            Ok(s) => (s, None),
            Err(e) => {
                crate::log_as(
                    log_name.as_deref(),
                    &format!(
                        "voice: the site's settings can't be read ({e}): the defaults for now, \
                         and no recording or message is removed until they are"
                    ),
                );
                (Settings::default(), Some(e.to_string()))
            }
        };
        let link_on = tokio::sync::watch::Sender::new(settings.link);
        let link_changed = tokio::sync::watch::Sender::new(0u64);
        let datagrams_used = AtomicBool::new(uses_datagrams(&settings, channels.values()));
        let settings_budget = settings.frame_budget_mb as u64 * 1_000_000;
        let hs = store
            .handsets()?
            .into_iter()
            .map(|h| (h.id.clone(), h))
            .collect();
        let people = store
            .people()?
            .into_iter()
            .map(|p| (p.assigned.id.clone(), p))
            .collect();
        let recorder = record::Writer::with_numbers(
            &dir,
            record::WRITER_QUEUE,
            log_name.clone(),
            store.numbers(),
        )?;
        // Each recording indexed from now on is analysed once written.
        #[cfg(feature = "opus")]
        let analyser = crate::analyse::Analyser::start(log_name.clone())?;
        #[cfg(feature = "opus")]
        store.on_indexed(analyser.queue());
        let hub = Arc::new(Hub {
            st: Mutex::new(State {
                channels,
                settings,
                next_sid: 1,
                next_call: 1,
                next_alert: 1,
                ..Default::default()
            }),
            records: Mutex::default(),
            hs: Mutex::new(hs),
            people: Mutex::new(people),
            signing_in: idn_web::limits::ConnSlots::new(usize::MAX, usize::MAX),
            budget: Arc::new(Budget::new(settings_budget)),
            enrols: Mutex::default(),
            store,
            recorder,
            clips,
            recordings_store,
            #[cfg(feature = "opus")]
            analyser,
            exporting: AtomicBool::new(false),
            transcripts: crate::transcripts::Transcripts::new(Default::default()),
            messages: Mutex::default(),
            admin: Mutex::default(),
            edits: Mutex::default(),
            settings_error: Mutex::new(settings_error),
            set_aside: Mutex::default(),
            dir,
            host: QueuedHost::wrap(host, log_name.clone()),
            log_name,
            users_checked: Mutex::new(Instant::now()),
            guest_audits: Mutex::default(),
            link_on,
            link_changed,
            datagrams_used,
            datagrams_dropped: AtomicU64::new(0),
            stream_sound_dropped: AtomicU64::new(0),
            data: Default::default(),
            origins: Mutex::default(),
            cleaner: Default::default(),
            expiring: Mutex::default(),
            panicked: idn_common::log::Troubles::new(),
        });
        // What the store has marked to send or remove is taken up now.
        if let Some(c) = &hub.clips {
            c.attach(Arc::downgrade(&hub));
        }
        #[cfg(feature = "opus")]
        hub.analyser.attach(Arc::downgrade(&hub));
        hub.transcripts.keeper().attach(Arc::downgrade(&hub));
        hub.take_up()?;
        Ok(hub)
    }

    /// The one export of recordings at a time: held by an export from its start until its
    /// file is sent and removed; none while another holds it. A host may hold it to keep
    /// exports off for a while (they answer 429 meanwhile).
    pub fn export_slot(self: &Arc<Hub>) -> Option<ExportSlot> {
        self.exporting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ExportSlot(self.clone()))
    }

    /// The sender of recordings to the site's bucket, and the reader of those put elsewhere.
    pub(crate) fn clips(&self) -> Option<&crate::clips::Clips> {
        self.clips.as_ref()
    }

    /// Recordings whose sound ends before their talk did or lacks a piece of it, since the
    /// start: the disk didn't take the file whole or in time, the recording reached the
    /// largest it may be, or the program had ended during the talk and the recording was
    /// listed at this start (each one kept is marked `cut_short`).
    pub fn recordings_cut_short(&self) -> u64 {
        self.recorder.cut_short()
    }

    /// The disk recordings are written to, while it is almost full and voice is on for the
    /// site (each is written there first, wherever it is kept after).
    pub fn recordings_disk_low(&self) -> Option<record::DiskLow> {
        self.recorder.disk_low()
    }

    /// How the recordings' store is doing: where they are kept and, with a bucket, those
    /// waiting to be sent, its last failure and those sent since the start.
    pub fn recordings_status(&self) -> crate::ClipStatus {
        match &self.clips {
            Some(c) => c.status(),
            None => crate::ClipStatus {
                store: self.recordings_store,
                waiting: 0,
                waiting_bytes: 0,
                last_error: None,
                uploaded: 0,
                delete_failed: 0,
                delete_waiting: 0,
            },
        }
    }

    /// Recording `id`'s frames from its object (on a thread that may wait): each packet
    /// timed from the samples before it.
    pub(crate) fn bucket_frames(
        &self,
        id: u64,
        at: &store::ClipAt,
    ) -> std::io::Result<Vec<(u32, Vec<u8>)>> {
        let c = self
            .clips
            .as_ref()
            .ok_or_else(|| crate::clips::not_open(at))?;
        let file = c.fetch_blocking(id, at)?;
        crate::ogg::packets(&file)
            .map(crate::ogg::timed)
            .map_err(|e| std::io::Error::other(format!("the bucket's copy: {e}")))
    }

    /// A client's sound datagram not taken: counted (no lock).
    pub(crate) fn datagram_dropped(&self) {
        self.datagrams_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Sound datagrams not taken since the start.
    pub fn datagrams_dropped(&self) -> u64 {
        self.datagrams_dropped.load(Ordering::Relaxed)
    }

    /// A client's sound packet on its stream past its rate: counted (no lock).
    pub(crate) fn stream_sound_dropped(&self) {
        self.stream_sound_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Sound packets on sessions' streams dropped past their rate since the start.
    pub fn stream_sounds_dropped(&self) -> u64 {
        self.stream_sound_dropped.load(Ordering::Relaxed)
    }

    /// As [`Voice::set_origins`](crate::Voice::set_origins).
    pub fn list_origins(&self, origins: &[String]) -> Result<(), String> {
        let list = origins
            .iter()
            .map(|o| crate::origin_form(o).ok_or_else(|| format!("not an origin: {o}")))
            .collect::<Result<Vec<_>, _>>()?;
        self.set_origins(list);
        Ok(())
    }

    /// Pages of these origins may use this Voice too, from now on ([`crate::origin_form`]).
    pub(crate) fn set_origins(&self, origins: Vec<String>) {
        *self.origins.lock_ok() = origins;
    }

    /// Whether `origin`, as a browser gives it, is on that list.
    pub(crate) fn origin_listed(&self, origin: &str) -> bool {
        crate::origin_form(origin).is_some_and(|o| self.origins.lock_ok().contains(&o))
    }

    pub fn settings(&self) -> Settings {
        self.st.lock_ok().settings.clone()
    }

    pub fn channels(&self) -> Vec<Channel> {
        self.st.lock_ok().channels.values().cloned().collect()
    }

    /// Whether `who` has the dispatch permission (§V.2).
    pub fn dispatch(&self, who: &Who) -> bool {
        is_dispatch(who, &self.st.lock_ok().settings)
    }

    /// Where Voice's QUIC is now; the offer's number, for [`Hub::clear_link_offer`].
    pub(crate) fn set_link_offer(&self, offer: Option<crate::link::LinkOffer>) -> u64 {
        // (Asked of the host before the lock is taken.)
        let outside = offer.as_ref().map(|_| self.host.link_addrs());
        let mut st = self.st.lock_ok();
        st.link_offer_id += 1;
        let mut changed = st.link_offer != offer;
        st.link_offer = offer;
        if let Some(o) = outside
            && st.link_outside != o
        {
            st.link_outside = o;
            changed = true;
        }
        if changed {
            self.link_changed.send_modify(|n| *n += 1);
        }
        st.link_offer_id
    }

    /// No QUIC offered, if offer `id` is still the one made last.
    pub(crate) fn clear_link_offer(&self, id: u64) {
        let mut st = self.st.lock_ok();
        if st.link_offer_id == id && st.link_offer.take().is_some() {
            self.link_changed.send_modify(|n| *n += 1);
        }
    }

    /// Done once the site's `link` setting is off (at once if it is).
    pub(crate) async fn link_off(&self) {
        let mut on = self.link_on.subscribe();
        let _ = on.wait_for(|on| !*on).await;
    }

    /// What `hello`'s `link` block says of QUIC, to watch for changes (§V.14): the
    /// setting turned on or off, the listener's offer made or gone.
    pub(crate) fn link_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.link_changed.subscribe()
    }

    /// Where Voice's QUIC is, while its listener runs and the site's `link` is on.
    pub fn link_offer(&self) -> Option<crate::link::LinkOffer> {
        let st = self.st.lock_ok();
        st.link_offer_now().filter(|_| st.settings.link)
    }

    /// Where the host's door is reached from outside, as last asked ([`Host::link_addrs`],
    /// each second while QUIC is offered): for [`crate::link::addrs_outside`].
    pub fn link_outside(&self) -> Vec<String> {
        self.st.lock_ok().link_outside.clone()
    }

    /// Asks the host where its door is reached from outside now ([`Host::link_addrs`]);
    /// changed while QUIC is offered, the sessions on the WebSocket are told.
    pub(crate) fn follow_link_addrs(&self) {
        if self.st.lock_ok().link_offer.is_none() {
            return;
        }
        let now = self.host.link_addrs();
        let mut st = self.st.lock_ok();
        if st.link_outside == now {
            return;
        }
        st.link_outside = now;
        if st.link_offer.is_some() {
            self.link_changed.send_modify(|n| *n += 1);
        }
    }
}

#[cfg(test)]
mod frame_tests {
    use super::frame;

    /// The bytes on the wire: kind, talker, channel, seq (little-endian), the packet.
    #[test]
    fn a_frames_bytes_are_as_clients_read_them() {
        let b = frame(3, 0x0102_0304, 0x0506_0708, 0x090A_0B0C, &[0xF8, 1, 2]);
        let want = [3, 4, 3, 2, 1, 8, 7, 6, 5, 0x0C, 0x0B, 0x0A, 9, 0xF8, 1, 2];
        assert_eq!(b, want);
        // One allocation, of its own size.
        assert_eq!(b.capacity(), want.len());
        assert_eq!(
            frame(2, 0, 0, 0, &[]),
            [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }
}
