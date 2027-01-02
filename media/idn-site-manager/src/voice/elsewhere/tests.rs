//! The two ends of Voice in a program of its own, in one process and in pretend time: what
//! the Voice server's [`Remote`] asks goes straight to the Site Manager's part here, which is
//! taken away and put back as at a restart.

use super::super::tests::{authority_in, parts_on};
use super::super::{Asked, Found, Kept, Running, info};
use super::{Elsewhere, VoiceElsewhere};
use crate::users::{Role, Users};
use axum::http::HeaderMap;
use idn_authority::Authority;
use idn_common::code::Code;
use idn_common::sync::LockOk as _;
use idn_common::testing::TempDir;
use idn_open_protocol::trust::token::Scope;
use idn_voice::{Host as _, LoginRefused, Voice, VoiceConfig};
use idn_voice_server::here::{Features, Here, Https, Link};
use idn_voice_server::remote::{Clocks, Now};
use idn_voice_server::wire::{self, Loopback, State, Wire};
use idn_voice_server::{Remote, SiteSettings};
use idn_web::{Request, Response};
use serde_json::{Value, json};
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The site's program's key.
const PROGRAM: &str = "the-program-s-key";

/// The way from the Voice server to a Site Manager that may be away.
#[derive(Clone)]
struct Line {
    /// Voice's folder, where the key is.
    dir: PathBuf,
    there: Arc<Mutex<Option<Arc<Elsewhere>>>>,
    /// Its answers to handed over records are lost on their way.
    lossy: Arc<AtomicBool>,
    /// Calls with this in them fail, the way open or not.
    fails: Arc<Mutex<Option<String>>>,
    /// Done once, while the next call that fails so is under way.
    during: Arc<Mutex<Option<Meanwhile>>>,
    /// Calls that hand over records, or ask whether any are taken.
    handed: Arc<AtomicU64>,
}

/// What happens while a call is under way.
type Meanwhile = Box<dyn FnOnce() + Send>;

impl Wire for Line {
    fn ask(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        _: Duration,
    ) -> io::Result<(u16, Vec<u8>)> {
        let away = || io::Error::new(io::ErrorKind::ConnectionRefused, "nobody there");
        if path == wire::RECORDS {
            self.handed.fetch_add(1, Ordering::Relaxed);
        }
        let sm = self.there.lock_ok().clone().ok_or_else(away)?;
        let fails = self.fails.lock_ok().clone();
        if let Some(what) = fails.as_deref() {
            let said = String::from_utf8_lossy(body.unwrap_or(b""));
            if path == what || said.contains(what) {
                let during = self.during.lock_ok().take();
                if let Some(during) = during {
                    during();
                }
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer in time"));
            }
        }
        let key = std::fs::read_to_string(self.dir.join(wire::KEY_FILE))?;
        let local = IpAddr::from([127, 0, 0, 1]);
        let r = sm.answer(&request(
            method,
            path,
            body.unwrap_or(b""),
            Some(&key),
            local,
        ));
        if path == wire::RECORDS && self.lossy.load(Ordering::Relaxed) {
            return Err(away());
        }
        Ok((status(&r), r.body))
    }
}

/// The way from the Site Manager to a Voice server that says the same to everything, or isn't
/// there.
#[derive(Clone, Default)]
struct Back {
    says: Arc<Mutex<Option<Value>>>,
}

impl Wire for Back {
    fn ask(&self, _: &str, _: &str, _: Option<&[u8]>, _: Duration) -> io::Result<(u16, Vec<u8>)> {
        let says = self.says.lock_ok().clone();
        let gone = || io::Error::new(io::ErrorKind::ConnectionRefused, "nobody there");
        Ok((200, says.ok_or_else(gone)?.to_string().into_bytes()))
    }
}

fn request(method: &str, path: &str, body: &[u8], key: Option<&str>, peer: IpAddr) -> Request {
    let headers = key.map(|k| ("authorization".to_owned(), format!("Bearer {k}")));
    Request {
        method: method.into(),
        path: path.into(),
        query: String::new(),
        headers: headers.into_iter().collect(),
        body: body.to_vec(),
        peer,
        tls: true,
    }
}

fn status(r: &Response) -> u16 {
    r.status[..3].parse().unwrap()
}

/// What came into the site's audit.
type Audited = Arc<Mutex<Vec<(String, String, Value)>>>;
/// What came onto the site's broker.
type Published = Arc<Mutex<Vec<(String, Value)>>>;

/// A site with its Site Manager and what its Voice server is made of.
struct Site {
    dir: TempDir,
    a: Authority,
    users: Arc<Users>,
    line: Line,
    back: Back,
    /// Pretend time (Unix ms).
    now: Arc<AtomicU64>,
    /// The Voice server's log.
    said: Arc<Mutex<Vec<String>>>,
    audited: Audited,
    published: Published,
    /// The site's event log, where a test looks at it.
    journal: Option<crate::journal::Journal>,
    /// The program's key is no longer one of the site's.
    revoked: Arc<AtomicBool>,
}

impl Site {
    /// With the operator `ann` and the operator `bob`, its Site Manager there.
    fn new(name: &str) -> Site {
        let dir = TempDir::new(name);
        let a = authority_in(&dir);
        let sm = dir.join("sm");
        std::fs::create_dir_all(sm.join("voice")).unwrap();
        let users = Arc::new(Users::new(&sm, None));
        for name in ["ann", "bob"] {
            users
                .set(name, Some("a long password"), Some(Role::Operator))
                .unwrap();
        }
        let site = Site {
            a,
            users,
            line: Line {
                dir: sm.join("voice"),
                there: Arc::default(),
                lossy: Arc::default(),
                fails: Arc::default(),
                during: Arc::default(),
                handed: Arc::default(),
            },
            back: Back::default(),
            now: Arc::new(AtomicU64::new(idn_common::epoch::millis())),
            said: Arc::default(),
            audited: Arc::default(),
            published: Arc::default(),
            journal: None,
            revoked: Arc::default(),
            dir,
        };
        site.sm_back();
        site
    }

    fn folder(&self) -> PathBuf {
        self.dir.join("sm")
    }

    fn parts(&self) -> super::Parts {
        let (audited, users) = (self.audited.clone(), self.users.clone());
        let (published, revoked) = (self.published.clone(), self.revoked.clone());
        super::Parts {
            users: self.users.clone(),
            caller: Some(Arc::new(move |h: &HeaderMap| {
                let good = idn_web::bearer(h) == Some(PROGRAM) && !revoked.load(Ordering::Relaxed);
                good.then(|| (Role::Admin, "key:link".to_owned()))
            })),
            audit: Arc::new(move |who: &str, what: &str, detail: Value| {
                users.audit(who, "", what, &detail, None);
                audited
                    .lock_ok()
                    .push((who.to_owned(), what.to_owned(), detail));
            }),
            notices: Some(Arc::new(move |topic: &str, body: &Value| {
                published.lock_ok().push((topic.to_owned(), body.clone()));
            })),
            journal: self.journal.clone(),
            public_urls: Some(Arc::new(|| {
                vec![
                    "idn://hub.example.com:29206".to_owned(),
                    "wss://hub.example.com/idn/link".to_owned(),
                ]
            })),
            door_addrs: Some(Arc::new(|| {
                vec![
                    "hub.example.com:29206".to_owned(),
                    "hub.example.com:40000".to_owned(),
                    "[2001:db8::7]:29206".to_owned(),
                ]
            })),
            ..parts_on(&self.folder(), &self.a, (true, None), &Arc::default())
        }
    }

