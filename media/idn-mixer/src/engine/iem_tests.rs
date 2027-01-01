//! The IEM flow, its phones, and the mixes in snapshots (§M.26).

use super::*;
use idn_iem::wire::{self, Packet, Status};
use std::net::{SocketAddr, UdpSocket};

fn console(name: &str, f: impl FnOnce(&mut ConsoleConfig)) -> Arc<Console> {
    let mut cfg = ConsoleConfig {
        name: name.into(),
        channels: 4,
        inputs: 4,
        mdns: Some(false),
        iem: crate::iem::IemConfig {
            port: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    f(&mut cfg);
    Arc::new(Console::start(cfg).unwrap())
}

/// A sine on desk inputs `first..first+chans` in real time, until dropped.
struct Feeder {
    stop: Arc<AtomicBool>,
    t: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Feeder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.t.take() {
            let _ = t.join();
        }
    }
}

fn feed(c: &Arc<Console>, first: usize, chans: usize, amp: f32) -> Feeder {
    let stop = Arc::new(AtomicBool::new(false));
    let t = {
        let (c, stop) = (c.clone(), stop.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut pushed = 0usize;
            while !stop.load(Ordering::Relaxed) {
                // 40 ms ahead of the clock, in blocks of 96.
                let want = ((start.elapsed().as_secs_f64() + 0.04) * 48_000.0) as usize;
                while pushed < want {
                    let block: Vec<f32> = (pushed..pushed + 96)
                        .map(|i| {
                            amp * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin()
                        })
                        .collect();
                    let _ = c.feed("test", first, 48_000, &vec![block; chans]);
                    pushed += 96;
                }
                std::thread::sleep(Duration::from_millis(3));
            }
        })
    };
    Feeder { stop, t: Some(t) }
}

/// A phone on this machine.
struct Phone {
    c: Arc<Console>,
    sock: UdpSocket,
    desk: SocketAddr,
    client: u64,
    /// Its session's key, once it asked the desk's API ([`Phone::join`]), and its packets'
    /// count: one with the phone it moves to ([`Phone::moved`]).
    key: std::cell::RefCell<Option<wire::Key>>,
    count: std::rc::Rc<std::cell::Cell<u64>>,
}

impl Phone {
    fn new(c: &Arc<Console>, client: u64) -> Phone {
        let port = c.iem_description()["unicast"]["port"].as_u64().unwrap() as u16;
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        Phone {
            c: c.clone(),
            sock,
            desk: ([127, 0, 0, 1], port).into(),
            client,
            key: Default::default(),
            count: Default::default(),
        }
    }

    /// The same phone at another address.
    fn moved(&self) -> Phone {
        Phone {
            key: self.key.clone(),
            count: self.count.clone(),
            ..Phone::new(&self.c, self.client)
        }
    }

    /// The desk's API asked for the session's key, as the holder of `token` (none: this
    /// machine).
    fn join(&self, token: &str) -> Result<(), String> {
        let mut who = idn_web::Who::host("local");
        if !token.is_empty() {
            let check = self.c.shared.iem.tokens.as_ref().ok_or("no site")?;
            let claims = check.check(token).map_err(|e| e.to_string())?;
            who = idn_web::Who::host(&claims.sub);
            who.name.clone_from(&claims.name);
            who.scope = claims.scope.clone();
            who.token = Some(claims);
        }
        let d = self.c.iem_join(&who, &format!("{:016x}", self.client))?;
        let key = d["session"]["key"].as_str().unwrap();
        *self.key.borrow_mut() = Some(wire::Key::from_hex(key).unwrap());
        Ok(())
    }

    fn key(&self) -> wire::Key {
        self.key.borrow().clone().expect("joined")
    }

    fn next_count(&self) -> u64 {
        self.count.set(self.count.get() + 1);
        self.count.get()
    }

    /// Sends `p`; its bytes.
    fn send(&self, p: &Packet) -> Vec<u8> {
        let b = p.sealed(&self.key());
        self.sock.send_to(&b, self.desk).unwrap();
        b
    }

    /// The next REPLY within 2 s (audio skipped).
    fn reply(&self) -> wire::Reply {
        self.reply_within(Duration::from_secs(2)).expect("no reply")
    }

    /// The next REPLY within `d`, if one comes (audio skipped).
    fn reply_within(&self, d: Duration) -> Option<wire::Reply> {
        let end = Instant::now() + d;
        let mut buf = [0u8; 2048];
        while Instant::now() < end {
            if let Ok((n, _)) = self.sock.recv_from(&mut buf)
                && let Some(Packet::Reply(r)) = wire::parse(&buf[..n])
            {
                assert_eq!(r.client, self.client);
                assert!(self.key().holds(&buf[..n]), "{r:?}");
                return Some(r);
            }
        }
        None
    }

    /// A SUBSCRIBE under the key it has; its bytes.
    fn ask(&self, flags: u8) -> Vec<u8> {
        self.send(&Packet::Subscribe(wire::Subscribe {
            flow: 0,
            client: self.client,
            flags,
            count: self.next_count(),
        }))
    }

    /// Joined with `token`, and subscribed.
    fn subscribe(&self, flags: u8, token: &str) -> wire::Reply {
        self.join(token).unwrap();
        // (Paced: the desk takes five requests a second from one phone.)
        std::thread::sleep(Duration::from_millis(220));
        self.ask(flags);
        self.reply()
    }

    fn keepalive(&self) -> wire::Reply {
        self.send(&Packet::Keepalive {
            flow: 0,
            client: self.client,
            count: self.next_count(),
        });
        self.reply()
    }

    /// The AUDIO packets that come within `d`.
    fn audio(&self, d: Duration) -> Vec<wire::Audio> {
        let end = Instant::now() + d;
        let mut buf = [0u8; 2048];
        let mut out = Vec::new();
        while Instant::now() < end {
            if let Ok((n, _)) = self.sock.recv_from(&mut buf)
                && let Some(Packet::Audio(a)) = wire::parse(&buf[..n])
            {
                assert!(self.key().holds(&buf[..n]), "the session's own tag");
                out.push(a);
            }
        }
        out
    }
}

