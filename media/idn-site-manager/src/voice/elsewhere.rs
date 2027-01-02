//! Voice in a program of its own (`voice: "elsewhere"`, the program `idn-voice-server`): this
//! Site Manager answers what that one asks of the site ([`idn_voice_server::wire`] has the
//! calls), and tells phones where it last said it is.
//!
//! The calls have a port of their own on 127.0.0.1, over TLS, opened by a key made here at the
//! first start and written once to `voice/host.key`, this account's alone; the Site Manager
//! keeps its SHA-256 ([`KEPT`]). They are answered whether or not the LAN API or the link
//! component runs.
//!
//! The other way round, what comes under this Site Manager's `/voice` is passed on to the Voice
//! server ([`idn_voice_server::pass`]), and what its program asks of Voice is asked there
//! ([`Elsewhere::server`]).

use super::{FAILED, Here, Parts, Running, SiteHost, link_name, say_as, trouble};
use crate::link::server::sidecar::{VoiceElsewhere, VoiceHealth};
use axum::http::{HeaderMap, HeaderValue, header};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_open_protocol::trust::OptionScope;
use idn_open_protocol::trust::token::{NOT_BEFORE_PREFIX, REVOKED_PREFIX};
use idn_voice::data::{DataAnswer, DataFrom, DataReply, DataRequest, SessionEvent};
use idn_voice::{Host as _, LoginRefused};
use idn_voice_server::Say;
use idn_voice_server::asks::{Server, not_reached};
use idn_voice_server::remote::Clock;
use idn_voice_server::wire::{
    self, Became, Credential, Door, Forgot, LoginAsk, LoginNow, Loopback, Record, Records, Refused,
    Said, SaidOne, SessionIs, SiteNow, State, Taken, UserNow, What, Who, WhoAsk, WhoNow, Wire,
};
use idn_web::{Request, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// What is kept of the calls, in the Site Manager's folder: the key's SHA-256 and which
/// records were taken.
const KEPT: &str = "voice-host.json";
/// Where the Voice server last said it is, in the Site Manager's folder.
const HERE: &str = "voice-here.json";
/// The last record that goes to the broker or the event log as it is begun, in the Site
/// Manager's folder: one killed half way through a batch knows how far it was.
const BEGUN: &str = "voice-host-begun";
/// The folder of the calls' certificate, in the Site Manager's.
const CERT: &str = "voice-host";
/// The newest audit lines looked through at a queue's first records after a start, for those
/// taken and not remembered: a batch, and what else was audited since.
const LOOKED_THROUGH: usize = 1000;
/// The longest a record's detail is, its number among it (the audit cuts a longer one whole).
const DETAIL_MOST: usize = idn_web::audit::MAX_DETAIL - 256;
/// The most fields of a record's detail kept beside its number and time (the audit keeps 64).
const FIELDS_MOST: usize = 62;
/// The longest a call to the Voice server takes: one that writes to its store, and one its
/// program makes in passing.
pub(super) const WAITS: Duration = Duration::from_secs(30);
pub(super) const AT_ONCE: Duration = Duration::from_secs(2);
/// Answers of the site's program on their way to the Voice server at most.
const JOBS: usize = 4096;
/// Between two looks at whether the Voice server is heard.
const SEEN_EVERY: Duration = Duration::from_secs(1);
/// Not heard for this many of its own looks at the site (and some seconds at least), it
/// isn't reached.
const LOOKS_MISSED: u64 = 3;
const HEARD_MS: u64 = 15_000;
/// Not heard for this long it is a problem (`IDN_VOICE_SERVER_AWAY_S`).
const AWAY: Duration = Duration::from_secs(30);
/// How it is told when the Voice server isn't heard, once it was there.
const VOICE_AWAY: &str = "voice_away";
/// App data's limits before the Voice server has said the site's: Voice's own defaults.
const DATA: (Duration, usize) = (Duration::from_secs(10), 16 * 1024);
/// Queues whose last record is remembered: the Voice server gives its records a new one at each
/// start, and an older one's may still come (its file put back from a copy).
const QUEUES: usize = 64;

/// The part of a Site Manager that answers its Voice server. Dropped, it stops.
pub(crate) struct Elsewhere {
    host: SiteHost,
    say: Say,
    clock: Clock,
    /// The way to the Voice server.
    server: Arc<dyn Wire>,
    /// What is passed on to it.
    routes: axum::Router,
    /// Not heard for this long it is a problem.
    away: Duration,
    /// The site couldn't be read at the last look (said once).
    unread: AtomicBool,
    /// App data is handed to nobody any more: the Site Manager stops.
    data_off: AtomicBool,
    st: Mutex<St>,
    /// Records are taken one call after the other.
    taking: Mutex<()>,
    /// What a thread of its own asks of the Voice server, one after the other.
    jobs: SyncSender<Job>,
    to_do: Mutex<Option<Receiver<Job>>>,
    stop: Arc<AtomicBool>,
    serves: Mutex<Option<std::thread::JoinHandle<()>>>,
}

struct St {
    kept: KeptHere,
    here: Option<Here>,
    /// When this began, and when the Voice server was last heard since (Unix ms).
    since_ms: u64,
    heard_ms: Option<u64>,
    /// How it said it is, and that one's tag.
    state: Option<(State, String)>,
    /// The origins last set since this began ([`super::set_origins`]).
    origins: Option<Vec<String>>,
    /// Its being away was told.
    told_away: bool,
    /// The last record begun before this one ([`BEGUN`]): its queue and number.
    begun: Option<(String, u64)>,
    /// What an earlier Site Manager may have taken of each queue met since this one began.
    doubts: HashMap<String, Arc<Doubt>>,
}

/// What the thread asks.
enum Job {
    /// This Site Manager is there: ask it now.
    Look,
    /// The program's answer to a request of app data.
    Answer {
        request: String,
        answer: Result<DataAnswer, Refusal>,
    },
}

/// What a Site Manager killed while it took records had taken of a queue. (It holds for all
/// that comes of the queue: the same records may come in other batches than before.)
struct Doubt {
    /// Its records in the audit's newest lines.
    audited: HashSet<String>,
    /// The last one begun that isn't the audit's.
    begun: u64,
}

impl Doubt {
    /// Whether record `r`, known as `id`, was taken. (An SOS that was only begun comes again:
    /// it has a number of its own, and is never left out.)
    fn taken(&self, id: &str, r: &Record) -> bool {
        match &r.what {
            What::Audit { .. } => self.audited.contains(id),
            What::Publish { topic, body, .. } if idn_voice::hub::is_sos(topic, body) => {
                r.seq < self.begun
            }
            What::Publish { .. } | What::Event { .. } => r.seq <= self.begun,
        }
    }
}

/// What [`KEPT`] holds.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct KeptHere {
    key_sha256: String,
    /// The number of the last record taken of each queue, the queue used last at the end.
    taken: Vec<(String, u64)>,
}