    /// The Site Manager started (again).
    fn sm_back(&self) {
        let now = self.now.clone();
        let clock = Arc::new(move || now.load(Ordering::Relaxed));
        let sm = Elsewhere::open_to(self.parts(), Arc::new(self.back.clone()), clock).unwrap();
        *self.line.there.lock_ok() = Some(sm);
    }

    fn sm_away(&self) {
        self.line.there.lock_ok().take();
    }

    fn sm(&self) -> Arc<Elsewhere> {
        self.line.there.lock_ok().clone().unwrap()
    }

    /// The Voice server's end started (again) on what is on disk.
    fn remote(&self, away: Option<Duration>) -> Remote {
        let now = self.now.clone();
        let set = SiteSettings {
            away,
            ..Default::default()
        };
        let clock = Arc::new(move || now.load(Ordering::Relaxed));
        self.remote_as(set, Clocks::both(clock))
    }

    fn remote_as(&self, set: SiteSettings, clocks: Clocks) -> Remote {
        let said = self.said.clone();
        Remote::open(
            &self.line.dir,
            Box::new(self.line.clone()),
            set,
            clocks,
            Arc::new(move |l: &str| said.lock_ok().push(l.to_owned())),
            Vec::new(),
        )
    }

    /// Calls with `what` in them fail from now on; `None`: none does.
    fn fails(&self, what: Option<&str>) {
        *self.line.fails.lock_ok() = what.map(str::to_owned);
    }

    fn later(&self, s: u64) {
        self.now.fetch_add(s * 1000, Ordering::Relaxed);
    }

    /// What the Site Manager says of the site now, as the Voice server reads it.
    fn site_now(&self) -> Value {
        let within = Duration::from_secs(1);
        let (status, body) = self.line.ask("GET", wire::SITE, None, within).unwrap();
        assert_eq!(status, 200);
        serde_json::from_slice(&body).unwrap()
    }

    /// What was audited, in order.
    fn actions(&self) -> Vec<String> {
        let got = self.audited.lock_ok();
        got.iter().map(|(_, what, _)| what.clone()).collect()
    }

    /// A token for Voice as the site's program has them issued.
    fn token(&self, name: &str) -> String {
        let voice = crate::tokens::VOICE_APP;
        let made = self
            .a
            .issue_token(name, name, voice, "*", Scope::Control, 3600);
        made.unwrap().0
    }

    /// `name` removed as the API does it, Voice elsewhere.
    fn remove(&self, name: &str) {
        let dir = self.folder();
        assert!(crate::users::remove_user(&self.a, &dir, &self.users, name).unwrap());
        super::super::owe_forget(&dir, name).unwrap();
    }

    /// Voice on its folder, asking `r`; what tells when its store has closed.
    fn voice(&self, r: &Remote) -> (Voice, idn_store::Probe) {
        let mut cfg = VoiceConfig::new(self.line.dir.clone());
        cfg.urls = Vec::new();
        let kv = idn_store::Store::open_redb(&cfg.dir.join("voice.redb")).unwrap();
        let closed = kv.probe();
        let v = Voice::start_with_store(cfg, kv, Arc::new(r.clone())).unwrap();
        r.settle(&v.hub).unwrap();
        (v, closed)
    }
}

const TEN_MINUTES: Option<Duration> = Some(Duration::from_secs(600));

fn from() -> IpAddr {
    IpAddr::from([192, 0, 2, 7])
}

fn bearer(t: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("authorization", format!("Bearer {t}").parse().unwrap());
    h
}

/// The Voice server says so of itself from now on.
fn tells(r: &Remote, here: Option<Here>, state: State) {
    r.tell(Some(Box::new(move || {
        Some(Now {
            here: here.clone(),
            state: state.clone(),
        })
    })));
}

/// Where a Voice server is.
fn somewhere() -> Here {
    Here {
        https: Some(Https {
            port: 29203,
            cert_sha256: Some("AA:BB".into()),
        }),
        urls: vec!["https://voice.example.com/voice".into()],
        link: Some(Link {
            port: 29203,
            addrs: Vec::new(),
            outside: vec!["203.0.113.4:40000".into()],
            cert_sha256: "AA:BB".into(),
            server_name: Some("a.site.idn".into()),
        }),
        features: Features {
            voice: true,
            messaging: true,
            data: true,
        },
        latency: "low".into(),
        talkback: vec!["Stage".into()],
        local: Some("http://127.0.0.1:29205/voice".into()),
    }
}

/// Whether the site answered `r` last time.
fn reached(r: &Remote) -> bool {
    r.state()["reached"] == true
}

fn names(r: &Remote) -> Vec<String> {
    r.users().into_iter().map(|u| u.name).collect()
}

/// The Site Manager away for a while: who is signed in stays, the program's key and tokens
/// are good, a password can't be checked and says so; what is audited meanwhile comes to the
/// site once it is back, in order.
#[test]
fn a_site_manager_away_for_a_moment_is_noticed_by_nobody() {
    let site = Site::new("idn-sm-voice-elsewhere-away");
    let r = site.remote(TEN_MINUTES);
    assert!(r.link_name().is_none(), "nothing is known of the site yet");
    assert!(r.look());
    assert!(r.link_name().is_some());
    let ann = r.login("ann", "a long password", from()).unwrap();
    assert_eq!((ann.name.as_str(), ann.admin), ("ann", false));
    let wrong = r.login("ann", "another", from());
    assert!(matches!(wrong, Err(LoginRefused::Wrong)));
    assert!(r.is_program(&bearer(PROGRAM)));
    assert!(!r.is_program(&bearer("another key")));
    let stamp = r.password_stamp("ann").unwrap();
    assert!(r.sign_in_closed().is_none());

    site.sm_away();
    assert!(!r.look());
    site.later(20);
    assert_eq!(r.password_stamp("ann"), Some(stamp));
    assert!(names(&r).contains(&"ann".to_owned()) && r.vouches());
    let key = bearer(PROGRAM);
    assert!(r.is_program(&key) && r.still_signed_in(&key));
    assert!(r.session_user(&key).unwrap().admin);
    let refused = r.login("ann", "a long password", from());
    assert!(matches!(refused, Err(LoginRefused::Busy)));
    assert_eq!(r.sign_in_closed().unwrap().code, Code::SiteAway);
    // Tokens issued just before it went, never seen here.
    assert_eq!(r.site_token(&site.token("ann")).unwrap().name, "ann");
    assert!(r.site_token("idn1.not.one").is_none());
    for n in 0..3 {
        r.audit("ann", &format!("voice.a{n}"), json!({"n": n}));
    }
    let state = r.state();
    assert_eq!(
        (&state["reached"], &state["away_s"]),
        (&json!(false), &json!(20))
    );
    assert_eq!(state["waiting_audit"], 3);
    assert!(state.get("problem").is_none(), "as long as a restart takes");
    site.later(11);
    assert_eq!(r.state()["problem"], "site_away");

    site.sm_back();
    assert!(r.look());
    let state = r.state();
    assert_eq!(
        (&state["reached"], &state["waiting_audit"]),
        (&json!(true), &json!(0))
    );
    assert!(state.get("problem").is_none());
    assert!(r.look());
    let got = site.audited.lock_ok().clone();
    let what: Vec<&str> = got.iter().map(|(_, w, _)| w.as_str()).collect();
    assert_eq!(what, ["voice.a0", "voice.a1", "voice.a2"]);
    assert!(r.login("ann", "a long password", from()).is_ok());
}