/// Each channel's frames decoded in order: the sound of those that came. (A missing one is
/// concealed for the decoder's sake and left out: how many come is looked at apart, and the
/// silence of a desk that stood still says nothing of a channel's level.)
fn decode(packets: &[wire::Audio]) -> BTreeMap<u16, Vec<f32>> {
    let mut frames: BTreeMap<u16, BTreeMap<u32, Vec<u8>>> = BTreeMap::new();
    for p in packets {
        for e in &p.entries {
            frames
                .entry(e.id)
                .or_default()
                .insert(p.seq, e.data.clone());
        }
    }
    frames
        .into_iter()
        .map(|(id, f)| {
            let mut d = idn_iem::codec::Decoder::new().unwrap();
            let mut out = Vec::new();
            let (first, last) = (*f.keys().next().unwrap(), *f.keys().last().unwrap());
            for seq in first..=last {
                let came = f.get(&seq).map(Vec::as_slice);
                let pcm = d.decode(came, idn_iem::FRAME_SAMPLES).unwrap();
                if came.is_some() {
                    out.extend_from_slice(pcm);
                }
            }
            (id, out)
        })
        .collect()
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// How the desk ran and what came in, for a failure's text: whether sound was missing before
/// the flow took it.
fn how_it_ran(c: &Console) -> String {
    let s = c.state();
    let of = |k: &str| format!("{k}: {}", s[k]);
    [
        "samples_run",
        "late_blocks",
        "slow_blocks",
        "behind",
        "clock_held",
        "lanes",
    ]
    .map(of)
    .join(", ")
}

/// The last `secs` of a channel's sound.
fn tail(x: &[f32], secs: f64) -> &[f32] {
    let n = (secs * 48_000.0) as usize;
    &x[x.len().saturating_sub(n)..]
}

/// Waits up to 5 s for `f`, failing the test naming `what`.
fn wait_for(what: &str, f: impl FnMut() -> bool) {
    idn_common::testing::wait_for(what, Duration::from_secs(5), f);
}

/// A marked channel goes out after its processing and before its fader and mute (its
/// fader off, it still sends; its trim changes it); an unmarked one doesn't; a linked
/// pair goes as its two sides; the flow's channel list has a new version each change.
#[test]
fn marked_channels_go_out_before_their_faders() {
    let c = console("IEM flow test", |_| {});
    let _f = feed(&c, 1, 2, 0.25);
    c.channel(
        1,
        &json!({"name": "Kick", "iem": true, "fader": -144.0, "mute": true}),
    )
    .unwrap();
    let d = c.iem_description();
    assert_eq!(
        d["channels"],
        json!([{"id": 1, "name": "Kick", "color": "", "pair": null, "side": null}])
    );
    assert_eq!(d["codec"]["frame_samples"], 240);
    assert!(
        d["multicast"]["group"]
            .as_str()
            .unwrap()
            .starts_with("239.255.")
    );
    assert!(d["latency"]["desk_ms"].as_f64().unwrap() < 15.0);
    let layout = d["layout"].as_u64().unwrap() as u16;
    wait_for("the IDN output", || {
        c.iem_description()["idn_source"].is_string()
    });
    let phone = Phone::new(&c, 11);
    assert_eq!(phone.subscribe(wire::WANT_UNICAST, "").status, Status::Ok);
    // Half a second of them. (On a machine busy with other tests the desk's clock itself
    // stands still for part of the time: they take as long as they take.)
    let sh = &c.shared;
    let ran = || {
        let dropped = sh.iem.dropped.load(Ordering::Relaxed) * sh.said.block() as u64;
        sh.behind.samples_run().saturating_sub(dropped)
    };
    let (before, mut got) = (ran(), Vec::new());
    let end = Instant::now() + Duration::from_secs(8);
    while got.len() <= 100 && Instant::now() < end {
        got.extend(phone.audio(Duration::from_millis(300)));
    }
    let ran = ran().saturating_sub(before);
    assert!(got.len() > 100, "{} packets, {ran} samples", got.len());
    // What the desk did run went out. (Each time it stood still may cost two frames.)
    assert!(
        got.len() as u64 * 240 > ran / 2,
        "{} packets of {ran} samples; left out {}, dropped {}",
        got.len(),
        sh.late.load(Ordering::Relaxed),
        sh.iem.dropped.load(Ordering::Relaxed)
    );
    for p in &got {
        assert_eq!(p.flow, c.iem_description()["flow"].as_u64().unwrap() as u32);
        assert_eq!(p.layout, layout);
        assert_eq!((p.part, p.parts, p.frame_samples), (0, 1, 240));
        assert!(
            p.entries.iter().all(|e| e.id == 1),
            "only the marked channel"
        );
    }
    let loud = rms(tail(&decode(&got)[&1], 0.5));
    assert!(
        loud > 0.08,
        "fader off and muted, the IEM flow still has it: {loud}; {}",
        how_it_ran(&c)
    );
    // Its processing: 12 dB less trim, a quarter of the level.
    c.channel(1, &json!({"trim": -12.0})).unwrap();
    phone.audio(Duration::from_millis(300));
    let quiet = rms(tail(
        &decode(&phone.audio(Duration::from_millis(800)))[&1],
        0.5,
    ));
    let ratio = quiet / loud;
    assert!((0.17..0.35).contains(&ratio), "trim −12 dB: {ratio}");
    // A linked pair, marked as one.
    c.channel(3, &json!({"link": true, "iem": true, "name": "Keys"}))
        .unwrap();
    let d = c.iem_description();
    let ids: Vec<u64> = d["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, [1, 3, 4]);
    assert_eq!(
        (
            d["channels"][1]["pair"].as_u64(),
            d["channels"][1]["side"].as_str()
        ),
        (Some(4), Some("L"))
    );
    assert_eq!(d["channels"][2]["side"], "R");
    let layout2 = d["layout"].as_u64().unwrap() as u16;
    assert_ne!(layout2, layout);
    phone.audio(Duration::from_millis(300));
    let got = phone.audio(Duration::from_millis(300));
    let last = got.last().unwrap();
    assert_eq!(last.layout, layout2);
    assert_eq!(
        last.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
        [1, 3, 4]
    );
    // The state lists them too.
    assert_eq!(c.state()["iem"]["channels"].as_array().unwrap().len(), 3);
    // None marked: the IDN output goes.
    c.channels(&[1, 3], &json!({"iem": false})).unwrap();
    assert_eq!(c.iem_description()["channels"], json!([]));
    wait_for("the IDN output gone", || {
        c.iem_description()["idn_source"].is_null()
    });
}

/// The desk's part of the latency counts its channels' noise suppression (20 ms, once),
/// whichever channel has it, and a change of it is a new layout: the flow's packets carry
/// that, so a phone asks for the description again.
#[test]
fn the_desks_latency_counts_noise_suppression() {
    let c = console("IEM latency test", |_| {});
    let _f = feed(&c, 1, 2, 0.25);
    c.channel(1, &json!({"iem": true})).unwrap();
    let before = c.iem_description();
    // A block of 128, a frame, the coder's look-ahead.
    assert_eq!(before["latency"]["desk_ms"], 10.2);
    assert_eq!(before["latency"]["processing_ms"], 0.0);
    let phone = Phone::new(&c, 13);
    assert_eq!(phone.subscribe(wire::WANT_UNICAST, "").status, Status::Ok);
    let carried = |layout: &Value| {
        wait_for("the layout in the flow's packets", || {
            let got = phone.audio(Duration::from_millis(100));
            got.last().map(|p| json!(p.layout)).as_ref() == Some(layout)
        });
    };
    carried(&before["layout"]);
    // On a channel that isn't in the flow: the others wait for it all the same.
    c.channel(2, &json!({"denoise": true})).unwrap();
    wait_for("the suppression counted", || {
        c.iem_description()["latency"]["processing_ms"] == 20.0
    });
    let on = c.iem_description();
    assert_eq!(on["latency"]["desk_ms"], 30.2);
    assert_eq!(on["channels"], before["channels"]);
    assert_ne!(on["layout"], before["layout"]);
    carried(&on["layout"]);
    // Off again (it fades out first): as before.
    c.channel(2, &json!({"denoise": false})).unwrap();
    wait_for("the suppression gone", || {
        c.iem_description()["latency"]["desk_ms"] == 10.2
    });
}

/// A site's token check for a desk on machine `m1`, and a maker of its tokens
/// (`tok(user, engine, scope)`).
fn site_tokens() -> (
    Arc<idn_web::TokenCheck>,
    impl Fn(&str, &str, &str) -> String,
) {
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};
    use idn_web::{SiteKeys, TokenCheck};
    let key = KeyFile::generate().unwrap();
    let site = key.fingerprint()[..16].to_owned();
    let (public, s2) = (key.public, site.clone());
    let check = TokenCheck::builder("desk")
        .keys(move || {
            Some(SiteKeys {
                ca_public: public,
                site: s2.clone(),
                machine: "m1".into(),
                options: Default::default(),
            })
        })
        .build();
    let tok = move |sub: &str, engine: &str, scope: &str| {
        let c = Claims::new(
            &site,
            sub,
            sub,
            engine,
            "m1",
            Scope::parse(scope).unwrap(),
            idn_common::epoch::secs(),
            600,
        )
        .unwrap();
        token::sign(&c, &key).unwrap()
    };
    (check, tok)
}

/// From the network a phone needs a token (an IEM mix's, read or control; a bus token
/// and another engine's are refused); the unicast copy goes to at most `max_phones`;
/// multicast listeners don't count; a session not renewed ends; requests are bounded;
/// the audit has them.
#[test]
fn phones_need_a_token_and_a_place() {
    let (check, tok) = site_tokens();
    let c = console("IEM phones test", |cfg| {
        cfg.token_check = Some(check);
        cfg.iem.trust_loopback = false;
        cfg.iem.max_phones = 2;
        cfg.iem.timeout = Duration::from_millis(3000);
    });
    let (a, b, x) = (Phone::new(&c, 1), Phone::new(&c, 2), Phone::new(&c, 3));
    let uni = wire::WANT_UNICAST;
    assert_eq!(
        Phone::new(&c, 9).subscribe(uni, "").status,
        Status::TokenNeeded
    );
    assert!(a.join("idn1.no.good").is_err());
    let other_engine = tok("alice", "switcher", "iem:drums");
    assert!(a.join(&other_engine).is_err());
    let bus = tok("streamer", "desk", "bus:aux:1");
    assert!(a.join(&bus).is_err());
    let alice = tok("alice", "desk", "iem:drums");
    assert_eq!(a.subscribe(uni, &alice).status, Status::Ok);
    assert_eq!(
        b.subscribe(uni, &tok("bob", "desk", "read")).status,
        Status::Ok
    );
    let control = tok("carol", "desk", "control");
    // A control token: refused on the flow until the desk allows it (an
    // option, off by default), then taken.
    assert_eq!(x.subscribe(uni, &control).status, Status::NotAllowed);
    c.desk(&serde_json::json!({"iem_control": true})).unwrap();
    let full = x.subscribe(uni, &control);
    assert_eq!(full.status, Status::Full, "{}", full.message);
    // Multicast listeners aren't capped by the unicast's limit.
    assert_eq!(
        x.subscribe(wire::WANT_MULTICAST, &control).status,
        Status::Ok
    );
    let st = c.state();
    assert_eq!(st["iem"]["phones"].as_array().unwrap().len(), 3);
    assert_eq!(st["iem"]["unicast"], 2);
    // The desk no longer allowing control tokens: the control session ends,
    // the others go on.
    c.desk(&serde_json::json!({"iem_control": false})).unwrap();
    wait_for("the control session's end", || {
        c.state()["iem"]["phones"].as_array().unwrap().len() == 2
    });
    // Its phone is told why at once.
    assert_eq!(x.reply().status, Status::NotAllowed);
    c.desk(&serde_json::json!({"iem_control": true})).unwrap();
    // Kept alive, a session stays; not, it ends.
    let end = Instant::now() + Duration::from_millis(3500);
    while Instant::now() < end {
        assert_eq!(a.keepalive().status, Status::Ok);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(b.keepalive().status, Status::Unknown);
    assert_eq!(a.keepalive().status, Status::Ok);
    assert_eq!(c.state()["iem"]["phones"].as_array().unwrap().len(), 1);
    // Bounded: a sixth request within a second from one phone waits.
    std::thread::sleep(Duration::from_millis(1100));
    let mut last = Status::Ok;
    for _ in 0..6 {
        x.ask(wire::WANT_MULTICAST);
        last = x.reply().status;
    }
    assert_eq!(last, Status::Busy);
    // The audit: alice's session, and the refusals.
    let log = c.audit().newest(100);
    assert!(
        log.iter()
            .any(|l| l["user"] == "alice" && l["action"] == "iem_subscribe" && l["ok"] == true),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|l| l["action"] == "iem_subscribe" && l["ok"] == false)
    );
    assert!(
        log.iter()
            .any(|l| l["user"] == "bob" && l["action"] == "iem_session_end")
    );
    // A session moves to another address only with its key: another user knowing the
    // client id is given none, and the same phone (it roamed) moves it.
    assert_eq!(a.keepalive().status, Status::Ok);
    let thief = Phone::new(&c, 1);
    assert!(thief.join(&tok("bob", "desk", "read")).is_err());
    assert_eq!(a.keepalive().status, Status::Ok, "still alice's");
    let roamed = a.moved();
    assert_eq!(roamed.subscribe(uni, &alice).status, Status::Ok);
    assert_eq!(a.keepalive().status, Status::Unknown, "moved");
    assert_eq!(roamed.keepalive().status, Status::Ok);
    let log = c.audit().newest(100);
    assert!(
        log.iter()
            .any(|l| l["user"] == "alice" && l["action"] == "iem_session_moved"),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|l| l["user"] == "bob" && l["action"] == "iem_subscribe" && l["ok"] == false)
    );
}