/// One try at it ([`super::Kept`] makes them).
pub(super) fn start(parts: Parts) -> io::Result<Running> {
    let e = Elsewhere::open(parts)?;
    e.serve()?;
    Ok(Running::Elsewhere(e))
}

impl Elsewhere {
    /// With its key made and what was kept read; nothing is served yet.
    pub(super) fn open(parts: Parts) -> io::Result<Arc<Elsewhere>> {
        let server = Loopback::to_server(parts.dir.join("voice"));
        Elsewhere::open_to(parts, Arc::new(server), Arc::new(idn_common::epoch::millis))
    }

    /// [`open`](Self::open), its Voice server asked over `server`.
    fn open_to(
        mut parts: Parts,
        server: Arc<dyn Wire>,
        clock: Clock,
    ) -> io::Result<Arc<Elsewhere>> {
        // (The Voice server has a door of its own.)
        parts.door = None;
        let say = say_as(parts.log_name.clone());
        if parts.recordings.location().is_some() {
            say(
                "the Voice server keeps recordings on this machine: the storage location set \
                 for them is used by a Voice in this process alone",
            );
        }
        let dir = parts.dir.clone();
        idn_common::fsutil::private_dir(&dir.join("voice"))?;
        let anew = |e: io::Error| say(&format!("{e}; made anew"));
        let mut kept: KeptHere = idn_common::fsutil::load_json(&dir.join(KEPT))
            .unwrap_or_else(|e| {
                anew(e);
                None
            })
            .unwrap_or_default();
        let here: Option<Here> =
            idn_common::fsutil::load_json(&dir.join(HERE)).unwrap_or_else(|e| {
                anew(e);
                None
            });
        if let Some(sha) = new_key(&dir, &kept.key_sha256)? {
            kept.key_sha256 = sha;
            write(&dir, KEPT, &kept)?;
        }
        let (jobs, to_do) = sync_channel(JOBS);
        let since_ms = clock();
        let begun = std::fs::read_to_string(dir.join(BEGUN)).unwrap_or_default();
        let begun = begun
            .split_once(' ')
            .and_then(|(q, n)| Some((q.to_owned(), n.trim().parse().ok()?)));
        Ok(Arc::new(Elsewhere {
            host: SiteHost(parts, Default::default()),
            say,
            clock,
            server,
            routes: idn_voice_server::pass::router(dir.join("voice")),
            away: away_after(),
            unread: AtomicBool::new(false),
            data_off: AtomicBool::new(false),
            st: Mutex::new(St {
                kept,
                here,
                since_ms,
                heard_ms: None,
                state: None,
                origins: None,
                told_away: false,
                begun,
                doubts: HashMap::new(),
            }),
            taking: Mutex::new(()),
            jobs,
            to_do: Mutex::new(Some(to_do)),
            stop: Arc::default(),
            serves: Mutex::new(None),
        }))
    }