/// Records whose taking couldn't be told to the Voice server are handed over again, and
/// taken once, over a restart of either too.
#[test]
fn what_waits_is_taken_once() {
    let site = Site::new("idn-sm-voice-elsewhere-once");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    r.audit("ann", "voice.first", json!({}));
    site.line.lossy.store(true, Ordering::Relaxed);
    assert!(r.look(), "it answers all the same");
    assert_eq!(r.state()["waiting_audit"], 1);
    r.audit("ann", "voice.second", json!({}));
    site.sm_away();
    drop(r);
    let r = site.remote(TEN_MINUTES);
    assert_eq!(r.state()["waiting_audit"], 2);
    site.sm_back();
    site.line.lossy.store(false, Ordering::Relaxed);
    assert!(r.look());
    let got = site.audited.lock_ok().clone();
    let what: Vec<&str> = got.iter().map(|(_, w, _)| w.as_str()).collect();
    assert_eq!(what, ["voice.first", "voice.second"]);
    assert_eq!(r.state()["waiting_audit"], 0);
}

/// A Site Manager killed after it took a batch and before it could remember that: each record is
/// taken once all the same, the audit's and the others. An SOS begun last comes again rather than
/// not at all.
#[test]
fn a_batch_half_remembered_is_taken_once() {
    let site = Site::new("idn-sm-voice-elsewhere-killed");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    r.audit("ann", "voice.first", json!({}));
    assert!(r.look());
    let kept = site.folder().join(super::KEPT);
    // `f`'s records taken, and the last thing written of it lost.
    let killed = |f: &dyn Fn()| {
        let before = std::fs::read(&kept).unwrap();
        f();
        site.line.lossy.store(true, Ordering::Relaxed);
        assert!(r.look());
        site.line.lossy.store(false, Ordering::Relaxed);
        site.sm_away();
        std::fs::write(&kept, before).unwrap();
        site.sm_back();
        assert!(r.look());
        assert_eq!(r.state()["waiting_audit"], 0);
        assert_eq!(r.state()["waiting_events"], 0);
    };
    let many: serde_json::Map<String, Value> =
        (0..80).map(|n| (format!("k{n:02}"), json!(n))).collect();
    killed(&|| {
        r.audit("ann", "voice.second", Value::Object(many.clone()));
        r.publish("events", &json!({"event": "joined"}), false);
        r.audit("ann", "voice.third", json!({"long": "x".repeat(9000)}));
    });
    assert_eq!(
        site.actions(),
        ["voice.first", "voice.second", "voice.third"]
    );
    assert_eq!(site.published.lock_ok().len(), 1);
    let id = |n: usize| site.audited.lock_ok()[n].2["record"].clone();
    assert!(id(0).is_string() && id(0) != id(1) && id(1) != id(2));

    let sos = json!({"event": "sos", "id": 7});
    killed(&|| r.publish("events", &sos, false));
    let again = site.published.lock_ok().clone();
    assert_eq!(
        again[1..],
        [
            ("events".to_owned(), sos.clone()),
            ("events".to_owned(), sos)
        ]
    );
    // Nothing of it comes a third time.
    assert!(r.look());
    assert_eq!(site.published.lock_ok().len(), 3);
}

/// A power cut takes the end of the Voice server's queue, or a copy of its folder is put back:
/// the Site Manager remembers more than the file does. What comes after that all arrives, and
/// what it has already doesn't come twice.
#[test]
fn a_queue_older_than_what_was_taken_loses_nothing() {
    let site = Site::new("idn-sm-voice-elsewhere-older");
    let file = site.line.dir.join(idn_voice_server::queue::FILE);
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    r.audit("ann", "voice.a0", json!({}));
    let early = std::fs::read(&file).unwrap();
    for n in 1..5 {
        r.audit("ann", &format!("voice.a{n}"), json!({}));
    }
    assert!(r.look());
    assert_eq!(site.actions().len(), 5);
    drop(r);

    let sos = |id: u64| json!({"event": "sos", "id": id});
    for id in [1, 2] {
        std::fs::write(&file, &early).unwrap();
        let r = site.remote(TEN_MINUTES);
        assert_eq!(r.state()["waiting_audit"], 1);
        r.audit("ann", &format!("voice.after{id}"), json!({}));
        r.publish("events", &sos(id), false);
        r.publish("events", &json!({"event": "joined", "id": id}), false);
        assert!(r.look());
        assert_eq!(r.state()["waiting_audit"], 0);
        assert_eq!(r.state()["waiting_events"], 0);
    }
    assert_eq!(site.actions()[5..], ["voice.after1", "voice.after2"]);
    let published = site.published.lock_ok().clone();
    let all: Vec<&Value> = published.iter().map(|(_, body)| body).collect();
    assert_eq!(all.len(), 4);
    assert_eq!((all[0], all[2]), (&sos(1), &sos(2)));
}

/// A record the Site Manager can't take holds the others up for some looks, then is left out
/// alone, and that is logged; the site isn't away for it. While it takes none at all, none is
/// left out.
#[test]
fn one_record_that_can_t_be_taken_is_left_out_alone() {
    let site = Site::new("idn-sm-voice-elsewhere-bad");
    let r = site.remote(TEN_MINUTES);
    let tries = SiteSettings::default().record_tries;
    assert!(r.look());
    for n in 0..4 {
        r.audit("ann", &format!("voice.a{n}"), json!({}));
    }
    site.fails(Some(wire::RECORDS));
    for _ in 0..3 * tries {
        assert!(r.look() && reached(&r));
    }
    assert_eq!(r.state()["waiting_audit"], 4);
    let told = |what: &str| {
        let said = site.said.lock_ok();
        said.iter().filter(|l| l.contains(what)).count()
    };
    assert_eq!((told("doesn't take all"), told("left out")), (1, 0));
    site.fails(None);
    assert!(r.look());
    assert_eq!(
        site.actions(),
        ["voice.a0", "voice.a1", "voice.a2", "voice.a3"]
    );

    for n in 0..4 {
        r.audit("ann", &format!("voice.b{n}"), json!({}));
    }
    site.fails(Some("voice.b1"));
    assert!(r.look());
    assert_eq!(r.state()["waiting_audit"], 4, "taken together, or not");
    assert!(r.look());
    assert_eq!(r.state()["waiting_audit"], 3, "one by one");
    for _ in 0..tries {
        assert!(r.look() && reached(&r));
    }
    assert_eq!(r.state()["waiting_audit"], 0);
    assert_eq!(site.actions()[4..], ["voice.b0", "voice.b2", "voice.b3"]);
    assert_eq!(told("ann: voice.b1) left out"), 1);
}