/// Every refusal of a subscribe is in the audit (idn-iem.md §I.5), those before the caller
/// is known too: a bad request, no token, no key (none of these was).
#[test]
fn refusals_before_the_caller_is_known_are_audited() {
    let c = console("IEM refusals test", |cfg| {
        cfg.token_check = None;
        cfg.iem.trust_loopback = false;
    });
    let a = Phone::new(&c, 1);
    assert_eq!(a.subscribe(0, "").status, Status::Bad);
    assert_eq!(
        a.subscribe(wire::WANT_UNICAST, "").status,
        Status::TokenNeeded
    );
    let b = Phone::new(&c, 2);
    *b.key.borrow_mut() = Some(wire::Key::new([1; 32]));
    b.ask(wire::WANT_UNICAST);
    wait_for("the refusals in the audit", || {
        c.audit()
            .newest(100)
            .iter()
            .any(|l| l["error"].as_str().is_some_and(|e| e.contains("no key")))
    });
    let log = c.audit().newest(100);
    for why in ["what it wants", "a site token", "no key"] {
        assert!(
            log.iter().any(|l| l["action"] == "iem_subscribe"
                && l["ok"] == false
                && l["error"].as_str().is_some_and(|e| e.contains(why))),
            "{why}: {log:?}"
        );
    }
}