    /// Its port on 127.0.0.1 opened, and written where the Voice server looks for it.
    fn serve(self: &Arc<Self>) -> io::Result<()> {
        let (tls, cert_sha256) = idn_web::self_signed(
            &self.dir().join(CERT),
            "IDN Site Manager (for its Voice server)",
        )?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let door = Door {
            addr: listener.local_addr()?,
            cert_sha256,
        };
        let me = Arc::downgrade(self);
        let gate: idn_web::Gate = {
            let me = me.clone();
            Arc::new(move |r: &Request| me.upgrade().is_some_and(|e| e.refused(r).is_none()))
        };
        let served = idn_web::Server {
            tls: Some(tls),
            large: &[(wire::PREFIX, wire::BODY_MOST)],
            gate: Some(gate),
        }
        .start(
            listener,
            Arc::new(move |r: Request| answer(&me, &r)),
            self.stop.clone(),
        )?;
        *self.serves.lock_ok() = Some(served);
        let text = serde_json::to_vec(&door).map_err(io::Error::other)?;
        idn_common::fsutil::write_private(&self.dir().join("voice").join(wire::DOOR_FILE), &text)?;
        if let Some(to_do) = self.to_do.lock_ok().take() {
            let (me, server) = (Arc::downgrade(self), self.server.clone());
            std::thread::Builder::new()
                .name("idn-voice-asks".into())
                .spawn(move || works(&me, &*server, &to_do))?;
        }
        // (One that runs takes this Site Manager for away until its next look.)
        self.job(Job::Look);
        Ok(())
    }

    fn job(&self, j: Job) {
        // (Full, or its thread gone: a request's answer is as one that never came.)
        let _ = self.jobs.try_send(j);
    }

