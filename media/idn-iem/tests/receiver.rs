//! The phone mixing library against a real desk in the test (idn-mixer's Console, its IEM
//! flow, mixes, push channel and tokens; idn-iem.md §I.8): what a musician's phone does,
//! over loopback.

use idn_common::sync::LockOk as _;
use idn_common::testing::{TempDir, wait_for, wait_until};
use idn_iem::receiver::{Config, Error, Event, Receiver, Transport, Trust};
use idn_mixer::{Console, ConsoleConfig};
use idn_open_protocol::trust::pki::KeyFile;
use idn_open_protocol::trust::token::{self, Claims, Scope};
use idn_open_protocol::trust::{OptionScope, SiteOptions};
use idn_web::{self as web, Handler, PasswordGate, Request, Response, SiteKeys, TokenCheck};
use serde_json::{Value, json};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// The test tones: desk input (and channel) n plays `TONES[n - 1]` Hz at 0.25.
const TONES: [f32; 4] = [500.0, 1500.0, 2400.0, 3600.0];
const AMP: f32 = 0.25;

#[derive(Default)]
struct Opts {
    /// Site tokens only (none from this machine either), checked by a site key of the
    /// test's own.
    tokens: bool,
    /// The API over HTTPS with the desk's own certificate.
    tls: bool,
    /// Channels 3 and 4 a linked pair.
    pair: bool,
    /// The desk's session timeout.
    timeout: Option<Duration>,
    /// With `tls`: the desk's machine in a site of the test's own, its network port
    /// presenting the site's certificate (idn-extensions.md §E.10.11).
    site: bool,
}

/// A site in the test and the desk's machine in it.
struct InSite {
    _authority: idn_authority::Authority,
    _ds: idn_open_protocol::discovery::DiscoveryServer,
    _member: Arc<idn_open_protocol::trust::Enrollment>,
    /// The site CA certificate (DER).
    ca: Vec<u8>,
}

impl InSite {
    fn new(dir: &std::path::Path) -> InSite {
        use idn_authority::{Authority, AuthorityConfig};
        use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig};
        let authority = Authority::open(AuthorityConfig {
            state_dir: dir.join("authority"),
            passphrase: Some("choir passphrase".into()),
        })
        .unwrap();
        let ds = authority.discovery_server(0).unwrap();
        let member = Enrollment::start(EnrollmentConfig {
            discovery_server: format!("127.0.0.1:{}", ds.port()),
            state_dir: dir.join("machine"),
            name: "DESK (App)".into(),
            role: DeviceRole::App,
            passphrase: Some("choir passphrase".into()),
        })
        .unwrap();
        wait_for(
            "the site's certificate for the desk's machine",
            Duration::from_secs(10),
            || member.lan_cert().is_some(),
        );
        InSite {
            ca: authority.ca_der(),
            _authority: authority,
            _ds: ds,
            _member: member,
        }
    }
}

/// A desk with channels 1–3 (or 1–4) marked IEM, tones on its inputs, its API served,
/// and a mix "drums": channel 1 at −6 dB hard left, 2 at 0 dB hard right, the pair (or 3)
/// at 0 dB centre.
struct Desk {
    c: Arc<Console>,
    port: u16,
    stop: Arc<AtomicBool>,
    feeding: Arc<AtomicBool>,
    /// Removed when the desk is (after its console).
    _dir: TempDir,
    key: KeyFile,
    site: String,
    cert: Option<(Vec<u8>, String)>,
    in_site: Option<InSite>,
    /// The site's options the desk's token check reads at each check (a user's tokens
    /// withdrawn: [`Desk::withdraw`]).
    options: Arc<Mutex<SiteOptions>>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.feeding.store(false, Ordering::Relaxed);
    }
}