/// Only a record that was itself tried and not taken is ever left out: the one behind it isn't
/// when the first is replaced while the site is asked, nor when several come at once behind one
/// that was tried for long.
#[test]
fn a_record_never_tried_is_not_left_out() {
    let site = Site::new("idn-sm-voice-elsewhere-untried");
    let r = site.remote(TEN_MINUTES);
    let tries = SiteSettings::default().record_tries;
    assert!(r.look());
    let presence = |n: u64| json!({"n": n, "what": "not to be taken"});
    let sos = |id: u64| json!({"event": "sos", "id": id});
    let joined = |id: u64| json!({"event": "joined", "id": id});
    let told = || {
        let said = site.said.lock_ok();
        said.iter().filter(|l| l.contains("left out")).count()
    };
    let bodies = || -> Vec<Value> {
        let got = site.published.lock_ok();
        got.iter().map(|(_, body)| body.clone()).collect()
    };
    site.fails(Some("not to be taken"));
    r.publish("presence", &presence(0), true);
    for _ in 1..tries {
        assert!(r.look() && reached(&r));
    }
    r.publish("events", &sos(1), false);
    r.publish("events", &joined(1), false);
    // (Published anew during the last try: the old one is gone, the new one last in line.)
    let (again, newer) = (r.clone(), presence(1));
    *site.line.during.lock_ok() = Some(Box::new(move || {
        again.publish("presence", &newer, true);
    }));
    assert!(r.look());
    assert!(site.line.during.lock_ok().is_none());
    assert_eq!(r.state()["waiting_events"], 3);
    for _ in 0..2 {
        assert!(r.look());
    }
    assert_eq!(bodies(), [sos(1), joined(1)]);
    assert_eq!((r.state()["waiting_events"].clone(), told()), (json!(1), 0));

    for _ in 0..3 * tries {
        assert!(r.look());
    }
    assert_eq!(told(), 0);
    r.publish("events", &sos(2), false);
    r.publish("events", &joined(2), false);
    assert!(r.look());
    assert_eq!(bodies(), [sos(1), joined(1), sos(2), joined(2)]);
    assert_eq!((r.state()["waiting_events"].clone(), told()), (json!(0), 1));
}

/// A Site Manager that took no record for long and takes them again just after the first one's
/// try has failed gets all of them, in order. So does one that wouldn't take the first alone,
/// from its last try on.
#[test]
fn nothing_is_left_out_when_the_site_takes_records_again() {
    let site = Site::new("idn-sm-voice-elsewhere-again");
    let r = site.remote(TEN_MINUTES);
    let tries = SiteSettings::default().record_tries;
    assert!(r.look());
    let again = || {
        let fails = site.line.fails.clone();
        *site.line.during.lock_ok() = Some(Box::new(move || {
            fails.lock_ok().take();
        }));
    };
    let left_out = || {
        let said = site.said.lock_ok();
        said.iter().filter(|l| l.contains("left out")).count()
    };
    for n in 0..4 {
        r.audit("ann", &format!("voice.a{n}"), json!({}));
    }
    site.fails(Some(wire::RECORDS));
    for _ in 0..3 * tries {
        assert!(r.look() && reached(&r));
    }
    again();
    for _ in 0..2 {
        assert!(r.look());
    }
    assert!(site.line.during.lock_ok().is_none());
    assert_eq!(
        site.actions(),
        ["voice.a0", "voice.a1", "voice.a2", "voice.a3"]
    );

    r.audit("ann", "voice.b0", json!({}));
    r.audit("ann", "voice.b1", json!({}));
    site.fails(Some("voice.b0"));
    // (The first look has both in one call: a try of neither.)
    for _ in 0..tries {
        assert!(r.look());
    }
    assert_eq!(r.state()["waiting_audit"], 2);
    again();
    assert!(r.look());
    assert_eq!(site.actions()[4..], ["voice.b0", "voice.b1"]);
    assert_eq!(
        (r.state()["waiting_audit"].clone(), left_out()),
        (json!(0), 0)
    );
}

/// A record's call that takes its whole time holds up no sign-in: whose a key or cookie never
/// seen is, is asked meanwhile. The record is handed over again after that.
#[test]
fn a_slow_record_holds_up_no_sign_in() {
    use std::sync::mpsc::channel;
    let site = Site::new("idn-sm-voice-elsewhere-held");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    let (begins, begun) = channel();
    let (ends, end) = channel::<()>();
    site.fails(Some("voice.slow"));
    *site.line.during.lock_ok() = Some(Box::new(move || {
        let _ = begins.send(());
        // (Until the test lets go of the other end.)
        let _ = end.recv();
    }));
    let t = r.start().unwrap();
    r.audit("ann", "voice.slow", json!({}));
    let long = Duration::from_secs(60);
    begun.recv_timeout(long).expect("the record's call");
    assert!(r.is_program(&bearer(PROGRAM)));
    let mut cookie = HeaderMap::new();
    let name = idn_web::guard::SITE.session();
    cookie.insert("cookie", format!("{name}=never-seen").parse().unwrap());
    for unknown in [bearer("another key"), cookie] {
        assert!(r.session_user(&unknown).is_none());
        assert!(r.unanswered(&unknown).is_none(), "asked, and told in time");
    }
    assert_eq!(r.state()["waiting_audit"], 1);
    assert!(site.actions().is_empty());
    site.fails(None);
    drop(ends);
    idn_common::testing::wait_for("the record", long, || site.actions() == ["voice.slow"]);
    r.close();
    t.join().unwrap();
    assert_eq!(r.state()["waiting_audit"], 0);
}

/// Closed while a record's last try is under way: when that fails nothing more is asked, not
/// whether records are taken, nor for the record again or the one after it, nor by the threads
/// as they end. Both wait for the next start.
#[test]
fn closed_the_first_call_that_fails_is_the_last() {
    let site = Site::new("idn-sm-voice-elsewhere-closing");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    for n in 0..2 {
        r.audit("ann", &format!("voice.a{n}"), json!({}));
    }
    site.fails(Some("voice.a0"));
    // (The first look has both in one call: a try of neither.)
    for _ in 0..SiteSettings::default().record_tries {
        assert!(r.look());
    }
    let handed = || site.line.handed.load(Ordering::Relaxed);
    let before = handed();
    let closing = r.clone();
    *site.line.during.lock_ok() = Some(Box::new(move || closing.close()));
    assert!(r.look());
    assert!(site.line.during.lock_ok().is_none());
    assert_eq!(handed(), before + 1);
    r.start().unwrap().join().unwrap();
    assert_eq!(handed(), before + 1);
    assert!(site.actions().is_empty());
    drop(r);
    site.fails(None);
    let r = site.remote(TEN_MINUTES);
    assert_eq!(r.state()["waiting_audit"], 2);
    assert!(r.look());
    assert_eq!(site.actions(), ["voice.a0", "voice.a1"]);
}