    /// The Voice server as it is asked, each call `within` that long.
    pub(super) fn server(&self, within: Duration) -> Server<'_> {
        Server::new(&*self.server, within)
    }

    /// The routes to mount at `/voice`: what comes there is passed on.
    pub(super) fn routes(&self) -> axum::Router {
        self.routes.clone()
    }

    /// What this Site Manager starts Voice with.
    pub(super) fn options(&self) -> idn_voice::model::StartOptions {
        self.host.0.options
    }

    /// Voice's addresses at the site's public ones.
    pub(super) fn public_urls(&self) -> Vec<String> {
        self.host.public_urls()
    }

    /// [`super::set_origins`]: remembered for a Voice server started later.
    pub(super) fn set_origins(&self, origins: &[String], by: &str) -> Result<(), Refusal> {
        self.server(WAITS).origins(origins, by)?;
        self.st.lock_ok().origins = Some(origins.to_vec());
        Ok(())
    }

    /// App data is handed to nobody from now on.
    pub(super) fn data_off(&self) {
        self.data_off.store(true, Ordering::Relaxed);
    }

    /// Since when it isn't heard, in ms; from this start when it wasn't since.
    fn silent_ms(&self, st: &St) -> u64 {
        (self.clock)().saturating_sub(st.heard_ms.unwrap_or(st.since_ms))
    }

    fn reached(&self, st: &St) -> bool {
        let every = st.state.as_ref().map_or(0, |(s, _)| s.refresh_s);
        let most = every.saturating_mul(1000 * LOOKS_MISSED).max(HEARD_MS);
        st.heard_ms.is_some() && self.silent_ms(st) <= most
    }

    /// It was there once, in this run or one before, and isn't heard for longer than a restart
    /// takes.
    fn is_away(&self, st: &St) -> bool {
        let most = u64::try_from(self.away.as_millis()).unwrap_or(u64::MAX);
        let ever = st.heard_ms.is_some() || st.here.is_some();
        ever && !self.reached(st) && self.silent_ms(st) >= most
    }

    /// For the health.
    pub(super) fn health(&self) -> VoiceElsewhere {
        let st = self.st.lock_ok();
        VoiceElsewhere {
            reached: self.reached(&st),
            heard_ms: st.heard_ms,
        }
    }

    /// What is wrong with it now ([`trouble`]): `voice_away`, or what it says itself.
    pub(super) fn trouble(&self) -> Option<&'static str> {
        let st = self.st.lock_ok();
        if self.is_away(&st) {
            return Some(VOICE_AWAY);
        }
        let known = [trouble::NOT_STARTED, trouble::NO_HTTPS, trouble::NO_LINK];
        let said = st.state.as_ref()?.0.error.as_deref()?;
        known.into_iter().find(|k| *k == said)
    }

    /// When its Voice that couldn't start is tried again.
    pub(super) fn retry_at_ms(&self) -> Option<u64> {
        let st = self.st.lock_ok();
        let at = st.state.as_ref()?.0.retry_at_ms?;
        (self.reached(&st) && at > (self.clock)()).then_some(at)
    }

    /// How its Voice keeps what it keeps, as it last said; `None` while it isn't heard.
    pub(super) fn voice_health(&self) -> Option<VoiceHealth> {
        let st = self.st.lock_ok();
        if !self.reached(&st) {
            return None;
        }
        st.state.as_ref()?.0.health.clone()
    }

    /// [`Found::data_limits`](super::Found::data_limits).
    pub(super) fn data_limits(&self) -> Result<(Duration, usize), Refusal> {
        let st = self.st.lock_ok();
        if !self.reached(&st) {
            return Err(not_reached());
        }
        Ok(match &st.state {
            Some((s, _)) if s.data_timeout_s > 0 => (
                Duration::from_secs(s.data_timeout_s.into()),
                s.data_max_bytes as usize,
            ),
            _ => DATA,
        })
    }

    /// Into the site's event log: it isn't heard any more, or is again. (Every second or so.)
    fn see(&self) {
        let away = {
            let mut st = self.st.lock_ok();
            let away = self.is_away(&st);
            if away == st.told_away {
                return;
            }
            st.told_away = away;
            away
        };
        let (level, text, fields) = match away {
            true => (
                "error",
                "the Voice server (idn-voice-server) isn't heard: is it running?",
                json!({"part": "away"}),
            ),
            false => (
                "ok",
                "the Voice server is heard again",
                json!({"part": "away", "over": true}),
            ),
        };
        (self.say)(text);
        if let Some(j) = &self.host.0.journal {
            j.emit(FAILED, level, text, fields);
        }
    }

    /// The Site Manager's folder.
    fn dir(&self) -> &Path {
        &self.host.0.dir
    }

    /// Where the Voice server last said it is; `None`: it never did.
    pub(super) fn here(&self) -> Option<Here> {
        self.st.lock_ok().here.clone()
    }

    /// Why a call isn't answered: not from this machine, or without the key.
    fn refused(&self, r: &Request) -> Option<Response> {
        if !r.peer.to_canonical().is_loopback() {
            return Some(Response::json_err(
                "403 Forbidden",
                "only this machine's Voice server may ask this",
            ));
        }
        let given = r
            .header("authorization")
            .and_then(|a| a.strip_prefix("Bearer "))
            .unwrap_or("");
        let want = self.st.lock_ok().kept.key_sha256.clone();
        // (Their SHA-256 compared, in constant time: nothing is told of the key by how long
        // it takes.)
        let good = !given.is_empty()
            && idn_open_protocol::trust::proto::same_secret(
                sha256(given).as_bytes(),
                want.as_bytes(),
            );
        (!good).then(|| {
            Response::json_err("401 Unauthorized", "not the Voice server's key (host.key)")
        })
    }

    /// The answer to one call.
    pub(super) fn answer(&self, r: &Request) -> Response {
        if let Some(no) = self.refused(r) {
            return no;
        }
        self.st.lock_ok().heard_ms = Some((self.clock)());
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", wire::SITE) => match self.site() {
                Ok(s) => {
                    self.unread.store(false, Ordering::Relaxed);
                    json(&s)
                }
                Err(e) => {
                    if !self.unread.swap(true, Ordering::Relaxed) {
                        (self.say)(&format!("the Voice server isn't told of the site now: {e}"));
                    }
                    Response::json_err(
                        "503 Service Unavailable",
                        "the site can't be read now (the Site Manager's log says why)",
                    )
                }
            },
            ("POST", wire::WHO) => with(r, |ask: WhoAsk| {
                let who = ask.ask.iter().map(|c| self.whose(c)).collect();
                json(&WhoNow { who })
            }),
            ("POST", wire::LOGIN) => with(r, |ask: LoginAsk| json(&self.login(&ask))),
            ("POST", wire::RECORDS) => with(r, |all: Records| {
                json(&Taken {
                    taken: self.take(all),
                })
            }),
            ("POST", wire::HERE) => with(r, |here: Here| self.is_at(here)),
            ("POST", wire::STATE) => with(r, |s: State| {
                let tag = s.tag();
                self.st.lock_ok().state = Some((s, tag));
                nothing()
            }),
            ("POST", wire::DATA) => with(r, |all: Said| self.said(all)),
            ("POST", wire::FORGOT) => with(r, |f: Forgot| self.forgot(&f.names)),
            _ => Response::json_err("404 Not Found", "no such call"),
        }
    }

    /// The site as it is now. An error when its users can't be read and never were: an empty
    /// list would sign everybody out.
    fn site(&self) -> io::Result<SiteNow> {
        let a = &self.host.0.authority;
        let users = self.host.users();
        if self.host.1.lock_ok().users.is_none() {
            return Err(io::Error::other("its users can't be read"));
        }
        let users = users
            .into_iter()
            .map(|u| UserNow {
                stamp: self.host.password_stamp(&u.name),
                user: u.into(),
            })
            .collect();
        let marks = a
            .options()
            .entries()
            .into_iter()
            .filter(|(scope, k, _)| {
                *scope == OptionScope::Site
                    && (k.starts_with(NOT_BEFORE_PREFIX) || k.starts_with(REVOKED_PREFIX))
            })
            .map(|(_, k, v)| (k, v))
            .collect();
        // (Its own link is at the names the site's door is, with its own port.)
        let mut link_hosts: Vec<String> = Vec::new();
        for at in self.host.link_addrs() {
            let host = idn_common::net::split_host(&at).0;
            if !host.is_empty() && !link_hosts.iter().any(|h| h == host) {
                link_hosts.push(host.to_owned());
            }
        }
        let (here, state, origins) = {
            let st = self.st.lock_ok();
            (
                st.here.as_ref().map(Here::tag),
                st.state.as_ref().map(|(_, tag)| tag.clone()),
                st.origins.clone(),
            )
        };
        Ok(SiteNow {
            site: a.site_id(),
            ca_public: idn_common::hex::hex(&a.ca_public()),
            link_name: link_name(a),
            options: self.options(),
            users,
            marks,
            // (What comes there is passed on.)
            public_urls: self.host.public_urls(),
            link_hosts,
            origins,
            forget: super::forgets_owed(self.dir())?,
            here,
            state,
        })
    }

    /// App data of people's sessions, to the site's program; its answers go back as a job
    /// each.
    fn said(&self, all: Said) -> Response {
        let off = self.data_off.load(Ordering::Relaxed);
        let host = self.host.0.data.as_ref().filter(|_| !off);
        for one in all.said {
            match one {
                SaidOne::Session { what, who } => {
                    if let Some(host) = host {
                        let what = match what {
                            Became::Started => SessionEvent::Started,
                            Became::Resumed => SessionEvent::Resumed,
                            Became::Ended => SessionEvent::Ended,
                        };
                        host.session(what, whose(who));
                    }
                }
                SaidOne::Delivery(d) => {
                    if let Some(host) = host {
                        host.delivered(d);
                    }
                }
                SaidOne::Request {
                    request,
                    from,
                    id,
                    topic,
                    payload,
                } => {
                    let jobs = self.jobs.clone();
                    let reply = DataReply::to(move |answer| {
                        let _ = jobs.try_send(Job::Answer { request, answer });
                    });
                    let asked = DataRequest {
                        from: whose(from),
                        id,
                        topic,
                        payload,
                    };
                    match host {
                        Some(host) => host.request(asked, reply),
                        None => {
                            reply.refuse(Code::NotRunning.why("no program is listening"));
                        }
                    }
                }
            }
        }
        nothing()
    }

    /// Whose a credential is, asked of the site as a request that carries it would be.
    fn whose(&self, c: &Credential) -> Who {
        let (name, value) = match c {
            Credential::Cookie(v) => (
                header::COOKIE,
                format!("{}={v}", idn_web::guard::SITE.session()),
            ),
            Credential::Bearer(v) => (header::AUTHORIZATION, format!("Bearer {v}")),
        };
        let Ok(value) = HeaderValue::from_str(&value) else {
            return Who::default();
        };
        let mut h = HeaderMap::new();
        h.insert(name, value);
        Who {
            user: self.host.session_user(&h).map(Into::into),
            program: matches!(c, Credential::Bearer(_)) && self.host.is_program(&h),
            holds: self.host.still_signed_in(&h),
        }
    }

    fn login(&self, ask: &LoginAsk) -> LoginNow {
        match self.host.login(&ask.name, &ask.password, ask.from) {
            Ok(u) => {
                let owed = super::forgets_owed(self.dir());
                LoginNow {
                    // (Can't be told: asked for, to be safe.)
                    forget: owed.map_or(true, |names| names.contains(&u.name)),
                    user: Some(UserNow {
                        stamp: self.host.password_stamp(&u.name),
                        user: u.into(),
                    }),
                    refused: None,
                }
            }
            Err(e) => LoginNow {
                user: None,
                refused: Some(match e {
                    LoginRefused::Wrong => Refused::Wrong,
                    LoginRefused::TooMany => Refused::TooMany,
                    LoginRefused::Busy => Refused::Busy,
                }),
                forget: false,
            },
        }
    }

    /// What may have been taken of `queue` by a Site Manager killed before it could remember
    /// it: looked up at the first of its records since the start.
    fn doubt(&self, queue: &str) -> Arc<Doubt> {
        let begun = {
            let st = self.st.lock_ok();
            if let Some(d) = st.doubts.get(queue) {
                return d.clone();
            }
            let of = st.begun.as_ref().filter(|(q, _)| q == queue);
            of.map_or(0, |(_, n)| *n)
        };
        let ours = format!("{queue}:");
        let lines = self.host.0.users.audit_store().newest(LOOKED_THROUGH);
        let of = |l: &serde_json::Value| {
            let record = l["detail"]["record"].as_str()?;
            record.starts_with(&ours).then(|| record.to_owned())
        };
        let d = Arc::new(Doubt {
            audited: lines.iter().filter_map(of).collect(),
            begun,
        });
        let mut st = self.st.lock_ok();
        st.doubts.insert(queue.to_owned(), d.clone());
        d
    }

    /// Record `seq` of `queue`, not the audit's, is begun. (Not waited for on the disk: this
    /// outlives the program killed, and after a power cut the last ones come again.)
    fn begins(&self, queue: &str, seq: u64) {
        let _ = std::fs::write(self.dir().join(BEGUN), format!("{queue} {seq}"));
    }

    /// The records taken that weren't yet, in order; the number of the last one there is. Each
    /// is taken once, whenever this program is killed: an audit record says in its detail
    /// which it is (`record`), and is on disk before its number is remembered as taken; the
    /// others are remembered as they are begun. Without any it is asked whether records are
    /// taken now: answered as late as one would be, and nothing is changed.
    fn take(&self, all: Records) -> u64 {
        let _one = self.taking.lock_ok();
        let queue = all.queue;
        let before = {
            let st = self.st.lock_ok();
            let known = st.kept.taken.iter().find(|(q, _)| *q == queue);
            known.map_or(0, |(_, n)| *n)
        };
        if all.records.is_empty() {
            // (Waits for the audit's lines to be written.)
            self.host.0.users.audit_store().newest(1);
            return before;
        }
        let mut last = before;
        let doubt = self.doubt(&queue);
        let now = (self.clock)();
        for r in all.records {
            if r.seq <= last {
                continue;
            }
            last = r.seq;
            let id = format!("{queue}:{}", r.seq);
            if doubt.taken(&id, &r) {
                continue;
            }
            match r.what {
                What::Audit {
                    who,
                    action,
                    detail,
                } => {
                    // (The audit's own time is that of the hand-over.)
                    let waited = now.saturating_sub(r.at_ms) > idn_voice_server::remote::WAITED_MS;
                    let detail = detail_with(detail, &id, waited.then_some(r.at_ms));
                    self.host.audit(&who, &action, detail);
                }
                What::Publish {
                    topic,
                    body,
                    retain,
                } => {
                    self.begins(&queue, r.seq);
                    self.host.publish(&topic, &body, retain);
                }
                What::Event {
                    level,
                    text,
                    fields,
                } => {
                    self.begins(&queue, r.seq);
                    if let Some(j) = &self.host.0.journal {
                        j.emit(FAILED, &level, &text, fields);
                    }
                }
            }
        }
        if last > before {
            // (What was audited is written before it is remembered as taken.)
            self.host.0.users.audit_store().newest(1);
            let kept = {
                let st = &mut *self.st.lock_ok();
                let taken = &mut st.kept.taken;
                taken.retain(|(q, _)| *q != queue);
                taken.push((queue, last));
                let over = taken.len().saturating_sub(QUEUES);
                taken.drain(..over);
                st.doubts
                    .retain(|q, _| taken.iter().any(|(kept, _)| kept == q));
                st.kept.clone()
            };
            if let Err(e) = write(self.dir(), KEPT, &kept) {
                (self.say)(&format!(
                    "{KEPT}: {e}; records of the Voice server may come twice after a restart"
                ));
            }
        }
        last
    }

    fn is_at(&self, here: Here) -> Response {
        let kept = write(self.dir(), HERE, &here);
        if let Err(e) = kept {
            (self.say)(&format!(
                "{HERE}: {e}; a restart knows where Voice is once its server says so again"
            ));
        }
        let before = self.st.lock_ok().here.replace(here);
        if before.is_none() {
            (self.say)("the Voice server has said where it is");
        }
        nothing()
    }

    fn forgot(&self, names: &[String]) -> Response {
        for name in names {
            if let Err(e) = super::forget_done(self.dir(), name) {
                (self.say)(&format!("removed user {name} still to be forgotten: {e}"));
                return Response::json_err("503 Service Unavailable", "it can't be kept now");
            }
        }
        nothing()
    }
}