impl Desk {
    fn new(tag: &str, o: Opts) -> Desk {
        let dir = TempDir::new(&format!("iem-{tag}"));
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let options: Arc<Mutex<SiteOptions>> = Arc::default();
        let check = {
            let (public, s2, o2) = (key.public, site.clone(), options.clone());
            TokenCheck::builder("desk")
                .keys(move || {
                    Some(SiteKeys {
                        ca_public: public,
                        site: s2.clone(),
                        machine: "m1".into(),
                        options: Arc::new(o2.lock_ok().clone()),
                    })
                })
                .build()
        };
        let mut cfg = ConsoleConfig {
            name: format!("IEM {tag}"),
            channels: 4,
            inputs: 4,
            mdns: Some(false),
            ..Default::default()
        };
        cfg.iem.port = Some(0);
        if o.tokens {
            cfg.token_check = Some(check.clone());
            cfg.iem.trust_loopback = false;
        }
        if let Some(t) = o.timeout {
            cfg.iem.timeout = t;
        }
        let c = Arc::new(Console::start(cfg).unwrap());
        // The tones, in real time, 40 ms ahead.
        let feeding = Arc::new(AtomicBool::new(true));
        {
            let (c, on) = (c.clone(), feeding.clone());
            std::thread::spawn(move || {
                let start = Instant::now();
                let mut pushed = 0usize;
                while on.load(Ordering::Relaxed) {
                    let want = ((start.elapsed().as_secs_f64() + 0.04) * 48_000.0) as usize;
                    while pushed < want {
                        let block: Vec<Vec<f32>> = TONES
                            .iter()
                            .map(|f| {
                                (pushed..pushed + 96)
                                    .map(|i| {
                                        AMP * (2.0 * std::f32::consts::PI * f * i as f32 / 48_000.0)
                                            .sin()
                                    })
                                    .collect()
                            })
                            .collect();
                        let _ = c.feed("tones", 1, 48_000, &block);
                        pushed += 96;
                    }
                    std::thread::sleep(Duration::from_millis(3));
                }
            });
        }
        c.channel(1, &json!({"name": "Kick", "iem": true})).unwrap();
        c.channel(2, &json!({"name": "Snare", "iem": true}))
            .unwrap();
        if o.pair {
            c.channel(3, &json!({"name": "Keys", "iem": true, "link": true}))
                .unwrap();
        } else {
            c.channel(3, &json!({"name": "Keys", "iem": true})).unwrap();
        }
        assert_eq!(c.iem_mix_add("Drums", None).unwrap(), "drums");
        c.iem_mix(&json!({"id": "drums", "master_db": 0.0, "channels": {
            "1": {"level_db": -6.0, "pan": -1.0}, "2": {"pan": 1.0}, "3": {}}}))
            .unwrap();
        // Its API: the flow's description and the push channel, as the desk program
        // serves them (behind site tokens with `tokens`).
        let gate = o
            .tokens
            .then(|| Arc::new(PasswordGate::tokens_only(check, "idn_mixer", "X-IDN-Mixer")));
        let handler: Handler = {
            let c = c.clone();
            Arc::new(move |r: Request| {
                let who = match &gate {
                    Some(g) => match g.who(&r) {
                        Ok(w) => w,
                        Err(resp) => return resp,
                    },
                    None => web::Who::local(&r),
                };
                match (r.method.as_str(), r.path.as_str()) {
                    ("GET", "/api/v1/iem") => {
                        match c.iem_join(&who, r.param("client").unwrap_or_default()) {
                            Ok(d) => Response::json(d.to_string()),
                            Err(e) => Response::json_err("403 Forbidden", &e),
                        }
                    }
                    ("GET", "/api/v1/events") => {
                        let c = c.clone();
                        Response::websocket(&r, move |ws| c.events_as(ws, who))
                    }
                    _ => Response::json_err("404 Not Found", "no such page"),
                }
            })
        };
        let in_site = (o.tls && o.site).then(|| InSite::new(&dir));
        let (tls, cert) = if let Some(s) = &in_site {
            let m = s._member.clone();
            let (cfg, fp) =
                web::lan::server_config(&dir, "idn-mixer", Arc::new(move || Some(m.clone())))
                    .unwrap();
            let der = std::fs::read(dir.join("panel-p256.crt")).unwrap();
            (Some(cfg), Some((der, fp)))
        } else if o.tls {
            let (cfg, fp) = web::self_signed(&dir, "idn-mixer").unwrap();
            let der = std::fs::read(dir.join("panel-p256.crt")).unwrap();
            (Some(cfg), Some((der, fp)))
        } else {
            (None, None)
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        web::serve(listener, tls, handler, stop.clone()).unwrap();
        Desk {
            c,
            port,
            stop,
            feeding,
            _dir: dir,
            key,
            site,
            cert,
            in_site,
            options,
        }
    }

    /// The site withdraws `user`'s tokens issued before `at` (Unix seconds): the user's
    /// "not before", as the site sets it.
    fn withdraw(&self, user: &str, at: u64) {
        self.options
            .lock_ok()
            .set(
                &OptionScope::Site,
                &token::not_before_key(user),
                &at.to_string(),
                "",
            )
            .unwrap();
    }

    fn token(&self, sub: &str, scope: &str) -> String {
        let c = Claims::new(
            &self.site,
            sub,
            sub,
            "desk",
            "m1",
            Scope::parse(scope).unwrap(),
            idn_common::epoch::secs(),
            600,
        )
        .unwrap();
        token::sign(&c, &self.key).unwrap()
    }

    fn config(&self) -> Config {
        Config {
            desk: format!("127.0.0.1:{}", self.port),
            mix: Some("drums".into()),
            transport: Transport::Unicast,
            ..Config::default()
        }
    }

    /// The desk's mix "drums" now.
    fn mix(&self) -> Value {
        let s = self.c.state();
        s["iem"]["mixes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "drums")
            .unwrap()
            .clone()
    }

    /// The desk's UDP port for phones.
    fn udp(&self) -> u16 {
        self.c.iem_description()["unicast"]["port"]
            .as_u64()
            .unwrap() as u16
    }
}

/// An audio output in the test: renders 5 ms at a time, at real-time pace, keeping the
/// last 10 s.
struct Player {
    out: Arc<Mutex<Vec<f32>>>,
    stop: Arc<AtomicBool>,
    /// What it plays and where that comes from, for a failure's text.
    rx: Receiver,
    desk: Weak<Console>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn play(d: &Desk, rx: &Receiver) -> Player {
    let out = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (from, o, s) = (rx.clone(), out.clone(), stop.clone());
    std::thread::spawn(move || {
        let start = Instant::now();
        let mut buf = vec![0f32; 480];
        let mut k = 0u64;
        while !s.load(Ordering::Relaxed) {
            from.render(&mut buf);
            {
                let mut o = o.lock_ok();
                o.extend_from_slice(&buf);
                let keep = 2 * 48_000 * 10;
                if o.len() > keep + 48_000 {
                    let cut = o.len() - keep;
                    o.drain(..cut);
                }
            }
            k += 1;
            let next = start + Duration::from_micros(5000 * k);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
    });
    Player {
        out,
        stop,
        rx: rx.clone(),
        desk: Arc::downgrade(&d.c),
    }
}

impl Player {
    /// The last `frames` frames (stereo, interleaved).
    fn recent(&self, frames: usize) -> Vec<f32> {
        let o = self.out.lock_ok();
        o[o.len().saturating_sub(2 * frames)..].to_vec()
    }

    /// How the desk ran and what came in there, and the phone's figures: where sound that is
    /// missing went.
    fn how_it_ran(&self) -> String {
        let desk = self.desk.upgrade().map(|c| c.state()).unwrap_or_default();
        let of = |k: &str| format!("{k}: {}", desk[k]);
        let desk = [
            "samples_run",
            "late_blocks",
            "slow_blocks",
            "behind",
            "clock_held",
            "lanes",
        ]
        .map(of)
        .join(", ");
        format!("desk: {desk}; phone: {:?}", self.rx.status())
    }
}

/// The amplitude of `f` Hz on `side` (0 left, 1 right): the mean of what each 20 ms has
/// (whole cycles of every test tone: no leakage between them). Not of the whole time in one:
/// while a delay is let go of slowly, at the desk or at the phone, the sound runs a thousandth
/// faster, and over 0.2 s a tone then falls out of step with a steady one, a high one most.
fn amp(x: &[f32], side: usize, f: f32) -> f32 {
    const PIECE: usize = 960;
    let pieces = x.as_chunks::<{ 2 * PIECE }>().0;
    let one = |x: &[f32; 2 * PIECE]| {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (k, frame) in x.as_chunks::<2>().0.iter().enumerate() {
            let a = 2.0 * std::f64::consts::PI * f64::from(f) * k as f64 / 48_000.0;
            let v = f64::from(frame[side]);
            re += v * a.cos();
            im -= v * a.sin();
        }
        2.0 * (re * re + im * im).sqrt() / PIECE as f64
    };
    (pieces.iter().map(one).sum::<f64>() / pieces.len().max(1) as f64) as f32
}

fn db(x: f32) -> f32 {
    10f32.powf(x / 20.0)
}

/// Waits (up to 12 s: beside CPU-heavy tests a desk's first seconds came through in
/// pieces) until each (side, tone, amplitude) holds: within 1.5 dB, or under 0.01 for 0.
fn expect(p: &Player, what: &str, want: &[(usize, f32, f32)]) {
    let end = Instant::now() + Duration::from_secs(12);
    loop {
        let x = p.recent(9600);
        let got: Vec<f32> = want.iter().map(|&(s, f, _)| amp(&x, s, f)).collect();
        let ok = x.len() == 2 * 9600
            && want.iter().zip(&got).all(|(&(_, _, w), &g)| {
                if w == 0.0 {
                    g < 0.01
                } else {
                    (20.0 * (g / w).log10()).abs() < 1.5
                }
            });
        if ok {
            return;
        }
        assert!(
            Instant::now() < end,
            "{what}: want {want:?}, got {got:?}; {}",
            p.how_it_ran()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The receiver's events so far.
fn events(rx: &Receiver) -> Vec<Event> {
    std::iter::from_fn(|| rx.next_event(Duration::ZERO)).collect()
}

/// Unicast on the desk's own machine: the mix heard at its levels and pans (a pair by its
/// balance); the phone's mute, solo, master and a drag reach the desk; the sound
/// person's change reaches the phone; the latency is stated.
#[test]
fn a_phone_mixes_the_flow_and_follows_the_mix_both_ways() {
    let d = Desk::new(
        "mix",
        Opts {
            pair: true,
            ..Default::default()
        },
    );
    let rx = Receiver::connect(d.config()).unwrap();
    let chans = rx.channels();
    assert_eq!(
        chans.iter().map(|c| (c.id, c.pair)).collect::<Vec<_>>(),
        [(1, None), (2, None), (3, Some(4)), (4, Some(3))]
    );
    assert_eq!(chans[0].name, "Kick");
    // Connecting waits only briefly for the mix: on a busy machine it may come after.
    wait_for("the mix, after connecting", Duration::from_secs(3), || {
        rx.mix().is_some()
    });
    let m = rx.mix().expect("the mix, after connecting");
    assert_eq!((m.id.as_str(), m.channels[&1].level_db), ("drums", -6.0));
    let p = play(&d, &rx);
    let half = AMP * db(-6.0);
    expect(
        &p,
        "the mix as saved",
        &[
            (0, 500.0, half),
            (1, 500.0, 0.0),
            (0, 1500.0, 0.0),
            (1, 1500.0, AMP),
            (0, 2400.0, AMP),
            (1, 2400.0, 0.0),
            (0, 3600.0, 0.0),
            (1, 3600.0, AMP),
        ],
    );
    let st = rx.status();
    assert!(st.connected && st.push, "{st:?}");
    assert_eq!((st.transport, st.channels), (Transport::Unicast, 4));
    // The delay stated is the sum of its parts. (What the buffer is on a quiet network: the
    // converter, the last stage and the safety; more where this machine is loaded.)
    assert!((1.0..=100.0).contains(&st.target_ms), "{st:?}");
    let way_ms = st.latency_ms - st.desk_ms - st.buffer_ms - st.output_ms;
    assert!((-0.1..50.0).contains(&way_ms), "{st:?}");
    // (The block of 5 ms, and what this machine calls for it too early.)
    assert!((4.9..20.0).contains(&st.output_ms), "{st:?}");
    // The phone: mute, solo, master.
    rx.set_mute(1, true).unwrap();
    expect(&p, "channel 1 muted", &[(0, 500.0, 0.0), (1, 1500.0, AMP)]);
    wait_for("the mute on the desk", Duration::from_secs(3), || {
        d.mix()["channels"]["1"]["mute"] == true
    });
    rx.set_mute(1, false).unwrap();
    rx.set_solo(2, true).unwrap();
    expect(
        &p,
        "channel 2 soloed",
        &[
            (0, 500.0, 0.0),
            (1, 1500.0, AMP),
            (0, 2400.0, 0.0),
            (1, 3600.0, 0.0),
        ],
    );
    rx.set_solo(2, false).unwrap();
    rx.set_master(-6.0).unwrap();
    expect(
        &p,
        "master −6",
        &[(0, 500.0, half * db(-6.0)), (1, 1500.0, half)],
    );
    wait_for("the master on the desk", Duration::from_secs(3), || {
        d.mix()["master_db"] == -6.0
    });
    assert_eq!(d.mix()["channels"]["2"]["solo"], false);
    // The sound person changes the musician's mix: heard on the phone.
    let _ = events(&rx);
    d.c.iem_mix(&json!({"id": "drums", "channels": {"2": {"level_db": -12.0}}}))
        .unwrap();
    wait_for(
        "the desk's change on the phone",
        Duration::from_secs(3),
        || rx.mix().unwrap().channels[&2].level_db == -12.0,
    );
    expect(&p, "the desk's change", &[(1, 1500.0, AMP * db(-18.0))]);
    assert!(events(&rx).contains(&Event::MixChanged));
    // The pair's balance, by its right side's id: its left side halved.
    rx.set_pan(4, 0.5).unwrap();
    expect(
        &p,
        "the pair's balance",
        &[
            (0, 2400.0, AMP * 0.5 * db(-6.0)),
            (1, 3600.0, AMP * db(-6.0)),
        ],
    );
    wait_for("the balance on the desk", Duration::from_secs(3), || {
        d.mix()["channels"]["3"]["pan"] == 0.5
    });
    // A drag: many changes quickly; the desk ends at the last, the phone too.
    for k in 0..60 {
        rx.set_level(1, -40.0 + k as f32 * 0.5).unwrap();
        std::thread::sleep(Duration::from_millis(3));
    }
    wait_for("the drag's end on the desk", Duration::from_secs(3), || {
        d.mix()["channels"]["1"]["level_db"] == -10.5
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rx.mix().unwrap().channels[&1].level_db, -10.5);
    // A channel out of the mix and back.
    rx.set_in_mix(2, false).unwrap();
    expect(&p, "channel 2 out", &[(1, 1500.0, 0.0)]);
    wait_for("channel 2 out on the desk", Duration::from_secs(3), || {
        d.mix()["channels"]["2"].is_null()
    });
    assert_eq!(rx.set_level(9, 0.0), Err(Error::UnknownChannel(9)));
    drop(p);
    rx.close();
    wait_for(
        "the session's end at the desk",
        Duration::from_secs(3),
        || {
            d.c.state()["iem"]["phones"]
                .as_array()
                .is_some_and(Vec::is_empty)
        },
    );
}

/// A desk on a machine in a site: the phone pins the site CA alone (as from the Site
/// Manager's `GET /api/v1/site_ca`) and reaches the desk by address; the desk's own
/// self-signed certificate is no longer what its network port presents.
#[test]
fn the_site_ca_pinned() {
    let d = Desk::new(
        "site",
        Opts {
            tls: true,
            site: true,
            ..Default::default()
        },
    );
    let ca = d.in_site.as_ref().unwrap().ca.clone();
    let rx = Receiver::connect(Config {
        trust: Some(Trust::Certificate(ca.clone())),
        ..d.config()
    })
    .unwrap();
    assert!(rx.status().session);
    let p = play(&d, &rx);
    expect(
        &p,
        "with the site CA pinned",
        &[(0, 500.0, AMP * db(-6.0)), (1, 1500.0, AMP)],
    );
    drop(p);
    drop(rx);
    // The desk's machine by its fingerprint as well; another machine of the site isn't it.
    let fp = d.in_site.as_ref().unwrap()._member.fingerprint();
    let of = |machine: String| {
        Receiver::connect(Config {
            trust: Some(Trust::Certificate(ca.clone())),
            machine: Some(machine),
            ..d.config()
        })
    };
    assert!(of(fp).unwrap().status().session);
    let e = of("00".repeat(32)).err().unwrap();
    assert!(matches!(e, Error::Tls(_)), "{e:?}");
    let e = of("00".into()).err().unwrap();
    assert!(matches!(e, Error::Config(_)), "{e:?}");
    let (own, _) = d.cert.clone().unwrap();
    let e = Receiver::connect(Config {
        trust: Some(Trust::Certificate(own)),
        ..d.config()
    })
    .err()
    .unwrap();
    assert!(matches!(e, Error::Tls(_)), "{e:?}");
}

/// The network's way: HTTPS with the desk's certificate pinned (or its fingerprint), a
/// musician's `iem:` token that names its mix, refusals as typed errors, a read token
/// that may listen but not change the mix.
#[test]
fn tokens_and_a_pinned_certificate() {
    let d = Desk::new(
        "tokens",
        Opts {
            tokens: true,
            tls: true,
            ..Default::default()
        },
    );
    let (der, fp) = d.cert.clone().unwrap();
    let alice = d.token("alice", "iem:drums");
    let base = Config {
        token: alice.clone(),
        trust: Some(Trust::Certificate(der.clone())),
        mix: None,
        ..d.config()
    };
    let rx = Receiver::connect(base.clone()).unwrap();
    assert_eq!(rx.mix().unwrap().id, "drums", "the token's own mix");
    let p = play(&d, &rx);
    expect(
        &p,
        "over the network's way",
        &[(0, 500.0, AMP * db(-6.0)), (1, 1500.0, AMP)],
    );
    rx.set_level(2, -3.0).unwrap();
    wait_for(
        "the musician's change on the desk",
        Duration::from_secs(3),
        || d.mix()["channels"]["2"]["level_db"] == -3.0,
    );
    drop(p);
    drop(rx);
    // The fingerprint does as well.
    let rx = Receiver::connect(Config {
        trust: Some(Trust::Sha256(fp)),
        ..base.clone()
    })
    .unwrap();
    assert!(rx.status().session);
    drop(rx);
    // Refusals.
    let other = Trust::Sha256("00".repeat(32));
    let e = Receiver::connect(Config {
        trust: Some(other),
        ..base.clone()
    })
    .err()
    .unwrap();
    assert!(matches!(e, Error::Tls(_)), "{e:?}");
    let e = Receiver::connect(Config {
        token: String::new(),
        ..base.clone()
    })
    .err()
    .unwrap();
    assert!(matches!(e, Error::TokenNeeded(_)), "{e:?}");
    let forged = {
        let k = KeyFile::generate().unwrap();
        let c = Claims::new(
            &d.site,
            "eve",
            "eve",
            "desk",
            "m1",
            Scope::parse("iem:drums").unwrap(),
            idn_common::epoch::secs(),
            600,
        )
        .unwrap();
        token::sign(&c, &k).unwrap()
    };
    let e = Receiver::connect(Config {
        token: forged,
        ..base.clone()
    })
    .err()
    .unwrap();
    assert!(matches!(e, Error::TokenRefused(_)), "{e:?}");
    // A read token: listens (its mix named).
    let rx = Receiver::connect(Config {
        token: d.token("bob", "read"),
        mix: Some("drums".into()),
        ..base.clone()
    })
    .unwrap();
    let st = rx.status();
    assert!(st.session, "{st:?}");
    assert_eq!(rx.mix().unwrap().id, "drums");
    // Its changes are refused by the desk: the desk's value comes back.
    let before = rx.mix().unwrap().master_db;
    rx.set_master(-20.0).unwrap();
    wait_for("the refusal", Duration::from_secs(3), || {
        events(&rx)
            .iter()
            .any(|e| matches!(e, Event::Error(Error::Desk(_))))
    });
    wait_for("the desk's value back", Duration::from_secs(3), || {
        rx.mix().unwrap().master_db == before
    });
}

/// A phone listening while the site withdraws its user's tokens: within a few seconds
/// the desk drops it (no longer in `iem.phones`) and the phone says so (`session` false,
/// the refusal its error and an event) and plays silence; with a fresh token it listens
/// again.
#[test]
fn a_withdrawn_token_ends_the_session() {
    let d = Desk::new(
        "withdrawn",
        Opts {
            tokens: true,
            tls: true,
            ..Default::default()
        },
    );
    let (der, _) = d.cert.clone().unwrap();
    let user = "phone:abc";
    let rx = Receiver::connect(Config {
        token: d.token(user, "iem:drums"),
        trust: Some(Trust::Certificate(der)),
        mix: None,
        ..d.config()
    })
    .unwrap();
    let p = play(&d, &rx);
    let heard = [(0, 500.0, AMP * db(-6.0)), (1, 1500.0, AMP)];
    expect(&p, "the mix", &heard);
    let listed = || {
        d.c.state()["iem"]["phones"]
            .as_array()
            .is_some_and(|l| l.iter().any(|x| x["user"] == user))
    };
    assert!(listed());
    let _ = events(&rx);
    // The tokens issued before the next second withdrawn (this one's included).
    let at = idn_common::epoch::secs() + 1;
    d.withdraw(user, at);
    wait_for("the refusal at the phone", Duration::from_secs(10), || {
        let st = rx.status();
        !st.session && st.error.as_deref().is_some_and(|e| e.contains("withdrawn"))
    });
    assert!(!listed());
    expect(&p, "silence", &[(0, 500.0, 0.0), (1, 1500.0, 0.0)]);
    assert!(
        events(&rx)
            .iter()
            .any(|e| matches!(e, Event::Error(Error::TokenRefused(_)))),
        "the refusal an event"
    );
    // A fresh token, issued since: listening again.
    assert!(wait_until(Duration::from_secs(3), || {
        idn_common::epoch::secs() >= at
    }));
    rx.set_token(&d.token(user, "iem:drums"));
    wait_for("the session again", Duration::from_secs(10), || {
        rx.status().session
    });
    expect(&p, "the mix again", &heard);
    assert!(listed());
    assert_eq!(rx.status().error, None);
}

/// A musician's token of two mixes: the first played until the phone picks another,
/// which it does without reconnecting; the desk's list of who is on each mix follows,
/// and its changes go to the mix it plays. A mix not its token's is refused.
#[test]
fn one_token_of_two_mixes_switches_without_reconnecting() {
    let d = Desk::new(
        "two-mixes",
        Opts {
            tokens: true,
            tls: true,
            ..Default::default()
        },
    );
    assert_eq!(d.c.iem_mix_add("Keys", None).unwrap(), "keys");
    d.c.iem_mix(&json!({"id": "keys", "channels": {"3": {}}}))
        .unwrap();
    assert_eq!(d.c.iem_mix_add("Bass", None).unwrap(), "bass");
    let (der, _) = d.cert.clone().unwrap();
    let rx = Receiver::connect(Config {
        token: d.token("alice", "iem:drums,keys"),
        trust: Some(Trust::Certificate(der)),
        mix: None,
        ..d.config()
    })
    .unwrap();
    assert_eq!(rx.mix().unwrap().id, "drums", "the token's first mix");
    let ids: Vec<String> = rx.mixes().into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["drums", "keys"]);
    let on = |mix: &str| -> Vec<Value> {
        d.c.state()["iem"]["mixes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == mix)
            .unwrap()["who"]
            .as_array()
            .unwrap()
            .clone()
    };
    wait_for("alice on drums", Duration::from_secs(3), || {
        on("drums").iter().any(|w| w["user"] == "alice")
    });
    let subscribes = rx.status().subscribes;
    let _ = events(&rx);
    rx.set_mix("keys").unwrap();
    assert_eq!(rx.mix().unwrap().id, "keys");
    let seen = events(&rx);
    assert!(
        seen.iter().any(|e| matches!(e, Event::MixChanged)),
        "{seen:?}"
    );
    wait_for("alice on keys, not drums", Duration::from_secs(3), || {
        on("keys").iter().any(|w| w["user"] == "alice") && on("drums").is_empty()
    });
    // Its changes go to the mix it plays now.
    rx.set_level(3, -4.0).unwrap();
    wait_for("the change on keys", Duration::from_secs(3), || {
        d.c.state()["iem"]["mixes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "keys" && m["channels"]["3"]["level_db"] == -4.0)
    });
    assert_eq!(d.mix()["channels"]["3"]["level_db"], 0.0, "drums untouched");
    // Not its token's: refused, and the mix played stays.
    assert!(matches!(rx.set_mix("bass"), Err(Error::NoMix(_))));
    assert_eq!(rx.mix().unwrap().id, "keys");
    let st = rx.status();
    assert!(st.session, "{st:?}");
    assert_eq!(st.subscribes, subscribes, "the same session throughout");
    assert!(
        !events(&rx)
            .iter()
            .any(|e| matches!(e, Event::PushDisconnected { .. })),
        "the push channel stayed"
    );
}

/// A relay between the phone and the desk that loses, reorders and repeats packets:
/// the sound stays continuous (concealed); then the path goes dark long enough for the
/// desk to forget the session, and the phone subscribes again (UNKNOWN).
#[test]
fn loss_reordering_and_a_dark_path() {
    let d = Desk::new(
        "lossy",
        Opts {
            timeout: Some(Duration::from_millis(1500)),
            ..Default::default()
        },
    );
    let desk: SocketAddr = ([127, 0, 0, 1], d.udp()).into();
    let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
    relay
        .set_read_timeout(Some(Duration::from_millis(1)))
        .unwrap();
    let rport = relay.local_addr().unwrap().port();
    let dark = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let counts = Arc::new(Mutex::new((0u32, 0u32, 0u32)));
    {
        let (dark, stop, counts) = (dark.clone(), stop.clone(), counts.clone());
        std::thread::spawn(move || {
            let mut phone: Option<SocketAddr> = None;
            let mut held: Vec<(Instant, Vec<u8>)> = Vec::new();
            let mut seed = 0x2545_f491_4f6c_dd1du64;
            let mut rnd = move || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % 1000) as u32
            };
            let mut buf = [0u8; 5000];
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                if let Some(ph) = phone {
                    held.retain(|(t, b)| {
                        if *t <= now {
                            let _ = relay.send_to(b, ph);
                            false
                        } else {
                            true
                        }
                    });
                }
                let Ok((n, from)) = relay.recv_from(&mut buf) else {
                    continue;
                };
                if dark.load(Ordering::Relaxed) {
                    continue;
                }
                let b = buf[..n].to_vec();
                if from != desk {
                    phone = Some(from);
                    let _ = relay.send_to(&b, desk);
                    continue;
                }
                let Some(ph) = phone else { continue };
                let audio = b.get(3) == Some(&1);
                let r = rnd();
                let mut c = counts.lock_ok();
                if audio && r < 50 {
                    c.0 += 1; // lost (5%)
                } else if audio && r < 150 {
                    c.1 += 1; // late by 8–12 ms (10%): reordered
                    held.push((now + Duration::from_millis(8 + u64::from(r % 5)), b));
                } else {
                    let _ = relay.send_to(&b, ph);
                    if audio && r < 180 {
                        c.2 += 1; // twice (3%)
                        let _ = relay.send_to(&b, ph);
                    }
                }
            }
        });
    }
    let rx = Receiver::connect(Config {
        udp_port: Some(rport),
        ..d.config()
    })
    .unwrap();
    let p = play(&d, &rx);
    expect(
        &p,
        "through the relay",
        &[(0, 500.0, AMP * db(-6.0)), (1, 1500.0, AMP)],
    );
    std::thread::sleep(Duration::from_secs(3));
    // Continuous: no 5 ms of the last 2.5 s far below the tone's level.
    let x = p.recent(120_000);
    let want = AMP * db(-6.0) / std::f32::consts::SQRT_2;
    let worst = x
        .as_chunks::<480>()
        .0
        .iter()
        .map(|w| (w.iter().step_by(2).map(|v| v * v).sum::<f32>() / 240.0).sqrt())
        .fold(f32::MAX, f32::min);
    let st = rx.status();
    let (lost, late, twice) = *counts.lock_ok();
    eprintln!(
        "relay: {lost} lost, {late} reordered, {twice} twice; phone: {:?}, loss {:.1}%, \
         buffer {:.1} ms (target {:.1}); quietest 5 ms {:.3} of {want:.3}",
        st.counters, st.loss_pct, st.buffer_ms, st.target_ms, worst
    );
    // The tone without a gap: in a release build (the full run's release half). A debug
    // build's unoptimized receiver, beside the rest of a full run, heard a 15 ms gap
    // twice (2026-11-19), passing alone every time; its counters are checked in both.
    if !cfg!(debug_assertions) {
        assert!(worst > want * 0.3, "a gap: {worst} of {want}");
    }
    let c = st.counters;
    assert!(c.duplicates > 0 && c.concealed > 0, "{c:?}");
    assert!(st.loss_pct > 0.5, "{st:?}");
    // Dark for 2.5 s: the desk forgets the session; the phone comes back by itself.
    let _ = events(&rx);
    let subs = rx.status().subscribes;
    dark.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(2500));
    dark.store(false, Ordering::Relaxed);
    wait_for("sound again", Duration::from_secs(6), || {
        let st = rx.status();
        st.connected && st.subscribes > subs
    });
    expect(&p, "after the dark", &[(1, 1500.0, AMP)]);
    assert!(
        events(&rx)
            .iter()
            .any(|e| matches!(e, Event::Disconnected { .. })),
    );
    stop.store(true, Ordering::Relaxed);
}

/// Multicast on this host, when its network carries it to itself (else said and
/// skipped); auto picks a way that works.
#[test]
fn multicast_and_auto() {
    let d = Desk::new("mcast", Opts::default());
    let rx = Receiver::connect(Config {
        transport: Transport::Multicast,
        ..d.config()
    })
    .unwrap();
    let got = wait_until(Duration::from_secs(3), || rx.status().connected);
    if got {
        assert_eq!(rx.status().transport, Transport::Multicast);
        let p = play(&d, &rx);
        expect(&p, "by multicast", &[(1, 1500.0, AMP)]);
        let ph = &d.c.state()["iem"]["phones"][0];
        assert_eq!(
            (ph["multicast"].as_bool(), ph["unicast"].as_bool()),
            (Some(true), Some(false))
        );
    } else {
        idn_common::testing::skip(
            "network",
            format!(
                "no audio by multicast on this host ({:?})",
                rx.status().error
            ),
        );
    }
    drop(rx);
    let rx = Receiver::connect(Config {
        transport: Transport::Auto,
        multicast_wait: Duration::from_millis(800),
        ..d.config()
    })
    .unwrap();
    let p = play(&d, &rx);
    expect(&p, "auto", &[(1, 1500.0, AMP)]);
    let st = rx.status();
    eprintln!("auto: {:?}", st.transport);
    assert_eq!(st.asked, Transport::Auto);
    // The phone picks unicast now: a switch only from multicast (auto already fell back
    // to unicast here would make the switch a no-op that tests nothing).
    if st.transport != Transport::Multicast {
        idn_common::testing::skip(
            "network",
            "auto fell back to unicast on this host: no switch to it",
        );
        return;
    }
    rx.set_transport(Transport::Unicast).unwrap();
    wait_for("unicast at the desk", Duration::from_secs(4), || {
        d.c.state()["iem"]["phones"][0]["unicast"] == true
    });
    expect(&p, "unicast after", &[(1, 1500.0, AMP)]);
}

/// Replacing the event callback waits for its calls in flight, so a C caller may free
/// its `user` pointer once `idn_iem_set_event_callback` returns (wide run 2026-12-03);
/// set from within the callback itself, it doesn't wait for itself.
#[test]
fn replacing_the_event_callback_waits_for_its_calls() {
    let d = Desk::new("cbwait", Opts::default());
    let rx = Arc::new(Receiver::connect(d.config()).unwrap());
    let entered = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    {
        let (entered, done) = (entered.clone(), done.clone());
        rx.set_event_callback(Some(Box::new(move |_: &Event| {
            entered.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            done.store(true, Ordering::SeqCst);
        })));
    }
    d.c.iem_mix(&json!({"id": "drums", "master_db": -2.0}))
        .unwrap();
    wait_for("a call of the callback", Duration::from_secs(3), || {
        entered.load(Ordering::SeqCst)
    });
    rx.set_event_callback(None);
    assert!(
        done.load(Ordering::SeqCst),
        "set_event_callback returned with a call of the old callback in flight"
    );
    // From within the callback: replaced at once, no deadlock.
    let cleared = Arc::new(AtomicBool::new(false));
    {
        let (weak, cleared) = (Arc::downgrade(&rx), cleared.clone());
        rx.set_event_callback(Some(Box::new(move |_: &Event| {
            if let Some(rx) = weak.upgrade() {
                rx.set_event_callback(None);
                // (Let go first: the last one dropped here would join this thread.)
                drop(rx);
                cleared.store(true, Ordering::SeqCst);
            }
        })));
    }
    d.c.iem_mix(&json!({"id": "drums", "master_db": -3.0}))
        .unwrap();
    wait_for(
        "the callback cleared from within",
        Duration::from_secs(3),
        || cleared.load(Ordering::SeqCst),
    );
}

static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

extern "C" fn on_event(_user: *mut std::ffi::c_void, json: *const std::ffi::c_char) {
    // SAFETY: the library gives a NUL-terminated string for the call.
    let s = unsafe { std::ffi::CStr::from_ptr(json) }.to_str().unwrap();
    assert!(s.starts_with("{\"type\""), "{s}");
    CALLS.fetch_add(1, Ordering::Relaxed);
}

/// The meters (idn-iem.md §I.7.1): asked for, the desk's level of each flow channel
/// comes over the push channel; this phone's own output meter follows what it plays;
/// off, the desk's are gone.
#[test]
fn meters_from_the_desk_and_the_phones_own() {
    let d = Desk::new("meters", Opts::default());
    let rx = Receiver::connect(d.config()).unwrap();
    let _p = play(&d, &rx);
    let m = rx.meters();
    assert!(
        !m.on && m.channels.is_empty() && m.received.is_none(),
        "{m:?}"
    );
    rx.set_meters(true);
    // Channel 1: its 0.25 tone, about −12 dB peak, −15 dB RMS.
    wait_for("the desk's meters", Duration::from_secs(5), || {
        rx.meters()
            .channels
            .get(&1)
            .is_some_and(|l| (-16.0..=-8.0).contains(&l.peak_db) && l.rms_db < l.peak_db)
    });
    // This phone's own: heard a delay after the desk had it.
    wait_for("the phone's own output", Duration::from_secs(5), || {
        rx.meters()
            .output
            .iter()
            .any(|l| l.peak_db > -40.0 && l.rms_db < l.peak_db)
    });
    let m = rx.meters();
    assert!(m.on && m.received.is_some() && m.seq > 0, "{m:?}");
    assert_eq!(
        m.channels.keys().copied().collect::<Vec<_>>(),
        rx.channels().iter().map(|c| c.id).collect::<Vec<_>>()
    );
    let seq = m.seq;
    wait_for("more of them", Duration::from_secs(2), || {
        rx.meters().seq > seq
    });
    rx.set_meters(false);
    let m = rx.meters();
    assert!(
        !m.on && m.channels.is_empty() && m.received.is_none(),
        "{m:?}"
    );
}

/// The C ABI from end to end: connect, render, change, read JSON, events, refusals.
#[test]
fn the_c_abi() {
    use idn_iem::ffi::*;
    use std::ffi::{CStr, CString};
    let d = Desk::new("cabi", Opts::default());
    let take = |p: *mut std::ffi::c_char| -> Value {
        assert!(!p.is_null());
        // SAFETY: from the library, freed once below.
        let v = serde_json::from_str(unsafe { CStr::from_ptr(p) }.to_str().unwrap()).unwrap();
        // SAFETY: as above.
        unsafe { idn_iem_string_free(p) };
        v
    };
    let cfg = CString::new(
        json!({"desk": format!("127.0.0.1:{}", d.port), "mix": "drums", "transport": "unicast"})
            .to_string(),
    )
    .unwrap();
    let mut code = 1;
    let mut err = [0 as std::ffi::c_char; 256];
    // SAFETY: valid arguments throughout.
    unsafe {
        let h = idn_iem_connect(
            cfg.as_ptr(),
            std::ptr::null(),
            0,
            &mut code,
            err.as_mut_ptr(),
            err.len(),
        );
        assert!(!h.is_null() && code == IDN_IEM_OK);
        assert_eq!(idn_iem_set_output_latency_ms(h, 12.0), IDN_IEM_OK);
        let mut buf = vec![0f32; 2 * 240];
        let start = Instant::now();
        let (mut heard, mut output_ms) = (0.0f32, 0.0f64);
        for k in 0..300u64 {
            assert_eq!(idn_iem_render(h, buf.as_mut_ptr(), 240), IDN_IEM_OK);
            heard = heard.max(buf.iter().fold(0.0, |a, v| a.max(v.abs())));
            if k >= 200 {
                let st = take(idn_iem_status_json(h));
                output_ms = output_ms.max(st["output_ms"].as_f64().unwrap());
            }
            let next = start + Duration::from_micros(5000 * (k + 1));
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        assert!(heard > 0.1, "{heard}");
        // The block of 5 ms and the output's own delay. (A call that comes late has less of
        // it before it: the most of the last half second.)
        assert!((15.0..=17.5).contains(&output_ms), "{output_ms}");
        assert_eq!(idn_iem_set_level(h, 2, -9.0), IDN_IEM_OK);
        assert_eq!(idn_iem_set_mute(h, 1, 1), IDN_IEM_OK);
        assert_eq!(idn_iem_set_master(h, -1.0), IDN_IEM_OK);
        assert_eq!(idn_iem_set_level(h, 40, 0.0), IDN_IEM_UNKNOWN_CHANNEL);
        assert_eq!(idn_iem_set_level(h, 2, f32::NAN), IDN_IEM_CONFIG);
        let m = take(idn_iem_mix_json(h));
        assert_eq!(
            (m["id"].as_str(), m["channels"]["2"]["level_db"].as_f64()),
            (Some("drums"), Some(-9.0))
        );
        wait_for(
            "the C side's change on the desk",
            Duration::from_secs(3),
            || {
                d.mix()["channels"]["2"]["level_db"] == -9.0
                    && d.mix()["channels"]["1"]["mute"] == true
            },
        );
        let ch = take(idn_iem_channels_json(h));
        assert_eq!(ch.as_array().map(Vec::len), Some(3));
        let st = take(idn_iem_status_json(h));
        assert_eq!(
            (st["session"].as_bool(), st["transport"].as_str()),
            (Some(true), Some("unicast"))
        );
        let ev = take(idn_iem_next_event(h, 1000));
        assert!(ev["type"].is_string(), "{ev}");
        assert_eq!(idn_iem_set_transport(h, 7), IDN_IEM_BAD_ARGUMENT);
        assert_eq!(idn_iem_set_meters(h, 1), IDN_IEM_OK);
        assert_eq!(
            idn_iem_set_meters(std::ptr::null(), 1),
            IDN_IEM_BAD_ARGUMENT
        );
        let m = take(idn_iem_meters_json(h));
        assert_eq!(m["on"], true, "{m}");
        assert!(m["output"][0][0].as_f64().unwrap() > -60.0, "{m}");
        assert_eq!(idn_iem_set_meters(h, 0), IDN_IEM_OK);
        assert_eq!(
            idn_iem_set_event_callback(h, Some(on_event), std::ptr::null_mut()),
            IDN_IEM_OK
        );
        d.c.iem_mix(&json!({"id": "drums", "master_db": -2.0}))
            .unwrap();
        wait_for(
            "an event through the callback",
            Duration::from_secs(3),
            || CALLS.load(Ordering::Relaxed) > 0,
        );
        assert_eq!(
            idn_iem_set_event_callback(h, None, std::ptr::null_mut()),
            IDN_IEM_OK
        );
        assert!(
            !CStr::from_ptr(idn_iem_version())
                .to_str()
                .unwrap()
                .is_empty()
        );
        // The other setters, each its own control: the desk has what was set.
        let of = |ch: &str, key: &str| d.mix()["channels"][ch][key].clone();
        assert_eq!(idn_iem_set_pan(h, 2, 0.25), IDN_IEM_OK);
        assert_eq!(idn_iem_set_solo(h, 2, 1), IDN_IEM_OK);
        wait_for("the pan and the solo", Duration::from_secs(3), || {
            of("2", "pan") == 0.25 && of("2", "solo") == true
        });
        assert_eq!(of("2", "mute"), false);
        assert_eq!(idn_iem_set_in_mix(h, 2, 0), IDN_IEM_OK);
        wait_for("channel 2 out of the mix", Duration::from_secs(3), || {
            d.mix()["channels"]["2"].is_null()
        });
        // The mixes it may play, one picked, and one that isn't there.
        let mixes = take(idn_iem_mixes_json(h));
        assert_eq!(mixes, json!([{"id": "drums", "name": "Drums"}]));
        let (drums, none) = (c"drums", c"none");
        assert_eq!(idn_iem_set_mix(h, drums.as_ptr()), IDN_IEM_OK);
        assert_eq!(idn_iem_set_mix(h, none.as_ptr()), IDN_IEM_NO_MIX);
        assert_eq!(idn_iem_set_mix(h, std::ptr::null()), IDN_IEM_BAD_ARGUMENT);
        assert_eq!(take(idn_iem_mix_json(h))["id"], "drums");
        // A token (this desk asks for none): signed in again with it.
        assert_eq!(idn_iem_set_token(h, std::ptr::null()), IDN_IEM_BAD_ARGUMENT);
        assert_eq!(idn_iem_set_token(h, c"".as_ptr()), IDN_IEM_OK);
        wait_for("the session again", Duration::from_secs(5), || {
            take(idn_iem_status_json(h))["session"] == true
        });
        // Built without a sound output of its own: said.
        if !cfg!(feature = "play") {
            let r = idn_iem_play_start(h, std::ptr::null());
            assert_eq!(r, IDN_IEM_UNSUPPORTED);
        }
        assert_eq!(idn_iem_play_stop(h), IDN_IEM_OK);
        idn_iem_free(h);
        // Refused: no desk there.
        let none = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let cfg = CString::new(json!({"desk": format!("127.0.0.1:{none}")}).to_string()).unwrap();
        let h = idn_iem_connect(
            cfg.as_ptr(),
            std::ptr::null(),
            0,
            &mut code,
            err.as_mut_ptr(),
            err.len(),
        );
        assert!(h.is_null());
        assert_eq!(code, IDN_IEM_IO, "{:?}", CStr::from_ptr(err.as_ptr()));
        let bad = CString::new("{").unwrap();
        assert!(
            idn_iem_connect(
                bad.as_ptr(),
                std::ptr::null(),
                0,
                &mut code,
                std::ptr::null_mut(),
                0
            )
            .is_null()
        );
        assert_eq!(code, IDN_IEM_CONFIG);
        assert_eq!(
            idn_iem_render(std::ptr::null(), buf.as_mut_ptr(), 1),
            IDN_IEM_BAD_ARGUMENT
        );
    }
}

/// The talkback C ABI without a Voice server: a configuration that can't work is
/// refused with its reason; one that can returns at once, holds the talk until the
/// channel is joined, says so in its status, and is freed.
#[cfg(feature = "talkback")]
#[test]
fn the_talkback_c_abi() {
    use idn_iem::ffi::*;
    use std::ffi::{CStr, CString};
    let none = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let voice = json!({"https": format!("http://127.0.0.1:{none}"), "talkback": ["Band talkback"]});
    let mut code = 1;
    let mut err = [0 as std::ffi::c_char; 256];
    // SAFETY: valid arguments throughout.
    unsafe {
        let bad = CString::new(json!({"voice": voice}).to_string()).unwrap();
        let h = idn_iem_talkback_connect(
            bad.as_ptr(),
            None,
            std::ptr::null_mut(),
            &mut code,
            err.as_mut_ptr(),
            err.len(),
        );
        assert!(h.is_null());
        assert_eq!(code, IDN_IEM_CONFIG);
        assert!(
            CStr::from_ptr(err.as_ptr())
                .to_str()
                .unwrap()
                .contains("token")
        );
        let off =
            CString::new(json!({"voice": {"enabled": false}, "token": "idn1.a.b"}).to_string())
                .unwrap();
        let h = idn_iem_talkback_connect(
            off.as_ptr(),
            None,
            std::ptr::null_mut(),
            &mut code,
            std::ptr::null_mut(),
            0,
        );
        assert!(h.is_null() && code == IDN_IEM_CONFIG);

        let cfg = CString::new(json!({"voice": voice, "token": "idn1.a.b"}).to_string()).unwrap();
        let h = idn_iem_talkback_connect(
            cfg.as_ptr(),
            None,
            std::ptr::null_mut(),
            &mut code,
            err.as_mut_ptr(),
            err.len(),
        );
        assert!(!h.is_null() && code == IDN_IEM_OK);
        assert_eq!(idn_iem_talkback_start(h), IDN_IEM_OK);
        let mic = [0.1f32; 882];
        assert_eq!(
            idn_iem_talkback_feed(h, mic.as_ptr(), 441, 44_100, 2),
            IDN_IEM_OK
        );
        assert_eq!(
            idn_iem_talkback_feed(h, mic.as_ptr(), 441, 44_100, 0),
            IDN_IEM_BAD_ARGUMENT
        );
        let p = idn_iem_talkback_status_json(h);
        assert!(!p.is_null());
        let st: Value = serde_json::from_str(CStr::from_ptr(p).to_str().unwrap()).unwrap();
        idn_iem_string_free(p);
        assert_eq!(
            (
                st["channel"].as_str(),
                st["held"].as_bool(),
                st["joined"].as_bool()
            ),
            (Some("Band talkback"), Some(true), Some(false)),
            "{st}"
        );
        assert_eq!(idn_iem_talkback_stop(h), IDN_IEM_OK);
        idn_iem_talkback_free(h);
        assert_eq!(
            idn_iem_talkback_start(std::ptr::null()),
            IDN_IEM_BAD_ARGUMENT
        );
        assert!(idn_iem_talkback_status_json(std::ptr::null()).is_null());
    }
}

/// What decoding and mixing 24 channels costs (run with `--release -- --ignored`): the
/// share of one core the audio thread spends.
#[test]
#[ignore = "timing"]
fn the_cost_of_24_channels() {
    use idn_iem::codec::{Decoder, Encoder};
    let frames = 2000; // 10 s
    let mut data = Vec::new();
    let mut enc = Encoder::new(240, 64_000).unwrap();
    for k in 0..frames {
        let pcm: Vec<f32> = (0..240)
            .map(|i| {
                0.3 * (2.0 * std::f32::consts::PI * 440.0 * (k * 240 + i) as f32 / 48_000.0).sin()
            })
            .collect();
        data.push(enc.encode(&pcm).unwrap().to_vec());
    }
    let mut decs: Vec<Decoder> = (0..24).map(|_| Decoder::new().unwrap()).collect();
    let mut out = vec![0f32; 480];
    let t = Instant::now();
    for f in &data {
        out.fill(0.0);
        for d in &mut decs {
            let pcm = d.decode(Some(f), 240).unwrap();
            for (k, x) in pcm.iter().enumerate() {
                out[2 * k] += x * 0.5;
                out[2 * k + 1] += x * 0.5;
            }
        }
    }
    let share = t.elapsed().as_secs_f64() / 10.0;
    eprintln!(
        "24 channels decoded and mixed: {:.1} % of a core",
        share * 100.0
    );
}