/// Asked with no records, the Site Manager says how far it has a queue and keeps nothing of it.
#[test]
fn an_empty_hand_over_is_answered_and_changes_nothing() {
    let site = Site::new("idn-sm-voice-elsewhere-none");
    let r = site.remote(TEN_MINUTES);
    r.audit("ann", "voice.a0", json!({}));
    assert!(r.look());
    let sm = site.sm();
    let kept = || {
        let st = sm.st.lock_ok();
        (st.kept.taken.clone(), st.doubts.len())
    };
    let before = kept();
    assert_eq!(before.0.len(), 1);
    for (queue, taken) in [(before.0[0].0.as_str(), 1), ("never seen", 0)] {
        let none = json!({"queue": queue, "records": []}).to_string();
        let within = Duration::from_secs(1);
        let (status, body) = site
            .line
            .ask("POST", wire::RECORDS, Some(none.as_bytes()), within)
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, body), (200, json!({"taken": taken})), "{queue}");
    }
    assert_eq!(kept(), before);
    assert_eq!(site.actions(), ["voice.a0"]);
}

/// A login that takes too long says so to the one who logs in, and to nobody that the site is
/// away.
#[test]
fn a_login_without_an_answer_makes_nobody_away() {
    let site = Site::new("idn-sm-voice-elsewhere-slow");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    site.fails(Some(wire::LOGIN));
    let refused = r.login("ann", "a long password", from());
    assert!(matches!(refused, Err(LoginRefused::Busy)));
    assert!(reached(&r) && r.sign_in_closed().is_none());
    site.fails(None);
    assert!(r.login("ann", "a long password", from()).is_ok());
    site.sm_away();
    let refused = r.login("ann", "a long password", from());
    assert!(matches!(refused, Err(LoginRefused::Busy)));
    assert_eq!(r.sign_in_closed().unwrap().code, Code::SiteAway);
}

/// Whose a key is that couldn't be asked is never said to be nobody's: too many ask at once,
/// or the site is away. One the site has said is nobody's is, and so is a token for Voice that
/// was withdrawn, whether the site can be asked or not.
#[test]
fn a_key_that_could_not_be_asked_is_not_called_nobody_s() {
    let site = Site::new("idn-sm-voice-elsewhere-busy");
    let now = site.now.clone();
    let clocks = Clocks::both(Arc::new(move || now.load(Ordering::Relaxed)));
    let full = SiteSettings {
        asking_most: 0,
        ..Default::default()
    };
    let r = site.remote_as(full, clocks);
    assert!(r.look());
    let code = |r: &Remote, k: &str| r.unanswered(&bearer(k)).map(|e| e.code);
    assert!(r.session_user(&bearer(PROGRAM)).is_none());
    assert_eq!(code(&r, PROGRAM), Some(Code::Busy));
    assert!(r.still_signed_in(&bearer(PROGRAM)), "nobody said otherwise");
    assert!(r.unanswered(&HeaderMap::new()).is_none());
    drop(r);

    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    assert!(r.is_program(&bearer(PROGRAM)) && code(&r, PROGRAM).is_none());
    assert!(!r.is_program(&bearer("another key")));
    assert_eq!(code(&r, "another key"), None);
    assert!(!r.still_signed_in(&bearer("another key")));
    let phone = site.token("phone:7");
    crate::tokens::withdraw_on(&site.a, &site.folder(), "phone:7").unwrap();
    site.sm_away();
    assert!(!r.look());
    assert_eq!(code(&r, "another key"), None);
    assert!(!r.is_program(&bearer("never seen")));
    assert_eq!(code(&r, "never seen"), Some(Code::SiteAway));
    // (Longer than any the site gives: it is never asked about that.)
    assert_eq!(code(&r, &"x".repeat(5000)), None);
    assert_eq!(code(&r, &phone), None);
    // Past the time it is believed, nothing it said of its own keys is.
    site.later(601);
    assert!(!r.is_program(&bearer(PROGRAM)));
    assert_eq!(code(&r, PROGRAM), Some(Code::SiteAway));
}

/// A token that can only be nobody's is refused for good without its Site Manager: one that isn't
/// whole, that the site didn't sign, for another program, withdrawn when the site was last heard,
/// or past its date. What only the site can tell waits for it.
#[test]
fn a_token_that_is_plainly_no_good_waits_for_nobody() {
    assert_eq!(
        idn_voice_server::token::SITE_API,
        crate::tokens::SITE_API,
        "the same audience"
    );
    let site = Site::new("idn-sm-voice-elsewhere-plain");
    let other = Site::new("idn-sm-voice-elsewhere-plain-other");
    let issue = |s: &Site, name: &str, engine: &str, ttl: u64| {
        let made =
            s.a.issue_token(name, name, engine, "*", Scope::Control, ttl);
        made.unwrap().0
    };
    let api = crate::tokens::SITE_API;
    let withdrawn = issue(&site, "bob", api, 3600);
    crate::tokens::withdraw_on(&site.a, &site.folder(), "bob").unwrap();
    let good = issue(&site, "ann", api, 3600);
    let long = 12 * 3600;
    let (ann, phone) = (
        issue(&site, "ann", crate::tokens::VOICE_APP, long),
        issue(&site, "phone:7", crate::tokens::VOICE_APP, long),
    );
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    site.sm_away();
    assert!(!r.look());
    let code = |k: &str| r.unanswered(&bearer(k)).map(|e| e.code);
    let plain = [
        "idn1.bad.token".to_owned(),
        "idn1.".to_owned(),
        good[..good.len() - 4].to_owned(),
        issue(&other, "ann", api, 3600),
        issue(&site, "ann", "desk", 3600),
        withdrawn,
    ];
    let refused = || {
        for k in &plain {
            assert!(r.session_user(&bearer(k)).is_none() && !r.is_program(&bearer(k)));
            assert_eq!(code(k), None, "{k}");
        }
    };
    refused();
    for k in [good.as_str(), "a key of the site's own"] {
        assert!(r.session_user(&bearer(k)).is_none());
        assert_eq!(code(k), Some(Code::SiteAway));
    }
    assert!(r.site_token(&ann).is_some() && r.site_token(&phone).is_some());

    // Long after: a date has passed, and who is a site user isn't believed any more. (That one
    // may still be good; a phone's is.)
    site.later(3700);
    refused();
    assert_eq!(code(&good), None);
    assert_eq!(code("a key of the site's own"), Some(Code::SiteAway));
    assert!(r.site_token(&ann).is_none());
    assert_eq!(code(&ann), Some(Code::SiteAway));
    assert!(r.site_token(&phone).is_some());
}