impl Drop for Elsewhere {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.serves.lock_ok().take() {
            // (The last of it may be let go in a call it answers.)
            if t.thread().id() != std::thread::current().id() && !answers_now() {
                let _ = t.join();
            }
        }
    }
}

thread_local! {
    /// This thread answers a call now.
    static ANSWERS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn answers_now() -> bool {
    ANSWERS.with(std::cell::Cell::get)
}

/// The thread that asks the Voice server, one thing after the other, until the Site Manager's
/// part of it ends.
fn works(me: &Weak<Elsewhere>, server: &dyn Wire, to_do: &Receiver<Job>) {
    loop {
        match to_do.recv_timeout(SEEN_EVERY) {
            Ok(j) => asks(server, j),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // (Held for a moment only, never while the Voice server is waited for.)
        let Some(e) = me.upgrade() else { return };
        e.see();
    }
}

/// One job done. (A Voice server that isn't there asks by itself as it starts, and its
/// sessions have heard that no answer came.)
fn asks(server: &dyn Wire, j: Job) {
    let server = Server::new(server, WAITS);
    let _ = match j {
        Job::Look => server.look(),
        Job::Answer { request, answer } => server.answer(&request, answer),
    };
}

/// How long the Voice server isn't heard before it is a problem.
fn away_after() -> Duration {
    idn_common::switches::value("IDN_VOICE_SERVER_AWAY_S")
        .and_then(|v| v.trim().parse().ok())
        .map_or(AWAY, Duration::from_secs)
}

/// An audit record's detail with the record's `id` in it, and when it happened if that was a
/// while ago. (One too long for the audit, or of too many fields, is cut here as there, its `id`
/// kept.)
fn detail_with(detail: serde_json::Value, id: &str, happened_ms: Option<u64>) -> serde_json::Value {
    let bytes = detail.to_string().len();
    let mut out = match detail {
        _ if bytes > DETAIL_MOST => json!({"cut": true, "bytes": bytes}),
        serde_json::Value::Object(d) => {
            serde_json::Value::Object(d.into_iter().take(FIELDS_MOST).collect())
        }
        serde_json::Value::Null => json!({}),
        other => json!({ "detail": other }),
    };
    out["record"] = id.into();
    if let Some(at) = happened_ms {
        out["happened_ms"] = at.into();
    }
    out
}

fn whose(s: SessionIs) -> DataFrom {
    DataFrom {
        key: s.key,
        session: s.session,
        name: s.name,
    }
}

fn answer(e: &Weak<Elsewhere>, r: &Request) -> Response {
    ANSWERS.with(|a| a.set(true));
    let out = match e.upgrade() {
        Some(e) => e.answer(r),
        None => Response::json_err("503 Service Unavailable", "the Site Manager is stopping"),
    };
    ANSWERS.with(|a| a.set(false));
    out
}

/// The key in Voice's folder kept when it is the one whose SHA-256 is `kept`; else a new one
/// written there, and its SHA-256.
fn new_key(dir: &Path, kept: &str) -> io::Result<Option<String>> {
    let path: PathBuf = dir.join("voice").join(wire::KEY_FILE);
    let there = match idn_common::fsutil::read_private(&path) {
        Ok(k) => String::from_utf8_lossy(&k).trim().to_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    };
    if !there.is_empty() && sha256(&there) == kept {
        return Ok(None);
    }
    let key = idn_open_protocol::random::token_hex(32);
    idn_common::fsutil::write_private(&path, key.as_bytes())?;
    Ok(Some(sha256(&key)))
}

fn sha256(text: &str) -> String {
    idn_open_protocol::hash::sha256_hex(text.as_bytes())
}

fn write(dir: &Path, file: &str, v: &impl Serialize) -> io::Result<()> {
    let text = serde_json::to_vec(v).map_err(io::Error::other)?;
    idn_common::fsutil::write_private(&dir.join(file), &text)
}

/// `f` given the call's body; one that isn't what the call takes: 400.
fn with<T: DeserializeOwned>(r: &Request, f: impl FnOnce(T) -> Response) -> Response {
    match serde_json::from_slice(&r.body) {
        Ok(v) => f(v),
        // (Without the parser's text: it may quote a password.)
        Err(_) => Response::json_err("400 Bad Request", "a body this call doesn't take"),
    }
}

fn json(v: &impl Serialize) -> Response {
    match serde_json::to_vec(v) {
        Ok(b) => Response::json(b),
        Err(_) => Response::json_err("500 Internal Server Error", "no answer could be made"),
    }
}

fn nothing() -> Response {
    Response::json("{}")
}

#[cfg(test)]
mod tests;