/// What others on the network can send does nothing to a phone's session: a packet without
/// its key (no tag, another phone's key) and one of its own sent again, from its address or
/// another. (A SUBSCRIBE caught on the way moved the session to who sent it again, and any
/// BYE from its address ended it.)
#[test]
fn others_packets_do_nothing_to_a_session() {
    let c = console("IEM forged packets test", |_| {});
    let (a, b) = (Phone::new(&c, 21), Phone::new(&c, 22));
    let uni = wire::WANT_UNICAST;
    a.join("").unwrap();
    let caught = a.ask(uni);
    assert_eq!(a.reply().status, Status::Ok);
    assert_eq!(b.subscribe(uni, "").status, Status::Ok);
    let phones = || c.state()["iem"]["phones"].clone();
    let before = phones();
    assert_eq!(before.as_array().unwrap().len(), 2);
    let bye = Packet::Bye {
        flow: 0,
        client: 21,
        count: 1000,
    };
    a.sock.send_to(&bye.to_bytes(), a.desk).unwrap();
    a.sock.send_to(&bye.sealed(&b.key()), a.desk).unwrap();
    let elsewhere = UdpSocket::bind("127.0.0.1:0").unwrap();
    elsewhere.send_to(&caught, a.desk).unwrap();
    // (Its own keepalive after them: the desk has read them all.)
    let end = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 2048];
    a.send(&Packet::Keepalive {
        flow: 0,
        client: 21,
        count: a.next_count(),
    });
    let ok = loop {
        assert!(Instant::now() < end, "no answer to its own");
        if let Ok((n, _)) = a.sock.recv_from(&mut buf)
            && a.key().holds(&buf[..n])
            && let Some(Packet::Reply(r)) = wire::parse(&buf[..n])
        {
            break r;
        }
        // (The forged ones are answered without a tag, the flow's number not said.)
    };
    assert_eq!(ok.status, Status::Ok);
    let mut now = phones();
    for list in [&before, &now] {
        assert!(
            list.as_array()
                .unwrap()
                .iter()
                .any(|p| p["address"] == a.sock.local_addr().unwrap().to_string()),
            "{list}"
        );
    }
    assert_eq!(now.as_array().unwrap().len(), 2);
    // Its own BYE ends it.
    a.send(&Packet::Bye {
        flow: 0,
        client: 21,
        count: a.next_count(),
    });
    wait_for("the session's end", || {
        now = phones();
        now.as_array().unwrap().len() == 1
    });
}

/// The session's keys are in the answer to the phone that asks for them alone: not in the
/// flow's description as anyone may read it, nor in the state.
#[test]
fn the_keys_are_told_to_their_phone_alone() {
    let c = console("IEM keys test", |_| {});
    let who = idn_web::Who::host("local");
    let d = c.iem_join(&who, "2a").unwrap();
    let key = d["session"]["key"].as_str().unwrap().to_owned();
    let flow_key = d["session"]["flow_key"].as_str().unwrap().to_owned();
    assert_eq!((key.len(), flow_key.len()), (64, 64));
    assert_ne!(key, flow_key);
    assert_eq!(d["session"]["client"], format!("{:016x}", 42));
    assert_eq!(d["wire_version"], 3);
    for text in [c.iem_description().to_string(), c.state().to_string()] {
        assert!(!text.contains(&key) && !text.contains(&flow_key));
    }
    assert!(c.iem_join(&who, "0").is_err());
    assert!(c.iem_join(&who, "phone").is_err());
}

/// A snapshot holds the IEM mixes and marks only when saved with `include_iem`; its
/// recall then puts them back, else the desk's stay.
#[test]
fn snapshots_hold_iem_mixes_only_when_asked() {
    let c = console("IEM snapshot test", |cfg| cfg.iem.port = None);
    c.channel(1, &json!({"iem": true})).unwrap();
    let a = c.iem_mix_add("Alto", None).unwrap();
    c.iem_mix(&json!({"id": a, "master_db": -4.0, "channels": {"1": {"level_db": -8.0}}}))
        .unwrap();
    c.run(crate::Command::SnapshotSave {
        name: "with".into(),
        include_iem: Some(true),
    })
    .unwrap();
    c.snapshot_save("without").unwrap();
    // The IEM setup changes.
    c.channel(1, &json!({"iem": false})).unwrap();
    c.channel(2, &json!({"iem": true})).unwrap();
    c.iem_mix_delete(&a).unwrap();
    let b = c.iem_mix_add("Bass", None).unwrap();
    let marks = |c: &Console| {
        c.settings()
            .channels
            .iter()
            .map(|x| x.iem)
            .collect::<Vec<_>>()
    };
    let mixes = |c: &Console| {
        c.settings()
            .iem_mixes
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>()
    };
    c.snapshot_recall("without").unwrap();
    assert_eq!(marks(&c), [false, true, false, false]);
    assert_eq!(mixes(&c), std::slice::from_ref(&b));
    assert_eq!(c.state()["snapshot"]["changed"], false);
    c.snapshot_recall("with").unwrap();
    assert_eq!(marks(&c), [true, false, false, false]);
    assert_eq!(mixes(&c), std::slice::from_ref(&a));
    let m = &c.settings().iem_mixes[0];
    assert_eq!((m.master_db, m.channels["1"].level_db), (-4.0, -8.0));
    assert!(!c.settings().includes_iem);
    let st = c.state();
    assert_eq!(st["snapshot"]["changed"], false);
    assert_eq!(st["snapshots_iem"], json!(["with"]));
    // A mix's change shows the snapshot holding mixes as changed.
    c.iem_mix(&json!({"id": a, "master_db": 0.0})).unwrap();
    assert_eq!(c.state()["snapshot"]["changed"], true);
    assert!(
        c.command("snapshot_save", &json!({"name": "x", "include_iem": 1}))
            .is_err()
    );
}

/// The mixes' commands: add (an id from the name, or given), partial updates, delete;
/// at most [`crate::iem::MAX_MIXES`]; every change a new state version.
#[test]
fn iem_mixes_are_kept_on_the_desk() {
    let c = console("IEM mixes test", |cfg| cfg.iem.port = None);
    let v0 = c.version();
    assert_eq!(c.iem_mix_add("Lead Vocal", None).unwrap(), "lead-vocal");
    assert!(c.version() > v0);
    assert_eq!(c.iem_mix_add("Lead Vocal", None).unwrap(), "lead-vocal-2");
    assert_eq!(c.iem_mix_add("Keys", Some("k1")).unwrap(), "k1");
    assert!(c.iem_mix_add("Keys", Some("k1")).is_err());
    assert!(c.iem_mix_add("Keys", Some("bad id")).is_err());
    assert!(c.iem_mix_add("  ", None).is_err());
    c.run(crate::Command::IemMix {
        id: "k1".into(),
        name: Some("Keys 1".into()),
        master_db: None,
        channels: Some(
            [(
                "2".to_owned(),
                Some(crate::engine::typed::IemSendPatch {
                    pan: Some(-0.5),
                    ..Default::default()
                }),
            )]
            .into(),
        ),
    })
    .unwrap();
    c.iem_mix(&json!({"id": "k1", "channels": {"2": {"level_db": -3.0}}}))
        .unwrap();
    let k = c.settings().iem_mixes[2].clone();
    assert_eq!(k.name, "Keys 1");
    assert_eq!(
        (k.channels["2"].pan, k.channels["2"].level_db),
        (-0.5, -3.0)
    );
    assert!(c.iem_mix(&json!({"id": "nope", "master_db": 0.0})).is_err());
    assert!(
        c.iem_mix(&json!({"id": "k1", "channels": {"9": {}}}))
            .is_err()
    );
    c.iem_mix_delete("lead-vocal").unwrap();
    assert!(c.iem_mix_delete("lead-vocal").is_err());
    c.iem_mix_add("Drums", None).unwrap();
    // (Three on the desk now: up to the most.)
    for k in 0..crate::iem::MAX_MIXES - 3 {
        c.iem_mix_add(&format!("M{k}"), None).unwrap();
    }
    assert!(c.iem_mix_add("One too many", None).is_err());
    // Kept with the desk: in the state.
    let st = c.state();
    assert_eq!(
        st["settings"]["iem_mixes"].as_array().unwrap().len(),
        crate::iem::MAX_MIXES
    );
    assert_eq!(st["iem"]["mixes"][0]["id"], "lead-vocal-2");
}