/// Who waits for the site to answer is told at the first look it does, once.
#[test]
fn the_first_answer_is_told_to_who_waits_for_it() {
    let site = Site::new("idn-sm-voice-elsewhere-first");
    site.sm_away();
    let r = site.remote(TEN_MINUTES);
    let told = Arc::new(AtomicU64::new(0));
    let (count, sees) = (told.clone(), r.clone());
    r.on_answer(Box::new(move || {
        assert!(sees.link_name().is_some(), "the site is known by then");
        count.fetch_add(1, Ordering::Relaxed);
    }));
    assert!(!r.look());
    assert_eq!(told.load(Ordering::Relaxed), 0);
    site.sm_back();
    assert!(r.look() && r.look());
    assert_eq!(told.load(Ordering::Relaxed), 1);
}

/// The machine's clock set while the Site Manager is away changes nothing about how long its
/// last word is believed.
#[test]
fn a_clock_that_is_set_ends_nobody_s_session() {
    let site = Site::new("idn-sm-voice-elsewhere-clock");
    let (steady, wall) = (site.now.clone(), Arc::new(AtomicU64::new(0)));
    wall.store(steady.load(Ordering::Relaxed), Ordering::Relaxed);
    let clocks = {
        let (wall, steady) = (wall.clone(), steady.clone());
        Clocks {
            wall: Arc::new(move || wall.load(Ordering::Relaxed)),
            steady: Arc::new(move || steady.load(Ordering::Relaxed)),
        }
    };
    let set = SiteSettings {
        away: TEN_MINUTES,
        ..Default::default()
    };
    let r = site.remote_as(set.clone(), clocks.clone());
    assert!(r.look());
    site.sm_away();
    assert!(!r.look());
    let hour = 3_600_000;
    wall.fetch_add(hour, Ordering::Relaxed);
    site.later(100);
    assert!(r.vouches());
    assert_eq!(r.state()["away_s"], 100);
    // Started again, it counts on from where it was, by the clock as it is set now.
    r.close();
    r.start().unwrap().join().unwrap();
    drop(r);
    let r = site.remote_as(set, clocks);
    assert_eq!(r.state()["away_s"], 100);
    wall.fetch_sub(3 * hour, Ordering::Relaxed);
    site.later(499);
    assert!(r.vouches());
    site.later(2);
    assert!(!r.vouches());
}

/// A key the site once confirmed is good for as long as the site's last word is believed,
/// however long ago it was used, over a restart of the Voice server too. While the site
/// answers, one that is its no longer ends at the next look, and one known from the disk alone a
/// day after it was last confirmed.
#[test]
fn a_key_seldom_used_is_good_while_the_site_manager_is_away() {
    let site = Site::new("idn-sm-voice-elsewhere-seldom");
    let hour = Some(Duration::from_secs(3600));
    let r = site.remote(hour);
    assert!(r.look() && r.is_program(&bearer(PROGRAM)));
    let hours = |r: &Remote, n: usize| {
        for _ in 0..n {
            site.later(3600);
            assert!(r.look());
        }
    };
    hours(&r, 72);
    site.sm_away();
    assert!(!r.look());
    site.later(3000);
    assert!(r.is_program(&bearer(PROGRAM)));
    drop(r);
    let r = site.remote(hour);
    assert!(!r.look());
    site.later(500);
    assert!(r.is_program(&bearer(PROGRAM)));
    assert!(r.session_user(&bearer(PROGRAM)).is_some());
    site.later(200);
    assert!(!r.is_program(&bearer(PROGRAM)), "past the hour");

    // The Site Manager back, and the Voice server started again without its being used.
    site.sm_back();
    assert!(r.look() && r.is_program(&bearer(PROGRAM)));
    r.look();
    drop(r);
    let r = site.remote(hour);
    hours(&r, 23);
    site.sm_away();
    assert!(!r.look() && r.is_program(&bearer(PROGRAM)));
    drop(r);
    site.sm_back();
    let r = site.remote(hour);
    hours(&r, 48);
    site.sm_away();
    assert!(!r.look() && !r.is_program(&bearer(PROGRAM)));

    site.sm_back();
    assert!(r.look() && r.is_program(&bearer(PROGRAM)));
    site.revoked.store(true, Ordering::Relaxed);
    assert!(r.look() && !r.is_program(&bearer(PROGRAM)));
    site.sm_away();
    assert!(!r.look() && !r.is_program(&bearer(PROGRAM)));
}

/// Past the time the site's last word is believed nothing is said of its users, a restart of
/// the Voice server or not; a phone's token goes on. Set to for ever, it is believed.
#[test]
fn the_site_s_last_word_is_believed_for_a_time() {
    let site = Site::new("idn-sm-voice-elsewhere-limit");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look() && r.is_program(&bearer(PROGRAM)));
    let (ann, phone) = (site.token("ann"), site.token("phone:7"));
    assert!(r.site_token(&ann).is_some() && r.site_token(&phone).is_some());
    site.sm_away();
    assert!(!r.look());
    site.later(599);
    assert!(r.vouches() && r.site_token(&ann).is_some());
    site.later(2);
    for r in [&r, &site.remote(TEN_MINUTES)] {
        assert!(!r.vouches());
        assert!(r.site_token(&ann).is_none());
        assert!(!r.is_program(&bearer(PROGRAM)));
        assert_eq!(r.site_token(&phone).unwrap().name, "phone:7");
    }
    let r = site.remote(None);
    assert!(r.vouches() && r.is_program(&bearer(PROGRAM)));
    // (A token's own end holds without the Site Manager.)
    site.later(2 * 3600);
    assert!(r.site_token(&phone).is_none());
}

/// A user removed, and a password changed, count at the next look; what Voice kept of the
/// user is forgotten then.
#[test]
fn a_removed_user_ends_at_the_next_look() {
    let rt = super::super::tests::runtime();
    let _g = rt.enter();
    let site = Site::new("idn-sm-voice-elsewhere-removed");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    let (_v, _) = site.voice(&r);
    let bob = site.token("bob");
    assert!(r.site_token(&bob).is_some());
    let stamp = r.password_stamp("ann");
    site.remove("bob");
    site.users
        .set("ann", Some("another password"), None)
        .unwrap();
    assert!(r.look());
    assert_eq!(names(&r).iter().filter(|n| *n == "bob").count(), 0);
    assert!(r.site_token(&bob).is_none());
    assert_ne!(r.password_stamp("ann"), stamp);
    let owed = super::super::forgets_owed(&site.folder()).unwrap();
    assert!(owed.is_empty(), "{owed:?}");
}