/// A phone that stops renewing its session is dropped at the timeout: an
/// `iem_phone_dropped` event with its mix and address (§M.27).
#[test]
fn a_phone_going_quiet_is_an_event() {
    let (check, tok) = site_tokens();
    let c = console("IEM drop test", |cfg| {
        cfg.token_check = Some(check);
        cfg.iem.timeout = Duration::from_millis(600);
    });
    assert_eq!(c.iem_mix_add("Drums", None).unwrap(), "drums");
    let phone = Phone::new(&c, 31);
    // The session's mix is its token's (`iem:drums`).
    assert_eq!(
        phone
            .subscribe(wire::WANT_UNICAST, &tok("dee", "desk", "iem:drums"))
            .status,
        Status::Ok
    );
    let peer = phone.sock.local_addr().unwrap().to_string();
    // No keepalive: gone after 600 ms.
    let mut found = None;
    wait_for("the iem_phone_dropped event", || {
        found = c
            .failure_events()
            .since(0)
            .0
            .into_iter()
            .find(|e| e["event"] == "iem_phone_dropped");
        found.is_some()
    });
    let e = found.unwrap();
    assert_eq!(
        (e["mix"].as_str(), e["peer"].as_str(), e["reason"].as_str()),
        (Some("drums"), Some(peer.as_str()), Some("timeout")),
        "{e}"
    );
    assert_eq!(e["client"], format!("{:016x}", 31));
    assert_eq!(c.state()["iem"]["phones"].as_array().map(Vec::len), Some(0));
}

/// A site whose options change while the desk runs (a user's tokens withdrawn): a token
/// check for a desk on machine `m1` reading them at each check, the options, and a maker
/// of the desk's tokens (`tok(user, scope, issued, life)`, Unix seconds and seconds).
#[allow(clippy::type_complexity)]
fn changing_site_tokens() -> (
    Arc<idn_web::TokenCheck>,
    Arc<std::sync::Mutex<idn_open_protocol::trust::SiteOptions>>,
    impl Fn(&str, &str, u64, u64) -> String,
) {
    use idn_open_protocol::trust::SiteOptions;
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};
    use idn_web::{SiteKeys, TokenCheck};
    let key = KeyFile::generate().unwrap();
    let site = key.fingerprint()[..16].to_owned();
    let opts: Arc<std::sync::Mutex<SiteOptions>> = Arc::default();
    let (public, s2, o2) = (key.public, site.clone(), opts.clone());
    let check = TokenCheck::builder("desk")
        .keys(move || {
            Some(SiteKeys {
                ca_public: public,
                site: s2.clone(),
                machine: "m1".into(),
                options: Arc::new(o2.lock().unwrap().clone()),
            })
        })
        .build();
    let tok = move |sub: &str, scope: &str, iat: u64, life: u64| {
        let c = Claims::new(
            &site,
            sub,
            sub,
            "desk",
            "m1",
            Scope::parse(scope).unwrap(),
            iat,
            life,
        )
        .unwrap();
        token::sign(&c, &key).unwrap()
    };
    (check, opts, tok)
}

/// A desk taking only site tokens (`check`) with a tone on channel 1, marked for the IEM
/// flow, and a mix "drums" of it; its session timeout far longer than the tests' waits
/// (a phone dropped is its token's doing, not the timeout's).
fn withdrawal_desk(name: &str, check: Arc<idn_web::TokenCheck>) -> (Arc<Console>, Feeder) {
    let c = console(name, |cfg| {
        cfg.token_check = Some(check);
        cfg.iem.trust_loopback = false;
        cfg.iem.timeout = Duration::from_secs(60);
    });
    let f = feed(&c, 1, 1, 0.25);
    c.channel(1, &json!({"name": "Kick", "iem": true})).unwrap();
    assert_eq!(c.iem_mix_add("Drums", None).unwrap(), "drums");
    c.iem_mix(&json!({"id": "drums", "channels": {"1": {"level_db": 0.0}}}))
        .unwrap();
    (c, f)
}

/// Whether the desk's state lists a phone of `user`.
fn phone_listed(c: &Console, user: &str) -> bool {
    c.state()["iem"]["phones"]
        .as_array()
        .is_some_and(|l| l.iter().any(|p| p["user"] == user))
}

/// The desk's `iem_phone_dropped` event for session `client` (waited for).
fn dropped_event(c: &Console, client: u64) -> Value {
    let mut found = None;
    wait_for("the iem_phone_dropped event", || {
        found =
            c.failure_events().since(0).0.into_iter().find(|e| {
                e["event"] == "iem_phone_dropped" && e["client"] == format!("{client:016x}")
            });
        found.is_some()
    });
    found.unwrap()
}

/// A phone listening while the site withdraws its user's tokens (the user's "not before"
/// moved, as the site does at a withdrawal), sending no keepalive meanwhile: within a few
/// seconds the desk stops sending it the flow, drops it from `iem.phones`, raises
/// `iem_phone_dropped` with the reason, and tells the phone, at once and at its next
/// keepalive; a subscribe with the same token is refused. A fresh token joins again.
#[test]
fn a_phone_whose_token_is_withdrawn_is_dropped() {
    use idn_open_protocol::trust::OptionScope;
    use idn_open_protocol::trust::token::not_before_key;
    let (check, opts, tok) = changing_site_tokens();
    let (c, _f) = withdrawal_desk("IEM withdrawn test", check);
    let user = "phone:abc";
    let now = idn_common::epoch::secs();
    let old = tok(user, "iem:drums", now - 10, 600);
    let phone = Phone::new(&c, 41);
    let r = phone.subscribe(wire::WANT_UNICAST, &old);
    assert_eq!(r.status, Status::Ok, "{}", r.message);
    assert!(phone_listed(&c, user));
    wait_for("the flow at the phone", || {
        !phone.audio(Duration::from_millis(300)).is_empty()
    });
    // The site withdraws the user's tokens: those issued before now.
    opts.lock()
        .unwrap()
        .set(
            &OptionScope::Site,
            &not_before_key(user),
            &now.to_string(),
            "",
        )
        .unwrap();
    let withdrawn = Instant::now();
    // The phone told at once (the flow's packets until then skipped).
    let mut told = None;
    idn_common::testing::wait_for("the refusal at the phone", Duration::from_secs(10), || {
        told = phone.reply_within(Duration::from_millis(200));
        told.is_some()
    });
    let told = told.unwrap();
    assert_eq!(told.status, Status::TokenRefused, "{}", told.message);
    assert!(told.message.contains("withdrawn"), "{}", told.message);
    // (Within the recheck's period and the sweep's, with room for a busy machine.)
    assert!(
        withdrawn.elapsed() < Duration::from_secs(6),
        "{:?}",
        withdrawn.elapsed()
    );
    assert!(!phone_listed(&c, user));
    let e = dropped_event(&c, 41);
    assert_eq!(
        (e["reason"].as_str(), e["user"].as_str(), e["mix"].as_str()),
        (Some("token"), Some(user), Some("drums")),
        "{e}"
    );
    assert!(
        e["error"].as_str().is_some_and(|m| m.contains("withdrawn")),
        "{e}"
    );
    // The flow no longer reaches it (what was on its way aside).
    phone.audio(Duration::from_millis(200));
    assert!(phone.audio(Duration::from_millis(800)).is_empty());
    // Its next keepalive is refused the same way (not "subscribe again"), and a subscribe
    // with the key it has too; the API takes its old token no more.
    assert_eq!(phone.keepalive().status, Status::TokenRefused);
    phone.ask(wire::WANT_UNICAST);
    assert_eq!(phone.reply().status, Status::TokenRefused);
    assert!(phone.join(&old).is_err());
    assert!(!phone_listed(&c, user));
    // A fresh token, issued since: the phone listens again.
    let fresh = tok(user, "iem:drums", now, 600);
    let r = phone.subscribe(wire::WANT_UNICAST, &fresh);
    assert_eq!(r.status, Status::Ok, "{}", r.message);
    assert!(phone_listed(&c, user));
    wait_for("the flow at the phone again", || {
        !phone.audio(Duration::from_millis(300)).is_empty()
    });
    assert_eq!(phone.keepalive().status, Status::Ok);
}