/// Phones signed in with tokens for names that are no site users' are never taken for removed
/// ones: as they sign in, with the Site Manager away, after a restart of the Voice server
/// meanwhile, with it back, and when a user is removed; nor does a channel's list lose them.
/// Their tokens withdrawn, that phone ends once the Site Manager is reached, and no other.
#[test]
fn phones_on_no_user_list_stay_until_their_tokens_are_withdrawn() {
    let rt = super::super::tests::runtime();
    let _g = rt.enter();
    let site = Site::new("idn-sm-voice-elsewhere-phones");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    let (v, closed) = site.voice(&r);
    let (seven, eight) = (site.token("phone:7"), site.token("phone:8"));
    let talkback: idn_voice::model::Channel = serde_json::from_value(json!({"id": 0,
        "name": "Talkback", "kind": "walkie", "access": "auth", "talkback": true,
        "allow": [{"user": "phone:7"}, {"user": "phone:8"}]}))
    .unwrap();
    let channel = v.hub.put_channel(talkback).unwrap().id;
    let signs_in = |r: &Remote, v: &Voice, tok: &str, name: &str| {
        let user = r.site_token(tok).expect(name);
        assert_eq!((user.name.as_str(), user.admin), (name, false));
        let who = idn_voice::hub::Who {
            name: user.name,
            user: true,
            roles: user.roles,
            site_token: Some(idn_voice::hub::SiteToken(tok.to_owned())),
            ..Default::default()
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let sid = v.hub.connect(who, tx).unwrap().0;
        v.hub.join(sid, channel, None).unwrap();
        (sid, rx)
    };
    let both = |r: &Remote, v: &Voice| {
        let _seven = signs_in(r, v, &seven, "phone:7");
        let _eight = signs_in(r, v, &eight, "phone:8");
    };
    both(&r, &v);
    site.sm_away();
    assert!(!r.look());
    both(&r, &v);

    // The Voice server started again while it is away.
    drop((v, r));
    idn_common::testing::wait_for("its store closed", Duration::from_secs(20), || {
        closed.is_closed()
    });
    let r = site.remote(TEN_MINUTES);
    assert!(!r.look() && r.link_name().is_some());
    let (v, _) = site.voice(&r);
    both(&r, &v);
    assert!(!r.is_program(&bearer("never seen")));

    site.later(60);
    site.sm_back();
    assert!(r.look());
    both(&r, &v);
    site.remove("bob");
    assert!(r.look());
    both(&r, &v);
    assert!(
        !names(&r)
            .iter()
            .any(|n| n.starts_with("phone:") || n == "bob")
    );
    let channels = v.hub.channels();
    let talkback = channels.iter().find(|c| c.id == channel).unwrap();
    let listed = talkback.public()["allow"].as_array().map(Vec::len);
    assert_eq!(listed, Some(2));

    // One phone's withdrawn while the Site Manager is there, then away: once it is reached.
    crate::tokens::withdraw_on(&site.a, &site.folder(), "phone:7").unwrap();
    site.sm_away();
    assert!(!r.look());
    assert!(r.site_token(&seven).is_some(), "it can't be known yet");
    site.sm_back();
    assert!(r.look());
    assert!(r.site_token(&seven).is_none());
    assert_eq!(r.site_token(&eight).unwrap().name, "phone:8");
}

/// A token signs in who it does with Voice in the Site Manager's process, with the same roles.
#[test]
fn tokens_sign_in_as_in_the_site_manager_s_own_voice() {
    let site = Site::new("idn-sm-voice-elsewhere-tokens");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    let voice = crate::tokens::VOICE_APP;
    let mut signed = 0;
    for name in ["ann", "admin", "phone:7", "handset:h1", "key:link"] {
        for scope in [Scope::Read, Scope::Control] {
            for app in [voice, crate::SITE_API] {
                let tok = site.a.issue_token(name, name, app, "*", scope.clone(), 600);
                let Ok((tok, _)) = tok else { continue };
                let here = super::super::token_user(&site.a, &site.users, &tok).unwrap();
                assert_eq!(r.site_token(&tok), here, "{name} {scope:?} {app}");
                signed += usize::from(here.is_some());
            }
        }
    }
    assert!(signed >= 4, "{signed}");
}

/// The program's key is good at a Voice server started while the Site Manager is away, when
/// it was used before; no credential is written to disk in words.
#[test]
fn the_program_s_key_outlives_both_restarts() {
    let site = Site::new("idn-sm-voice-elsewhere-program");
    let r = site.remote(TEN_MINUTES);
    assert!(r.look() && r.is_program(&bearer(PROGRAM)));
    r.look();
    site.sm_away();
    drop(r);
    let r = site.remote(TEN_MINUTES);
    assert!(r.is_program(&bearer(PROGRAM)));
    assert!(!r.is_program(&bearer("another")));
    assert_eq!(r.sign_in_closed().unwrap().code, Code::SiteAway);
    site.sm_back();
    assert!(r.look() && r.is_program(&bearer(PROGRAM)));
    let kept = site.line.dir.join(idn_voice_server::remote::FILE);
    let kept = std::fs::read_to_string(kept).unwrap();
    assert!(!kept.contains(PROGRAM));
}

/// A call without the key, with another, or from another machine is refused; the key is made
/// once, is this account's alone, and stands in nothing that is shown.
#[test]
fn the_calls_are_for_this_machine_s_voice_server() {
    let site = Site::new("idn-sm-voice-elsewhere-key");
    let key_file = site.line.dir.join(wire::KEY_FILE);
    let key = std::fs::read_to_string(&key_file).unwrap();
    assert_eq!(key.len(), 64);
    let asked = |key: Option<&str>, peer: [u8; 4]| {
        let r = request("GET", wire::SITE, b"", key, peer.into());
        site.sm().answer(&r)
    };
    let here = [127, 0, 0, 1];
    assert_eq!(status(&asked(Some(&key), here)), 200);
    let other = "0".repeat(64);
    for (key, peer, want) in [
        (None, here, 401),
        (Some(""), here, 401),
        (Some(other.as_str()), here, 401),
        (Some(key.as_str()), [192, 0, 2, 9], 403),
    ] {
        let no = asked(key, peer);
        assert_eq!(status(&no), want);
        assert!(!String::from_utf8_lossy(&no.body).contains("ann"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let r = site.remote(TEN_MINUTES);
    assert!(r.look());
    let shown = [
        r.state().to_string(),
        site.said.lock_ok().join("\n"),
        format!("{:?}", Loopback::new(&site.line.dir)),
        std::fs::read_to_string(site.folder().join(super::KEPT)).unwrap(),
        std::fs::read_to_string(site.line.dir.join(idn_voice_server::remote::FILE)).unwrap(),
    ];
    for s in shown {
        assert!(!s.contains(&key), "{s}");
    }
    site.sm_away();
    site.sm_back();
    assert_eq!(std::fs::read_to_string(&key_file).unwrap(), key);
}

/// Where Voice is, as phones are told it: off until the Voice server has said so, then what it
/// said, over a restart of the Site Manager too.
#[test]
fn phones_are_told_where_the_voice_server_is() {
    let site = Site::new("idn-sm-voice-elsewhere-where");
    let told = || {
        let found: Option<Found> = Running::Elsewhere(site.sm()).found();
        info(
            found.as_ref(),
            Some("10.0.0.5:29202"),
            Some("https://hub.example.com"),
        )
    };
    assert_eq!(told(), json!({"enabled": false, "elsewhere": true}));
    let r = site.remote(TEN_MINUTES);
    tells(&r, Some(somewhere()), State::default());
    assert!(r.look());
    for _ in 0..2 {
        let at = told();
        assert_eq!(
            (&at["enabled"], &at["elsewhere"]),
            (&json!(true), &json!(true))
        );
        // (Where it was asked first: what comes to `/voice` there is passed on.)
        assert_eq!(
            at["urls"],
            json!([
                "https://hub.example.com/voice",
                "https://10.0.0.5:29203/voice",
                "https://voice.example.com/voice"
            ])
        );
        assert_eq!(at["local"], "http://127.0.0.1:29205/voice");
        assert_eq!(
            (&at["latency"], &at["talkback"]),
            (&json!("low"), &json!(["Stage"]))
        );
        assert_eq!(at["features"]["messaging"], true);
        assert_eq!(at["link"]["server_name"], "a.site.idn");
        assert_eq!(at["link"]["port"], 29203);
        site.sm_away();
        site.sm_back();
    }
}

/// The Voice server learns the site's own public addresses and the names its door has outside,
/// for a link at a port of its own; where that is reached as set counts before them.
#[test]
fn the_voice_server_knows_the_site_s_public_addresses() {
    let site = Site::new("idn-sm-voice-elsewhere-public");
    let r = site.remote(TEN_MINUTES);
    assert!(r.public_urls().is_empty() && r.link_addrs().is_empty());
    assert!(r.look());
    assert_eq!(r.public_urls(), ["https://hub.example.com/voice"]);
    assert!(r.link_addrs().is_empty(), "it has no link");
    r.set_link_port(29203);
    let at = ["hub.example.com:29203", "[2001:db8::7]:29203"];
    assert_eq!(r.link_addrs(), at);
    // Known after a restart without the Site Manager too.
    site.sm_away();
    let r = site.remote(TEN_MINUTES);
    r.set_link_port(29203);
    assert_eq!(r.link_addrs(), at);
    // So is what the Site Manager starts Voice with.
    assert_eq!(r.options(), Some(site.parts().options));
    let set = Remote::open(
        &site.line.dir,
        Box::new(site.line.clone()),
        SiteSettings::default(),
        Clocks::real(),
        Arc::new(|_: &str| {}),
        vec!["203.0.113.4:40000".to_owned()],
    );
    set.set_link_port(29203);
    assert_eq!(set.link_addrs(), ["203.0.113.4:40000"]);
}

/// What the Site Manager says of its Voice server: whether it is heard, what that one says is
/// wrong with it, and that it is gone, once it was there and for longer than a restart takes;
/// told once as an event, and once when it is over.
#[test]
fn a_voice_server_gone_is_said_and_told_once() {
    let mut site = Site::new("idn-sm-voice-elsewhere-gone");
    let store = idn_store::Store::open_redb(&site.dir.join("events.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, &site.folder(), None).unwrap();
    site.journal = Some(journal.clone());
    site.sm_back();
    let told = || -> Vec<Value> {
        let all = journal.after(0, 100).unwrap();
        all.into_iter()
            .filter(|e| e["event"] == idn_voice_server::FAILED)
            .collect()
    };
    let never = VoiceElsewhere {
        reached: false,
        heard_ms: None,
    };
    site.later(3600);
    site.sm().see();
    assert_eq!((site.sm().health(), site.sm().trouble()), (never, None));
    assert_eq!(told().len(), 0, "it never was there");

    let r = site.remote(TEN_MINUTES);
    let wrong = State {
        error: Some("https_off".into()),
        ..Default::default()
    };
    tells(&r, Some(somewhere()), wrong);
    assert!(r.look());
    let sm = site.sm();
    assert!(sm.health().reached && sm.health().heard_ms.is_some());
    assert_eq!(sm.trouble(), Some("https_off"));
    site.later(20);
    assert!(!sm.health().reached);
    assert_eq!(
        sm.trouble(),
        Some("https_off"),
        "as long as a restart takes"
    );
    site.later(11);
    assert_eq!(sm.trouble(), Some("voice_away"));
    sm.see();
    sm.see();
    assert_eq!(told().len(), 1, "{:?}", told());
    assert_eq!(
        (&told()[0]["part"], &told()[0]["level"]),
        (&json!("away"), &json!("error"))
    );
    assert!(r.look());
    sm.see();
    assert_eq!((told().len(), &told()[1]["over"]), (2, &json!(true)));
    drop(sm);

    // Started again beside a Voice server that is gone: it was there once.
    site.sm_away();
    site.sm_back();
    assert!(site.sm().trouble().is_none());
    site.later(31);
    assert_eq!(site.sm().trouble(), Some("voice_away"));
}

/// What the site's program asks of a Voice server that isn't there is `not_reached`, and
/// nothing is remembered of it; the origins it took are told to one started later.
#[test]
fn what_is_asked_of_a_voice_server_gone_is_not_reached() {
    let site = Site::new("idn-sm-voice-elsewhere-asked");
    let origins = ["https://app.example.com".to_owned()];
    let asked = || Some(Asked::Elsewhere(site.sm()));
    let refused = [
        super::super::set_features(asked(), Some(false), None, None, "ann").map(drop),
        super::super::set_origins(asked(), &origins, "ann"),
        super::super::send_data(asked(), &origins, "t", "p").map(drop),
        super::super::data_state(asked(), 1).map(drop),
        super::super::sessions(asked()).map(drop),
        site.sm().data_limits().map(drop),
    ];
    for r in refused {
        assert_eq!(r.unwrap_err().code, Code::NotReached);
    }
    assert!(site.site_now()["origins"].is_null());
    *site.back.says.lock_ok() = Some(json!({}));
    super::super::set_origins(asked(), &origins, "ann").unwrap();
    assert_eq!(site.site_now()["origins"], json!(origins));
    // (Heard, the site's limits are Voice's own until it has said them.)
    assert_eq!(site.sm().data_limits().unwrap(), super::DATA);
}

/// Over the real way: the port on this machine, its certificate pinned, the key from the file.
#[test]
fn the_calls_are_served_on_this_machine_alone() {
    let site = Site::new("idn-sm-voice-elsewhere-loopback");
    site.sm_away();
    let running = super::start(site.parts()).unwrap();
    let wire = Loopback::new(&site.line.dir);
    let within = Duration::from_secs(10);
    let (status, body) = wire.ask("GET", wire::SITE, None, within).unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        v["users"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["name"] == "ann")
    );
    let (status, _) = wire.ask("GET", "/api/v1/voice", None, within).unwrap();
    assert_eq!(status, 404);
    drop(running);
    assert!(wire.ask("GET", wire::SITE, None, within).is_err());
}

/// Whose Voice's store is, is known while its part here still can't start: the Site Manager's
/// stop never waits for one that another program holds open.
#[test]
fn a_voice_apart_is_known_before_it_starts() {
    let dir = TempDir::new("idn-sm-voice-apart");
    let a = authority_in(&dir);
    let sm = dir.join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    // (A file where Voice's folder is to be.)
    std::fs::write(sm.join("voice"), "x").unwrap();
    for apart in [true, false] {
        let parts = parts_on(&sm, &a, (true, None), &Arc::default());
        let kept = Kept::start(parts, apart, Box::new(|_| {})).unwrap();
        assert!(kept.error().is_some() && kept.found().is_none());
        assert_eq!(kept.apart(), apart);
    }
}