/// A token whose life ends while its phone listens and keeps its session alive: at a
/// keepalive soon after (each checks the token again) the session ends, the keepalive is
/// refused with why, the flow stops, and the event says so.
#[test]
fn a_phone_whose_token_expires_is_dropped() {
    let (check, _opts, tok) = changing_site_tokens();
    let (c, _f) = withdrawal_desk("IEM expiry test", check);
    let user = "phone:def";
    // Taken until a few seconds from now (its expiry, and the clocks' allowed difference).
    let now = idn_common::epoch::secs();
    let life = 100 - idn_open_protocol::trust::token::SKEW + 4;
    let short = tok(user, "iem:drums", now - 100, life);
    let phone = Phone::new(&c, 42);
    let r = phone.subscribe(wire::WANT_UNICAST, &short);
    assert_eq!(r.status, Status::Ok, "{}", r.message);
    assert!(phone_listed(&c, user));
    // Kept alive until the desk refuses it.
    let end = Instant::now() + Duration::from_secs(15);
    let refused = loop {
        assert!(Instant::now() < end, "the expired token still listens");
        let r = phone.keepalive();
        if r.status != Status::Ok {
            break r;
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(refused.status, Status::TokenRefused, "{}", refused.message);
    assert!(refused.message.contains("expired"), "{}", refused.message);
    assert!(!phone_listed(&c, user));
    let e = dropped_event(&c, 42);
    assert_eq!(e["reason"], "token", "{e}");
    assert!(
        e["error"].as_str().is_some_and(|m| m.contains("expired")),
        "{e}"
    );
    phone.audio(Duration::from_millis(200));
    assert!(phone.audio(Duration::from_millis(800)).is_empty());
}

/// The multicast copy leaves by the interface asked for (IP_MULTICAST_IF, idn-iem.md
/// §I.5), and the state says which.
#[test]
fn the_multicast_copy_leaves_by_the_interface_asked_for() {
    let lo = std::net::Ipv4Addr::LOCALHOST;
    let c = console("IEM interface test", |cfg| cfg.iem.interface = Some(lo));
    let sock = c.shared.iem.socket.clone().unwrap();
    assert_eq!(
        socket2::SockRef::from(&*sock).multicast_if_v4().unwrap(),
        lo
    );
    assert_eq!(
        c.state()["iem"]["multicast"]["interface"].as_str(),
        Some("127.0.0.1")
    );
    // Not asked: the default route's (or none on a machine without one), never 0.0.0.0.
    let c = console("IEM interface test 2", |_| {});
    let st = c.state();
    let i = &st["iem"]["multicast"]["interface"];
    assert!(i.is_null() || i.as_str() != Some("0.0.0.0"), "{i}");
}

/// The phones' meters (idn-iem.md §I.7.1): a push channel that subscribes to
/// `iem_meters` gets the flow's channels' levels (before their faders) at the desk's
/// `iem_meter_hz`; one that didn't gets none; 0 sends none, nor does unsubscribing.
#[test]
fn phones_that_ask_get_meters() {
    use idn_web::{Handler, Request, Response};
    type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;
    let c = console("IEM meters test", |_| {});
    let _f = feed(&c, 1, 1, 0.25);
    c.channel(1, &json!({"name": "Kick", "iem": true, "fader": -144.0}))
        .unwrap();
    assert_eq!(c.settings().iem_meter_hz, crate::iem::METER_HZ);
    // Only the rates a whole number of the push channel's 50 ms ticks apart.
    for hz in [3, 15, 21, 99] {
        assert_eq!(
            c.desk(&json!({"iem_meter_hz": hz})).unwrap_err(),
            "iem_meter_hz: 0, 1, 2, 4, 5, 10 or 20",
            "{hz}"
        );
    }
    assert!(c.desk(&json!({"iem_meter_hz": -1})).is_err());
    for hz in crate::iem::METER_HZ_ALLOWED {
        c.desk(&json!({"iem_meter_hz": hz})).unwrap();
        assert_eq!(c.settings().iem_meter_hz, hz);
    }
    c.desk(&json!({"iem_meter_hz": crate::iem::METER_HZ}))
        .unwrap();
    // A saved odd rate (a file edited by hand) is the nearest allowed below it.
    for (saved, kept) in [
        (0, 0),
        (3, 2),
        (9, 5),
        (15, 10),
        (19, 10),
        (21, 20),
        (99, 20),
    ] {
        assert_eq!(crate::iem::meter_hz_allowed(saved), kept, "{saved}");
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let handler: Handler = {
        let c = c.clone();
        Arc::new(move |r: Request| {
            let c = c.clone();
            Response::websocket(&r, move |ws| c.events(ws))
        })
    };
    idn_web::serve(listener, None, handler, stop.clone()).unwrap();
    let open = || -> Ws {
        let (ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}/api/v1/events")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
        }
        ws
    };
    // The `iem_meters` messages within `d`.
    let within = |ws: &mut Ws, d: Duration| -> Vec<Value> {
        let end = Instant::now() + d;
        let mut out = Vec::new();
        while Instant::now() < end {
            match ws.read() {
                Ok(tungstenite::Message::Text(t)) => {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    if v["type"] == "iem_meters" {
                        out.push(v);
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("{e}"),
            }
        }
        out
    };
    let send = |ws: &mut Ws, v: Value| ws.send(tungstenite::Message::text(v.to_string())).unwrap();
    let (mut asked, mut idle) = (open(), open());
    send(&mut asked, json!({"subscribe": ["iem_meters"]}));
    let got = within(&mut asked, Duration::from_millis(1500));
    // 10 a second (on the channel's 50 ms tick).
    assert!((8..=20).contains(&got.len()), "{} messages", got.len());
    let last = got.last().unwrap();
    let seqs: Vec<u64> = got.iter().map(|m| m["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] <= w[1]) && seqs[0] < seqs[seqs.len() - 1]);
    assert_eq!(last["ch"].as_object().unwrap().len(), 1, "{last}");
    // A 0.25 sine, its fader off: about −12 dB peak, −15 dB RMS.
    let (peak, rms) = (
        last["ch"]["1"][0].as_f64().unwrap(),
        last["ch"]["1"][1].as_f64().unwrap(),
    );
    assert!((-16.0..=-8.0).contains(&peak), "{last}");
    assert!((-19.0..=-11.0).contains(&rms) && rms < peak, "{last}");
    assert!(within(&mut idle, Duration::from_millis(800)).is_empty());
    // Off for all; then on, and this channel unsubscribed.
    c.desk(&json!({"iem_meter_hz": 0})).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let _ = within(&mut asked, Duration::from_millis(100));
    assert!(within(&mut asked, Duration::from_millis(1200)).is_empty());
    c.desk(&json!({"iem_meter_hz": 20})).unwrap();
    assert!(within(&mut asked, Duration::from_millis(1000)).len() >= 12);
    send(&mut asked, json!({"unsubscribe": ["iem_meters"]}));
    let _ = within(&mut asked, Duration::from_millis(200));
    assert!(within(&mut asked, Duration::from_millis(800)).is_empty());
    stop.store(true, Ordering::Relaxed);
}

/// Edits racing (the desk's `iem_meter_hz` from several threads, other edits between):
/// the rate the push channels follow is the settings' after them, never an older edit's.
#[test]
fn meter_rate_follows_racing_edits() {
    let c = console("IEM meter rate race test", |_| {});
    let threads: Vec<_> = (0..4)
        .map(|k| {
            let c = c.clone();
            std::thread::spawn(move || {
                let allowed = crate::iem::METER_HZ_ALLOWED;
                for i in 0..100 {
                    let hz = allowed[(i * 3 + k) % allowed.len()];
                    c.desk(&json!({"iem_meter_hz": hz})).unwrap();
                    // (An edit of another kind between: its own mirror, the same turn.)
                    let _ = c.iem_mix_add(&format!("Race {k}"), Some(&format!("race-{k}")));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(
        c.shared.iem_meter_hz.load(Ordering::Relaxed),
        c.settings().iem_meter_hz
    );
}

/// The push channel serving `c` on this machine (as `who_of` makes the caller): its port.
pub(super) fn events_server(
    c: &Arc<Console>,
    who_of: impl Fn(&idn_web::Request) -> idn_web::Who + Send + Sync + 'static,
) -> (u16, Arc<AtomicBool>) {
    use idn_web::{Handler, Request, Response};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let handler: Handler = {
        let c = c.clone();
        Arc::new(move |r: Request| {
            let (c, who) = (c.clone(), who_of(&r));
            Response::websocket(&r, move |ws| c.events_as(ws, who))
        })
    };
    idn_web::serve(listener, None, handler, stop.clone()).unwrap();
    (port, stop)
}

pub(super) type TestWs =
    tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

/// A push channel to `port`, its reads waiting `wait` at most.
pub(super) fn events_client(port: u16, wait: Duration) -> TestWs {
    let (ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}/api/v1/events")).unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(wait)).unwrap();
    }
    ws
}

/// The next message of type `kind` within 3 s.
pub(super) fn next_of_type(ws: &mut TestWs, kind: &str) -> Value {
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["type"] == kind {
                    return v;
                }
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => panic!("{e}"),
        }
    }
    panic!("no {kind} message");
}

/// Every client that sees the whole desk is given the same state, made once while nothing
/// changes, with the clock of now in it; after a change it is made again, with the change.
#[test]
fn clients_share_one_made_state() {
    use idn_web::Who;
    use idn_web::engine::Engine as _;
    let c = console("Shared state test", |_| {});
    let made = || c.shared.state_text.lock_ok().as_ref().map(|(_, at, _)| *at);
    // (Tried again where this machine took longer than a tick between two looks.)
    let shared = (0..50).any(|_| {
        c.state_text(&Who::host("a"));
        let first = made();
        c.state_text(&Who::host("b"));
        made() == first
    });
    assert!(shared, "made for each client");
    let seen = || format!("{:?}", c.state_text(&Who::host("a"))).contains("Renamed");
    assert!(!seen());
    c.channel(1, &json!({"name": "Renamed"})).unwrap();
    assert!(seen(), "the change at once");
}

/// A client that asks for `state_patch` gets the whole state once, then what changed: a
/// fader's move, and the figures that run on while nothing else changes. Asking again gives
/// the whole again; a client that doesn't ask gets it whole each time.
#[test]
fn a_client_may_have_only_what_changes_of_the_state() {
    let c = console("State patch test", |_| {});
    let (port, stop) = events_server(&c, |_| idn_web::Who::host(""));
    let send =
        |ws: &mut TestWs, v: Value| ws.send(tungstenite::Message::text(v.to_string())).unwrap();
    let mut whole = events_client(port, Duration::from_millis(20));
    let mut ws = events_client(port, Duration::from_millis(20));
    let _ = next_of_type(&mut whole, "state");
    let _ = next_of_type(&mut ws, "state");
    let ask = json!({"subscribe": ["state_patch"]});
    send(&mut ws, ask.clone());
    assert_eq!(next_of_type(&mut ws, "subscribe")["ok"], true);
    let first = next_of_type(&mut ws, "state");
    let mut has = first["version"].clone();
    c.channel(1, &json!({"fader": -7.0})).unwrap();
    let (mut moved, mut ran) = (false, false);
    let end = Instant::now() + Duration::from_secs(10);
    while !(moved && ran) && Instant::now() < end {
        let m = next_of_type(&mut ws, "state_patch");
        assert_eq!(m["from"], has, "each from the one before");
        has = m["version"].clone();
        for op in m["patch"].as_array().unwrap() {
            moved |= op["path"] == "/settings/channels/0/fader" && op["value"] == -7.0;
            ran |= op["path"] == "/samples_run";
        }
        assert!(m.to_string().len() < first.to_string().len() / 2);
    }
    assert!(moved && ran, "fader {moved}, clock {ran}");
    send(&mut ws, ask);
    let again = next_of_type(&mut ws, "state");
    assert_eq!(again["state"]["settings"]["channels"][0]["fader"], -7.0);
    // The other client: whole states only.
    let end = Instant::now() + Duration::from_secs(5);
    while next_of_type(&mut whole, "state")["state"]["settings"]["channels"][0]["fader"] != -7.0 {
        assert!(Instant::now() < end);
    }
    stop.store(true, Ordering::Relaxed);
}

/// The length of the phones' frames: the link's own until the desk says one
/// (`iem_frame_ms`), which the phones' description then gives; a length there isn't is
/// refused.
#[test]
fn the_phones_frame_length_is_a_desk_setting() {
    let c = console("IEM frame test", |_| {});
    assert_eq!(c.settings().iem_frame_ms, None);
    assert_eq!(c.shared.iem.frame_samples(), 240);
    for ms in [0.0, 3.0, 40.0] {
        assert_eq!(
            c.desk(&json!({"iem_frame_ms": ms})).unwrap_err(),
            "iem_frame_ms: 2.5, 5, 10 or 20",
            "{ms}"
        );
    }
    assert!(c.desk(&json!({"iem_frame_ms": "5"})).is_err());
    c.desk(&json!({"iem_frame_ms": 5})).unwrap();
    assert_eq!(c.settings().iem_frame_ms, Some(5.0));
    for (ms, samples) in [(2.5, 120), (10.0, 480), (20.0, 960), (5.0, 240)] {
        c.desk(&json!({"iem_frame_ms": ms})).unwrap();
        assert_eq!(c.settings().iem_frame_ms, Some(ms));
        assert_eq!(c.shared.iem.frame_samples(), samples);
    }
}

/// A phone sending a message every 15 ms (each makes its channel look between ticks)
/// still gets its meters at the desk's rate: 10 a second at 10 Hz, not more.
#[test]
fn meters_keep_their_rate_while_a_phone_sends() {
    let c = console("IEM meter rate test", |_| {});
    let _f = feed(&c, 1, 1, 0.25);
    c.channel(1, &json!({"name": "Kick", "iem": true})).unwrap();
    assert_eq!(c.settings().iem_meter_hz, 10);
    let (port, stop) = events_server(&c, |_| idn_web::Who::host(""));
    let mut ws = events_client(port, Duration::from_millis(5));
    let send =
        |ws: &mut TestWs, v: Value| ws.send(tungstenite::Message::text(v.to_string())).unwrap();
    send(&mut ws, json!({"subscribe": ["iem_meters"]}));
    // Measuring under way first.
    let _ = next_of_type(&mut ws, "iem_meters");
    let start = Instant::now();
    let (mut sent_at, mut n, mut id) = (start, 0usize, 0u64);
    while start.elapsed() < Duration::from_secs(3) {
        if sent_at.elapsed() >= Duration::from_millis(15) {
            id += 1;
            send(&mut ws, json!({"id": id}));
            sent_at = Instant::now();
        }
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                n += usize::from(v["type"] == "iem_meters");
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => panic!("{e}"),
        }
    }
    // (Several between any two ticks, however coarse this machine's socket timer is.)
    assert!(id >= 100, "{id} messages sent");
    // 10 ± 1 a second over 3 s.
    assert!((27..=33).contains(&n), "{n} meter messages in 3 s");
    stop.store(true, Ordering::Relaxed);
}

/// A subscription naming a topic the caller may not have (an IEM mix's token: not the
/// audit) still subscribes the rest, and says which was refused; a channel that turns to
/// such a token loses the audit it had.
#[test]
fn a_refused_topic_leaves_the_others_subscribed() {
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};
    use idn_web::{SiteKeys, TokenCheck, Who};
    let key = KeyFile::generate().unwrap();
    let site = key.fingerprint()[..16].to_owned();
    let (public, s2) = (key.public, site.clone());
    let check = TokenCheck::builder("desk")
        .keys(move || {
            Some(SiteKeys {
                ca_public: public,
                site: s2.clone(),
                machine: "m1".into(),
                options: Default::default(),
            })
        })
        .build();
    let tok = |sub: &str, scope: &str| {
        let c = Claims::new(
            &site,
            sub,
            sub,
            "desk",
            "m1",
            Scope::parse(scope).unwrap(),
            idn_common::epoch::secs(),
            600,
        )
        .unwrap();
        token::sign(&c, &key).unwrap()
    };
    let c = console("IEM refused topic test", |cfg| {
        cfg.token_check = Some(check.clone());
    });
    let _f = feed(&c, 1, 1, 0.25);
    c.channel(1, &json!({"name": "Kick", "iem": true})).unwrap();
    c.iem_mix_add("Drums", Some("drums")).unwrap();
    let (port, stop) = events_server(&c, move |r| Who::pending(r, check.clone()));
    let send =
        |ws: &mut TestWs, v: Value| ws.send(tungstenite::Message::text(v.to_string())).unwrap();
    let mut ws = events_client(port, Duration::from_millis(100));
    send(&mut ws, json!({"token": tok("drummer", "iem:drums")}));
    assert_eq!(next_of_type(&mut ws, "token")["ok"], true);
    send(&mut ws, json!({"subscribe": ["audit", "iem_meters"]}));
    let r = next_of_type(&mut ws, "subscribe");
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(r["refused"], json!(["audit"]), "{r}");
    assert!(r["error"].is_string(), "{r}");
    let m = next_of_type(&mut ws, "iem_meters");
    assert!(m["ch"].is_object(), "{m}");
    // Control first, the audit taken; then the mix's token: the audit ends, said.
    let mut ws = events_client(port, Duration::from_millis(100));
    send(&mut ws, json!({"token": tok("engineer", "control")}));
    assert_eq!(next_of_type(&mut ws, "token")["ok"], true);
    send(&mut ws, json!({"subscribe": ["audit"]}));
    assert_eq!(next_of_type(&mut ws, "subscribe")["ok"], true);
    send(&mut ws, json!({"token": tok("drummer", "iem:drums")}));
    assert_eq!(next_of_type(&mut ws, "token")["ok"], true);
    let r = next_of_type(&mut ws, "subscribe");
    assert_eq!(
        (r["ok"].clone(), r["refused"].clone()),
        (json!(false), json!(["audit"])),
        "{r}"
    );
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn talkback_reaches_the_mixes_chosen_over_their_own_settings() {
    let c = console("IEM talkback test", |cfg| cfg.iem.port = None);
    c.iem_mix_add("Bass", None).unwrap();
    c.iem_mix_add("Keys", None).unwrap();
    c.talkback(&json!({"channel": 3, "to_iem": true, "iem_mixes": ["bass"], "iem_db": 4.0}))
        .unwrap();
    let flow = c.iem_description();
    let lane: Vec<&Value> = flow["channels"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|ch| ch["talkback"] == true)
        .collect();
    assert_eq!(lane.len(), 1, "{flow}");
    assert_eq!(lane[0]["id"], 3);
    let on = |mix: &str| {
        c.iem_token_state(&format!("iem:{mix}"), &[mix.to_owned()])["mix"]["talkback"].clone()
    };
    // Off: no mix hears it.
    assert_eq!(on("bass"), json!({"on": false}));
    c.talkback(&json!({"on": true})).unwrap();
    assert_eq!(
        on("bass"),
        json!({"on": true, "level_db": 4.0, "dim_db": -10.0})
    );
    assert_eq!(on("keys"), json!({"on": false}));
    // "all": every mix.
    c.talkback(&json!({"iem_mixes": "all"})).unwrap();
    assert_eq!(on("keys")["on"], true);
    assert!(c.talkback(&json!({"iem_mixes": "some"})).is_err());
    // Out of range: kept within it; an id that can't be a mix's left out.
    c.talkback(
        &json!({"iem_db": 40.0, "iem_dim_db": 5.0, "iem_mixes": ["keys", "no way", "keys"]}),
    )
    .unwrap();
    let t = &c.settings().talkback;
    assert_eq!((t.iem_db, t.iem_dim_db), (10.0, 0.0));
    assert_eq!(t.iem_mixes, vec!["keys".to_owned()]);
    assert_eq!(on("bass")["on"], false);
    // Not to the phones: nobody hears it there, and no lane is flagged.
    c.talkback(&json!({"to_iem": false})).unwrap();
    assert_eq!(on("keys")["on"], false);
    assert!(
        c.iem_description()["channels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|ch| ch.get("talkback").is_none())
    );
}
