//! The display service without screens or a network: a driver in memory stands for the
//! screens' processes (what they were sent, what they say).

use super::*;
use idn_display_proto::proto::{Showing, Stats};
use idn_open_protocol::trust::pki::KeyFile;
use idn_open_protocol::trust::token::{self, Claims, Scope};
use idn_web::{Request, SiteKeys, TokenCheck};

/// What a test has called before each look at the disk ([`Files`]'s `on_look`).
pub(super) type OnLook = Arc<dyn Fn() + Send + Sync>;

/// What the fake screens were sent, and what they are to say next, by screen.
#[derive(Default)]
struct Shared {
    sent: BTreeMap<String, Vec<ToChild>>,
    say: BTreeMap<String, Vec<FromChild>>,
    started: BTreeMap<String, usize>,
    end: BTreeMap<String, String>,
    /// Screens taken out of the listing (unplugged).
    unplugged: std::collections::BTreeSet<String>,
    /// The TVs by screen (`None`: no HDMI-CEC on the machine; a screen missing: none on
    /// its connector), their sound where they say it, and what they were asked.
    tvs: Option<BTreeMap<String, Result<TvPower, String>>>,
    tv_audio: BTreeMap<String, TvAudio>,
    tv_asked: Vec<(TvAt, Asked)>,
}

/// One ask of a fake TV.
#[derive(Debug, Clone, PartialEq)]
enum Asked {
    Power(TvAsk),
    Volume { up: bool, steps: u32 },
    Mute(Option<bool>),
}

#[derive(Default)]
struct Fake {
    screens: Mutex<Vec<ScreenInfo>>,
    shared: Arc<Mutex<Shared>>,
}

struct FakeLink {
    name: String,
    shared: Arc<Mutex<Shared>>,
}

impl Driver for Fake {
    fn list(&self) -> Result<Vec<ScreenInfo>, String> {
        let gone = self.shared.lock_ok().unplugged.clone();
        Ok(self
            .screens
            .lock_ok()
            .iter()
            .filter(|s| !gone.contains(&s.name))
            .cloned()
            .collect())
    }

    fn start(&self, s: &ScreenInfo) -> Result<Box<dyn ChildLink>, String> {
        let mut g = self.shared.lock_ok();
        *g.started.entry(s.name.clone()).or_default() += 1;
        g.end.remove(&s.name);
        g.say
            .entry(s.name.clone())
            .or_default()
            .push(FromChild::Ready {
                screen: s.clone(),
                adapter: "test GPU".into(),
            });
        Ok(Box::new(FakeLink {
            name: s.name.clone(),
            shared: self.shared.clone(),
        }))
    }

    fn tv(&self, at: &TvAt, ask: TvAsk) -> Option<Result<(), String>> {
        self.ask_tv(at, Asked::Power(ask), |g| {
            let p = if ask == TvAsk::Standby {
                TvPower::Standby
            } else {
                TvPower::On
            };
            if let Some(t) = g.tvs.as_mut() {
                t.insert(at.screen.clone(), Ok(p));
            }
            Ok(())
        })
    }

    fn tv_volume(&self, at: &TvAt, up: bool, steps: u32) -> Option<Result<(), String>> {
        self.ask_tv(at, Asked::Volume { up, steps }, |g| {
            if let Some(a) = g.tv_audio.get_mut(&at.screen)
                && let Some(v) = a.volume.as_mut()
            {
                *v = if up {
                    (*v as u32 + steps).min(100) as u8
                } else {
                    (*v as u32).saturating_sub(steps) as u8
                };
            }
            Ok(())
        })
    }

    fn tv_mute(&self, at: &TvAt, muted: Option<bool>) -> Option<Result<(), String>> {
        self.ask_tv(at, Asked::Mute(muted), |g| {
            match (g.tv_audio.get_mut(&at.screen), muted) {
                (Some(a), Some(m)) => a.muted = m,
                (Some(a), None) => a.muted = !a.muted,
                // (As the library answers a TV that doesn't say it.)
                (None, Some(_)) => {
                    return Err("this TV doesn't say whether it is muted: only changing it \
                                over works on it"
                        .into());
                }
                (None, None) => {}
            }
            Ok(())
        })
    }

    fn tv_seen(&self, at: &TvAt) -> Option<TvSeen> {
        let power = self.tv_of(at)??;
        let audio = power
            .is_ok()
            .then(|| self.shared.lock_ok().tv_audio.get(&at.screen).copied())
            .flatten();
        Some(TvSeen { power, audio })
    }
}

impl Fake {
    fn tv_of(&self, at: &TvAt) -> Option<Option<Result<TvPower, String>>> {
        let g = self.shared.lock_ok();
        Some(g.tvs.as_ref()?.get(&at.screen).cloned())
    }

    /// `ask` kept and, where the screen's TV is there, `then` done to it.
    fn ask_tv(
        &self,
        at: &TvAt,
        ask: Asked,
        then: impl FnOnce(&mut Shared) -> Result<(), String>,
    ) -> Option<Result<(), String>> {
        let tv = self.tv_of(at)?;
        let mut g = self.shared.lock_ok();
        g.tv_asked.push((at.clone(), ask));
        Some(match tv {
            None => Err("no HDMI-CEC adapter on its connector".into()),
            Some(Err(e)) => Err(e),
            Some(Ok(_)) => then(&mut g),
        })
    }
}

impl ChildLink for FakeLink {
    fn send(&mut self, m: &ToChild) -> Result<(), String> {
        let mut g = self.shared.lock_ok();
        // A thumbnail is answered at once, with a JPEG of the screen's colour.
        if let ToChild::Thumbnail { id, width } = m {
            let h = width * 9 / 16;
            let rgba: Vec<u8> = (0..width * h).flat_map(|_| [20u8, 200, 40, 255]).collect();
            let jpeg = idn_common::jpeg::encode_rgba(*width as usize, h as usize, &rgba, 80);
            g.say
                .entry(self.name.clone())
                .or_default()
                .push(FromChild::Thumbnail {
                    id: *id,
                    jpeg: idn_common::text::base64(jpeg),
                    error: None,
                });
        }
        g.sent.entry(self.name.clone()).or_default().push(m.clone());
        Ok(())
    }

    fn recv(&mut self) -> Vec<FromChild> {
        std::mem::take(
            self.shared
                .lock_ok()
                .say
                .entry(self.name.clone())
                .or_default(),
        )
    }

    fn ended(&mut self) -> Option<String> {
        self.shared.lock_ok().end.get(&self.name).cloned()
    }
}

fn screen(name: &str, x: i32) -> ScreenInfo {
    ScreenInfo {
        name: name.into(),
        width: 1920,
        height: 1080,
        refresh_hz: 60.0,
        x,
        y: 0,
        modes: vec![
            idn_display_proto::proto::ScreenMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60.0,
            },
            idn_display_proto::proto::ScreenMode {
                width: 1280,
                height: 720,
                refresh_hz: 60.0,
            },
        ],
    }
}

fn dir(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("display-svc-{name}"))
}

/// A service on two fake screens, and its site's key and id.
fn service(d: &Path) -> (Arc<Service>, Arc<Mutex<Shared>>, KeyFile, String) {
    let key = KeyFile::generate().unwrap();
    let site = key.fingerprint()[..16].to_owned();
    let (public, s2) = (key.public, site.clone());
    let check = TokenCheck::builder("display")
        .keys(move || {
            Some(SiteKeys {
                ca_public: public,
                site: s2.clone(),
                machine: "m1".into(),
                options: Default::default(),
            })
        })
        .build();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let fake = Fake {
        screens: Mutex::new(vec![screen("DP-1", 0), screen("HDMI-A-1", 1920)]),
        shared: shared.clone(),
    };
    let svc = Service::new(d, Some(d.join("media")), Box::new(fake), Some(check));
    // (A busy machine's disk is waited for: only a look made to hang isn't answered.)
    svc.files.wait_ms.store(20_000, Ordering::Relaxed);
    (svc, shared, key, site)
}

fn request(method: &str, path: &str, query: &str, auth: Option<&str>, body: Value) -> Request {
    let mut headers: std::collections::HashMap<String, String> =
        [("x-idn-display".to_owned(), "1".to_owned())].into();
    if let Some(t) = auth {
        headers.insert("authorization".into(), format!("Bearer {t}"));
    }
    Request {
        method: method.into(),
        path: path.into(),
        query: query.into(),
        headers,
        body: if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        },
        peer: "127.0.0.1".parse().unwrap(),
        tls: false,
    }
}

fn post(svc: &Arc<Service>, cmd: &str, body: Value) -> Response {
    svc.handle(request("POST", &format!("/api/v1/{cmd}"), "", None, body))
}

use idn_web::Response;

fn body(r: &Response) -> Value {
    serde_json::from_slice(&r.body).unwrap_or(Value::Null)
}

/// A feed set: the screen's process started, told its settings and then its feed; a new
/// feed goes to the same process (no restart, no gap); no feed: the process stops.
#[test]
fn a_feed_change_goes_to_the_running_screen() {
    let d = dir("feed");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    // Nothing set: no process (the desktop stays on the screens).
    assert!(shared.lock_ok().started.is_empty());
    let r = post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(body(&r)["screen"], "DP-1");
    svc.tend();
    {
        let g = shared.lock_ok();
        assert_eq!(g.started.get("DP-1"), Some(&1));
        let sent = &g.sent["DP-1"];
        assert!(matches!(sent[0], ToChild::Settings { .. }), "{sent:?}");
        assert_eq!(
            sent[1],
            ToChild::Feed {
                source: "BOOTH (Program)".into()
            }
        );
    }
    // Another feed: the same process, told the new feed.
    let r = post(
        &svc,
        "feed",
        json!({"screen": "DP-1", "source": "LOBBY (Feed)"}),
    );
    assert_eq!(r.status, "200 OK");
    svc.tend();
    {
        let g = shared.lock_ok();
        assert_eq!(g.started.get("DP-1"), Some(&1), "not started again");
        assert_eq!(
            g.sent["DP-1"].last(),
            Some(&ToChild::Feed {
                source: "LOBBY (Feed)".into()
            })
        );
    }
    let st = svc.state();
    assert_eq!(st["screens"][0]["feed"], "LOBBY (Feed)");
    assert_eq!(st["screens"][0]["running"], true);
    assert_eq!(st["screens"][0]["adapter"], "test GPU");
    assert_eq!(st["screens"][1]["feed"], "");
    assert_eq!(st["screens"][1]["number"], 2);
    // A screen that isn't there, and a bad name.
    assert!(
        post(&svc, "feed", json!({"screen": 3, "source": "X"}))
            .status
            .starts_with("400")
    );
    assert!(
        post(&svc, "feed", json!({"screen": "DP-1", "source": "A\nB"}))
            .status
            .starts_with("400")
    );
    // No feed: the screen's process stops, the desktop is back.
    post(&svc, "feed", json!({"screen": "DP-1", "source": ""}));
    svc.tend();
    assert_eq!(svc.state()["screens"][0]["running"], false);
    // Its process ended by itself: started again after 3 s, and the reason said.
    post(&svc, "feed", json!({"screen": "DP-1", "source": "A (B)"}));
    svc.tend();
    shared
        .lock_ok()
        .end
        .insert("DP-1".into(), "no GPU for the display".into());
    svc.tend();
    let st = svc.state();
    assert_eq!(st["screens"][0]["error"], "no GPU for the display");
    let (evs, _) = svc.events_since(0);
    assert!(evs.iter().any(|e| e["event"] == "stopped"), "{evs:?}");
    svc.tend();
    assert_eq!(shared.lock_ok().started.get("DP-1"), Some(&2), "waits 3 s");
}

/// Settings are checked, only allowed files taken, kept per screen by name, and read back
/// by a new service (a restart).
#[test]
fn settings_are_checked_and_kept() {
    let d = dir("settings");
    std::fs::create_dir_all(d.join("media/slides")).unwrap();
    let logo = idn_common::jpeg::encode_rgba(8, 8, &[255u8; 8 * 8 * 4], 80);
    std::fs::write(d.join("media/church.jpg"), &logo).unwrap();
    let elsewhere = dir("outside");
    let outside = elsewhere.join("logo.png");
    std::fs::write(&outside, &logo).unwrap();
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    let bad = |b: Value| {
        let r = post(&svc, "settings", b);
        assert!(
            r.status.starts_with("400"),
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        body(&r)["error"].as_str().unwrap_or_default().to_owned()
    };
    bad(json!({"screen": "DP-1", "rotation": 45}));
    bad(json!({"screen": "DP-1", "overscan": 30}));
    bad(json!({"screen": "DP-1", "fit": "zoom"}));
    bad(json!({"screen": "DP-1", "audio": {"volume_db": 40}}));
    bad(json!({"screen": "DP-1", "fallback": {"after_s": -2}}));
    bad(json!({"screen": "DP-1", "wall": {"rows": 2, "cols": 2, "row": 2, "col": 0}}));
    bad(
        json!({"screen": "DP-1", "wall": {"rows": 1, "cols": 2, "row": 0, "col": 0, "bezel_mm": {"h": 9, "v": 0}}}),
    );
    // A file outside the media and state folders can't be a logo (it could be read back
    // as a thumbnail).
    let e = bad(
        json!({"screen": "DP-1", "fallback": {"show": "logo", "logo": outside.display().to_string()}}),
    );
    assert!(e.contains("media folder"), "{e}");
    bad(json!({"screen": "DP-1", "fallback": {"show": "slideshow", "slideshow": "nowhere"}}));
    // Taken: one field at a time, the rest kept.
    let ok = |b: Value| {
        let r = post(&svc, "settings", b);
        assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    };
    ok(json!({"screen": "DP-1", "rotation": 90, "fit": "fill"}));
    ok(json!({"screen": "DP-1", "overscan": 2.5}));
    bad(json!({"screen": "DP-1", "audio": {"hold_pictures": true, "hold_max_ms": 300}}));
    bad(json!({"screen": "DP-1", "audio": {"net_wait": "never"}}));
    bad(json!({"screen": "DP-1", "genlock": {"lock": "always"}}));
    bad(json!({"screen": "DP-1", "genlock": {"most_ppm": 9000}}));
    ok(json!({"screen": "DP-1", "genlock": {"offset_ms": -1.5}}));
    bad(json!({"screen": "DP-1", "audio": {"net_wait": "fixed", "net_wait_ms": 1001}}));
    ok(
        json!({"screen": "DP-1", "audio": {"device": "", "channels": [2, 3], "volume_db": -6,
        "hold_pictures": true, "net_wait": "fixed", "net_wait_ms": 15}}),
    );
    ok(
        json!({"screen": "DP-1", "fallback": {"after_s": 3, "show": "logo", "logo": "church.jpg", "reconnect_cap": 5}}),
    );
    ok(json!({"screen": "HDMI-A-1", "fallback": {"show": "slideshow", "slideshow": "slides"}}));
    ok(
        json!({"screen": 2, "wall": {"rows": 1, "cols": 2, "row": 0, "col": 1,
        "bezel_mm": {"h": 12, "v": 0}, "screen_mm": {"w": 1210, "h": 680}}}),
    );
    let st = svc.state();
    let s0 = &st["screens"][0]["settings"];
    assert_eq!(
        (s0["rotation"].as_u64(), s0["fit"].as_str()),
        (Some(90), Some("fill"))
    );
    assert_eq!(s0["overscan"], 2.5);
    assert_eq!(s0["audio"]["channels"], json!([2, 3]));
    assert_eq!(s0["audio"]["hold_pictures"], true);
    assert_eq!(s0["audio"]["hold_max_ms"], 60);
    assert_eq!(s0["audio"]["net_wait"], "fixed");
    assert_eq!(
        s0["genlock"],
        json!({"lock": "auto", "offset_ms": -1.5, "most_ppm": 2000, "min_hz": 48.0})
    );
    assert_eq!(s0["audio"]["net_wait_ms"], 15);
    assert_eq!(st["screens"][1]["settings"]["audio"]["net_wait"], "auto");
    assert_eq!(
        st["screens"][1]["settings"]["audio"]["hold_pictures"],
        false
    );
    assert_eq!(s0["fallback"]["reconnect_cap"], 5);
    assert_eq!(st["screens"][1]["settings"]["wall"]["col"], 1);
    // The screen's process gets the files as full paths.
    post(
        &svc,
        "feed",
        json!({"screen": "DP-1", "source": "BOOTH (Program)"}),
    );
    svc.tend();
    {
        let g = shared.lock_ok();
        let Some(ToChild::Settings { settings }) = g.sent["DP-1"]
            .iter()
            .find(|m| matches!(m, ToChild::Settings { .. }))
        else {
            panic!()
        };
        assert!(std::path::Path::new(&settings.fallback.logo).is_absolute());
        assert!(settings.fallback.logo.ends_with("church.jpg"));
    }
    // Wall null: out of the wall.
    ok(json!({"screen": 2, "wall": null}));
    assert!(svc.state()["screens"][1]["settings"]["wall"].is_null());
    // A restart: everything back from screens.json.
    drop(svc);
    let (svc2, shared2, _, _) = service(&d);
    svc2.tend();
    let st = svc2.state();
    assert_eq!(st["screens"][0]["feed"], "BOOTH (Program)");
    assert_eq!(st["screens"][0]["settings"]["rotation"], 90);
    assert_eq!(
        st["screens"][0]["settings"]["fallback"]["logo"],
        "church.jpg"
    );
    assert_eq!(
        st["screens"][1]["settings"]["fallback"]["show"],
        "slideshow"
    );
    // A screen unplugged keeps its settings (listed as not connected), until forgotten
    // (neither was checked).
    shared2.lock_ok().unplugged.insert("HDMI-A-1".into());
    svc2.inner.lock_ok().list_soon();
    svc2.tend();
    let st = svc2.state();
    let hdmi = |st: &Value| {
        st["screens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "HDMI-A-1")
            .cloned()
    };
    let unplugged = hdmi(&st).expect("still in the state");
    assert_eq!(unplugged["connected"], false);
    assert_eq!(unplugged["settings"]["fallback"]["show"], "slideshow");
    let r = post(&svc2, "forget", json!({"screen": "HDMI-A-1"}));
    assert_eq!(r.status, "200 OK");
    assert!(hdmi(&svc2.state()).is_none(), "forgotten");
    let kept: Value = serde_json::from_slice(&std::fs::read(d.join(FILE)).unwrap()).unwrap();
    assert!(kept.get("HDMI-A-1").is_none(), "{kept}");
    assert!(kept.get("DP-1").is_some(), "{kept}");
}

/// A feed, label or settings set to what a screen with nothing saved has already (none,
/// the defaults) saves no empty entry for it (one was added, and written
/// with the next change).
#[test]
fn the_same_feed_or_label_saves_nothing() {
    let d = dir("same-value");
    let (svc, _, _, _) = service(&d);
    svc.tend();
    for (cmd, b) in [
        ("feed", json!({"screen": "HDMI-A-1", "source": ""})),
        ("label", json!({"screen": "HDMI-A-1", "label": ""})),
        ("settings", json!({"screen": "HDMI-A-1"})),
        ("settings", json!({"screen": "HDMI-A-1", "wall": null})),
    ] {
        assert_eq!(post(&svc, cmd, b).status, "200 OK", "{cmd}");
    }
    // Another screen's change: the file written.
    let feed = json!({"screen": "DP-1", "source": "BOOTH (Program)"});
    assert_eq!(post(&svc, "feed", feed).status, "200 OK");
    let kept: Value = serde_json::from_slice(&std::fs::read(d.join(FILE)).unwrap()).unwrap();
    assert!(kept.get("HDMI-A-1").is_none(), "{kept}");
    assert!(kept.get("DP-1").is_some(), "{kept}");
}

/// A change that can't be saved (the disk full, the folder read-only) is refused and not
/// made: never answered OK and then gone after a restart.
#[test]
fn a_change_that_cant_be_saved_is_refused() {
    let d = dir("unsaved");
    let (svc, _, _, _) = service(&d);
    svc.tend();
    let feed = json!({"screen": 1, "source": "BOOTH (Program)"});
    assert_eq!(post(&svc, "feed", feed).status, "200 OK");
    // (A folder where each file goes: no write replaces it, whoever runs the test.)
    std::fs::remove_file(d.join(FILE)).unwrap();
    std::fs::create_dir(d.join(FILE)).unwrap();
    std::fs::create_dir(d.join(SERVICE_FILE)).unwrap();
    let refused = |cmd: &str, b: Value| {
        let r = post(&svc, cmd, b);
        assert!(!r.status.starts_with("200"), "{cmd}: {}", r.status);
    };
    refused("feed", json!({"screen": 1, "source": "LOBBY (Feed)"}));
    refused("settings", json!({"screen": 1, "rotation": 90}));
    refused("label", json!({"screen": 1, "label": "Stage left"}));
    refused("forget", json!({"screen": 1}));
    refused("lan", json!({"on": false}));
    let st = svc.state();
    let s0 = &st["screens"][0];
    assert_eq!(s0["feed"], "BOOTH (Program)");
    assert_eq!(s0["settings"]["rotation"], 0);
    assert_eq!(s0["label"], "");
    assert_eq!(st["lan"]["on"], true);
    assert!(!svc.lan_off());
}

/// Screens whose file can't be read when the service starts (a folder in its place) are not
/// saved over: a change is refused as busy, and once the file can be read its screens are
/// taken up.
#[test]
fn screens_that_cant_be_read_are_not_saved_over() {
    use idn_common::code::Code;
    let d = dir("unread");
    std::fs::create_dir(d.join(FILE)).unwrap();
    std::fs::create_dir(d.join(SERVICE_FILE)).unwrap();
    let (svc, _, _, _) = service(&d);
    svc.tend();
    let label = |n: u64| svc.command_by("label", &json!({"screen": n, "label": "Left"}), "");
    assert_eq!(label(1).unwrap_err().code, Code::Busy);
    let lan = |on: bool| svc.command_by("lan", &json!({"on": on}), "");
    assert_eq!(lan(false).unwrap_err().code, Code::Busy);
    assert!(d.join(FILE).is_dir() && d.join(SERVICE_FILE).is_dir());
    // Said, and the network's API closed: it may have been turned off.
    let st = svc.state();
    let unread: Vec<&Value> = st["problems"].as_array().unwrap().iter().collect();
    assert_eq!(unread.len(), 2, "{unread:?}");
    assert!(unread.iter().all(|p| p["problem"] == "settings_unread"));
    assert!(svc.lan_off());
    assert_eq!(st["lan"]["on"], false);

    std::fs::remove_dir(d.join(FILE)).unwrap();
    std::fs::write(d.join(FILE), r#"{"DP-1": {"feed": "BOOTH (Program)"}}"#).unwrap();
    std::fs::remove_dir(d.join(SERVICE_FILE)).unwrap();
    std::fs::write(d.join(SERVICE_FILE), r#"{"lan_off": true}"#).unwrap();
    {
        let mut g = svc.inner.lock_ok();
        g.saved_unread.look_now();
        g.own_unread.look_now();
    }
    svc.tend();
    assert_eq!(svc.state()["screens"][0]["feed"], "BOOTH (Program)");
    assert!(svc.lan_off());
    label(2).unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(d.join(FILE)).unwrap()).unwrap();
    assert_eq!(saved["DP-1"]["feed"], "BOOTH (Program)");
    assert_eq!(saved["HDMI-A-1"]["label"], "Left");
}

/// Identify over moves the state's version, so a long poll hears it at once (
/// on a screen playing its feed nothing else moved it, and the poll waited 20 s).
#[test]
fn identify_ending_moves_the_state() {
    let d = dir("identify-ends");
    let (svc, _, _, _) = service(&d);
    svc.tend();
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    svc.tend();
    svc.tend();
    post(&svc, "identify", json!({"screen": 1, "seconds": 0.5}));
    svc.tend();
    assert_eq!(svc.state()["screens"][0]["identify"], true);
    let v = svc.version();
    std::thread::sleep(Duration::from_millis(600));
    svc.tend();
    assert_eq!(svc.state()["screens"][0]["identify"], false);
    assert!(svc.version() > v, "the state moved");
}

/// A screen whose process failed while it ran only for identify isn't listed as failing
/// once identify is over (`screen_failed` stayed for good).
#[test]
fn a_screen_no_longer_wanted_isnt_failing() {
    let d = dir("failed-idle");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    post(
        &svc,
        "identify",
        json!({"screen": "HDMI-A-1", "seconds": 0.5}),
    );
    svc.tend();
    shared
        .lock_ok()
        .end
        .insert("HDMI-A-1".into(), "no GPU for the display".into());
    svc.tend();
    assert_eq!(svc.state()["screens"][1]["error"], "no GPU for the display");
    std::thread::sleep(Duration::from_millis(600));
    svc.tend();
    let st = svc.state();
    assert_eq!(st["screens"][1]["error"], "");
    assert!(
        st["problems"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["problem"] != "screen_failed"),
        "{}",
        st["problems"]
    );
}

/// A feed lost, then its screen's process started again (it ended, or a person restarted
/// it): the feed coming back is `recovered` (to the Site Manager's log), not `playing`; a
/// new feed's first picture is `playing`.
#[test]
fn a_feed_back_after_its_process_restarted_is_recovered() {
    let d = dir("recovered-after-restart");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    svc.tend();
    let say = |st: Status| {
        shared
            .lock_ok()
            .say
            .entry("DP-1".into())
            .or_default()
            .push(FromChild::Status { status: st });
        svc.tend();
    };
    let status = |state, showing| Status {
        state,
        showing,
        ..Default::default()
    };
    let lost = || Status {
        reason: "the source went away".into(),
        ..status(State::Lost, Showing::Last)
    };
    let names = |seq| {
        let (evs, _) = svc.events_since(seq);
        evs.iter()
            .filter_map(|e| e["event"].as_str().map(str::to_owned))
            .collect::<Vec<String>>()
    };
    say(status(State::Playing, Showing::Feed));
    say(lost());
    // Its process ends (a GPU reset), then is started again (at once, by a restart).
    shared
        .lock_ok()
        .end
        .insert("DP-1".into(), "the GPU was reset".into());
    svc.tend();
    assert_eq!(post(&svc, "restart", json!({"screen": 1})).status, "200 OK");
    svc.tend();
    assert_eq!(shared.lock_ok().started.get("DP-1"), Some(&2));
    let seq = svc.event_seq();
    say(status(State::Connecting, Showing::Last));
    say(status(State::Playing, Showing::Feed));
    assert_eq!(names(seq), ["recovered"]);
    // A person's restart while the feed is lost: the same.
    let seq = svc.event_seq();
    say(lost());
    assert_eq!(post(&svc, "restart", json!({"screen": 1})).status, "200 OK");
    svc.tend();
    say(status(State::Connecting, Showing::Last));
    say(status(State::Playing, Showing::Feed));
    assert_eq!(names(seq), ["lost", "restarted", "recovered"]);
    // A new feed while lost: its first picture is `playing`.
    let seq = svc.event_seq();
    say(lost());
    post(&svc, "feed", json!({"screen": 1, "source": "LOBBY (Feed)"}));
    say(status(State::Connecting, Showing::Last));
    say(status(State::Playing, Showing::Feed));
    assert_eq!(names(seq), ["lost", "playing"]);
}

/// A feed with nothing to show it on (an app in the background) is `hidden`, then `shown`:
/// neither a loss nor a new feed's first picture, and no problem.
#[test]
fn a_feed_hidden_and_shown_again_is_not_lost() {
    let status = |state| Status {
        state,
        ..Default::default()
    };
    let names = |was, now| -> Vec<&str> {
        transitions(&status(was), &status(now), "BOOTH (Program)")
            .iter()
            .map(|(e, _)| *e)
            .collect()
    };
    assert_eq!(names(State::Playing, State::Hidden), ["hidden"]);
    assert!(names(State::Hidden, State::Hidden).is_empty());
    assert_eq!(names(State::Hidden, State::Playing), ["shown"]);
    assert_eq!(names(State::Hidden, State::Lost), ["lost"]);
    // Back while hidden; one never seen before it was shown.
    assert_eq!(
        names(State::Fallback, State::Hidden),
        ["recovered", "hidden"]
    );
    assert_eq!(names(State::Connecting, State::Hidden), ["hidden"]);
    assert_eq!(names(State::Connecting, State::Playing), ["playing"]);
    assert!(state::screen_problems("HDMI", &status(State::Hidden), "").is_empty());
    assert_eq!(
        serde_json::to_value(State::Hidden).unwrap(),
        json!("hidden")
    );
}

/// A saved logo removed from the media folder since doesn't block a change to another
/// setting; a fallback given is still checked.
#[test]
fn a_saved_logo_gone_doesnt_block_other_settings() {
    let d = dir("logo-gone");
    std::fs::create_dir_all(d.join("media")).unwrap();
    let logo = idn_common::jpeg::encode_rgba(8, 8, &[255u8; 8 * 8 * 4], 80);
    std::fs::write(d.join("media/church.jpg"), &logo).unwrap();
    let (svc, _, _, _) = service(&d);
    svc.tend();
    let fallback = json!({"screen": "DP-1", "fallback": {"show": "logo", "logo": "church.jpg"}});
    let r = post(&svc, "settings", fallback.clone());
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    std::fs::remove_file(d.join("media/church.jpg")).unwrap();
    let r = post(&svc, "settings", json!({"screen": "DP-1", "rotation": 90}));
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(svc.state()["screens"][0]["settings"]["rotation"], 90);
    assert!(post(&svc, "settings", fallback).status.starts_with("400"));
}

/// A screen's settings are resolved (their files looked for) again when they change, not
/// at every look (each look checked every path on the disk).
#[test]
fn settings_are_resolved_again_only_when_changed() {
    let d = dir("resolve-once");
    std::fs::create_dir_all(d.join("media")).unwrap();
    let logo = idn_common::jpeg::encode_rgba(8, 8, &[255u8; 8 * 8 * 4], 80);
    std::fs::write(d.join("media/church.jpg"), &logo).unwrap();
    // (Another file: an empty media folder is one not mounted now.)
    std::fs::write(d.join("media/other.jpg"), &logo).unwrap();
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    let fallback = json!({"screen": "DP-1", "fallback": {"show": "logo", "logo": "church.jpg"}});
    assert_eq!(post(&svc, "settings", fallback).status, "200 OK");
    post(
        &svc,
        "feed",
        json!({"screen": "DP-1", "source": "BOOTH (Program)"}),
    );
    svc.tend();
    let sent = || -> Vec<Settings> {
        shared.lock_ok().sent["DP-1"]
            .iter()
            .filter_map(|m| match m {
                ToChild::Settings { settings } => Some(settings.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(sent().len(), 1);
    assert!(sent()[0].fallback.logo.ends_with("church.jpg"));
    // The file gone: the next look doesn't look for it again (the settings didn't change).
    std::fs::remove_file(d.join("media/church.jpg")).unwrap();
    svc.tend();
    assert_eq!(sent().len(), 1, "not resolved again");
    // A change is resolved and sent at once.
    let r = post(&svc, "settings", json!({"screen": "DP-1", "rotation": 90}));
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    svc.tend();
    let all = sent();
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].view.rotation, 90);
    assert_eq!(all[1].fallback.logo, "", "the logo gone");
}

/// A media folder away (its share not mounted: missing, or an empty mount point) takes no
/// logo off a screen; a logo removed from it does.
#[test]
fn a_media_folder_away_keeps_the_logo() {
    let d = dir("media-away");
    let media = d.join("media");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("church.jpg"), b"x").unwrap();
    std::fs::write(media.join("other.jpg"), b"x").unwrap();
    let files = Files::new(&d, Some(media.clone()));
    assert!(
        files
            .find("church.jpg")
            .is_some_and(|p| p.ends_with("church.jpg"))
    );
    assert_eq!(files.find("").as_deref(), Some(""), "no site logo in it");
    std::fs::rename(&media, d.join("elsewhere")).unwrap();
    assert_eq!(files.find("church.jpg"), None);
    assert_eq!(files.find(""), None);
    std::fs::create_dir(&media).unwrap();
    assert_eq!(files.find("church.jpg"), None);
    // The service's own logo is still found.
    std::fs::write(d.join("logo.png"), b"x").unwrap();
    assert!(files.find("").is_some_and(|p| p.ends_with("logo.png")));
    std::fs::write(media.join("other.jpg"), b"x").unwrap();
    assert_eq!(files.find("church.jpg").as_deref(), Some(""), "removed");
}

/// Nothing outside the media and state folders is taken as a logo or a slideshow, however
/// it is named: a folder that is there, a way up and out, a link that leads out; nor a file
/// of the state folder that is no picture. What was set stays.
#[cfg(unix)]
#[test]
fn nothing_outside_the_folders_is_shown() {
    use std::os::unix::fs::symlink;
    let d = dir("folders");
    let elsewhere = dir("folders-outside");
    let media = d.join("media");
    std::fs::create_dir_all(media.join("slides")).unwrap();
    let picture = idn_common::jpeg::encode_rgba(8, 8, &[255u8; 8 * 8 * 4], 80);
    for p in [media.join("church.jpg"), elsewhere.join("logo.jpg")] {
        std::fs::write(p, &picture).unwrap();
    }
    symlink(&*elsewhere, media.join("out")).unwrap();
    symlink(elsewhere.join("logo.jpg"), media.join("out.jpg")).unwrap();
    let (svc, _, _, _) = service(&d);
    svc.tend();
    let set = |fallback: Value| {
        post(
            &svc,
            "settings",
            json!({"screen": "DP-1", "fallback": fallback}),
        )
    };
    let r = set(json!({"show": "logo", "logo": "church.jpg", "slideshow": "slides"}));
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    let settings = || svc.state()["screens"][0]["settings"].clone();
    let before = settings();
    let there = elsewhere.display().to_string();
    let name = elsewhere.file_name().unwrap().to_str().unwrap();
    let up = format!("../../{name}");
    assert!(media.join(&up).is_dir(), "beside this test's folder");
    for folder in [there.as_str(), up.as_str(), "out"] {
        let r = set(json!({"show": "slideshow", "slideshow": folder}));
        assert!(r.status.starts_with("400"), "{folder}: {}", r.status);
    }
    let saved = d.join(FILE).display().to_string();
    assert!(d.join(FILE).is_file());
    for logo in [
        format!("{there}/logo.jpg"),
        format!("{up}/logo.jpg"),
        "out/logo.jpg".to_owned(),
        "out.jpg".to_owned(),
        saved,
    ] {
        let r = set(json!({"show": "logo", "logo": logo}));
        assert!(r.status.starts_with("400"), "{logo}: {}", r.status);
    }
    assert_eq!(settings(), before);
}

/// The site's own logo that is a link out of the folders isn't shown; one to another
/// picture in them is, as is a plain file beside the link.
#[cfg(unix)]
#[test]
fn a_site_logo_that_leads_out_is_not_shown() {
    use std::os::unix::fs::symlink;
    let d = dir("logo-link");
    let elsewhere = dir("logo-link-outside");
    let media = d.join("media");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(elsewhere.join("logo.png"), b"x").unwrap();
    std::fs::write(media.join("church.png"), b"x").unwrap();
    symlink(elsewhere.join("logo.png"), media.join("logo.png")).unwrap();
    symlink(elsewhere.join("logo.png"), d.join("logo.png")).unwrap();
    let files = Files::new(&d, Some(media.clone()));
    assert_eq!(files.find("").as_deref(), Some(""));
    std::fs::write(media.join("logo.jpg"), b"x").unwrap();
    assert!(files.find("").is_some_and(|p| p.ends_with("logo.jpg")));
    std::fs::remove_file(media.join("logo.png")).unwrap();
    symlink("church.png", media.join("logo.png")).unwrap();
    assert!(files.find("").is_some_and(|p| p.ends_with("church.png")));
}

/// The ports as they are served: open on this machine, for site tokens only on the
/// network, and the network's let go once it is no longer wanted. (Real time: that is
/// looked at every few seconds.)
#[test]
fn the_network_port_asks_for_a_token() {
    use idn_common::testing::{test_port, wait_for};
    let d = dir("ports");
    let (svc, _, key, site) = service(&d);
    svc.tend();
    let now = idn_common::epoch::secs();
    let c = Claims::new(
        &site,
        "alice",
        "alice",
        "display",
        "*",
        Scope::Read,
        now,
        600,
    )
    .unwrap();
    let token = token::sign(&c, &key).unwrap();
    let (here, lan) = (test_port(), test_port());
    let wanted = Arc::new(AtomicBool::new(true));
    let want = wanted.clone();
    let stop = api::serve_when(&svc, Some(here), Some(lan), move || {
        want.load(Ordering::Relaxed)
    })
    .unwrap();
    let get = |url: &str, token: Option<&str>| {
        let headers: Vec<_> = token
            .map(|t| ("Authorization".to_owned(), format!("Bearer {t}")))
            .into_iter()
            .collect();
        let wait = Duration::from_secs(10);
        idn_web::httpc::request("GET", url, &headers, None, true, wait).map(|(status, _)| status)
    };
    let on_lan = format!("https://127.0.0.1:{lan}/api/v1/state");
    let on_here = format!("http://127.0.0.1:{here}/api/v1/state");
    let wait = Duration::from_secs(30);
    wait_for("the network port", wait, || get(&on_lan, None).is_ok());
    assert_eq!(get(&on_lan, None).unwrap(), 401);
    assert_eq!(get(&on_lan, Some(&token)).unwrap(), 200);
    assert_eq!(get(&on_here, None).unwrap(), 200);
    wanted.store(false, Ordering::Relaxed);
    wait_for("the network port let go", wait, || {
        std::net::TcpStream::connect(("127.0.0.1", lan)).is_err()
    });
    assert_eq!(get(&on_here, None).unwrap(), 200, "this machine's stays");
    stop.store(true, Ordering::Relaxed);
}

/// A file outside the folders gets the same answer whether it is there or not, by a full
/// path or one that climbs out, and the answer names no folder of this machine; one
/// missing inside them is said as missing.
#[test]
fn an_answer_does_not_say_which_files_exist() {
    let d = dir("no-probing");
    let (state, media, other) = (d.join("state"), d.join("media"), d.join("other"));
    for f in [&state, &media, &other] {
        std::fs::create_dir_all(f).unwrap();
    }
    std::fs::write(other.join("there"), b"x").unwrap();
    let svc = Service::new(&state, None, Box::new(Fake::default()), None);
    svc.set_media(Some(media));
    let said = |p: &str| svc.files.allowed(p).unwrap_err().replace(p, "PATH");
    let full = |n: &str| other.join(n).display().to_string();
    let there = said(&full("there"));
    assert_eq!(there, said(&full("missing")));
    assert_eq!(there, said("../other/there"));
    assert_eq!(there, said("../other/missing"));
    assert!(!there.contains(&*d.to_string_lossy()), "{there}");
    assert_ne!(said("missing.png"), there);
}

/// The media folder learned after the start is used from then on: its files are taken by the
/// settings and its logo is the site's; the state's readers are told.
#[test]
fn the_media_folder_may_come_later() {
    let d = dir("media-late");
    let media = d.join("elsewhere");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("logo.png"), b"x").unwrap();
    std::fs::write(media.join("church.jpg"), b"x").unwrap();
    let state = d.join("state");
    let svc = Service::new(&state, None, Box::new(Fake::default()), None);
    assert!(svc.files.allowed("church.jpg").is_err());
    assert_eq!(svc.files.find("").as_deref(), Some(""));
    let before = svc.version();
    svc.set_media(Some(media.clone()));
    assert!(svc.version() > before);
    assert!(svc.files.allowed("church.jpg").is_ok());
    assert!(svc.files.find("").is_some_and(|p| p.ends_with("logo.png")));
}

/// A service started before its site's keys are there refuses tokens and says the network
/// can't use it; once they come it takes them, without a restart.
#[test]
fn the_sites_keys_may_come_later() {
    let d = dir("keys-late");
    let key = KeyFile::generate().unwrap();
    let keys = Arc::new(std::sync::OnceLock::<SiteKeys>::new());
    let k = keys.clone();
    let check = TokenCheck::builder("display")
        .keys(move || k.get().cloned())
        .build();
    let svc = Service::new(&d, None, Box::new(Fake::default()), Some(check));
    let available = || svc.state()["lan"]["available"].clone();
    assert_eq!(available(), json!(false));
    let site = key.fingerprint()[..16].to_owned();
    let now = idn_common::epoch::secs();
    let claims = Claims::new(
        &site,
        "bob",
        "bob",
        "display",
        "*",
        Scope::Control,
        now,
        600,
    )
    .unwrap();
    let tok = token::sign(&claims, &key).unwrap();
    let asked = || {
        let mut r = request("GET", "/api/v1/state", "", Some(&tok), Value::Null);
        r.peer = "10.0.0.9".parse().unwrap();
        r.tls = true;
        svc.handle_lan(r).status
    };
    assert_eq!(asked(), "401 Unauthorized");
    let _ = keys.set(SiteKeys {
        ca_public: key.public,
        site: site.clone(),
        machine: "m1".into(),
        options: Default::default(),
    });
    assert_eq!(available(), json!(true));
    assert_eq!(asked(), "200 OK");
}

/// A screen's process that says nothing for long is ended and started again after its wait,
/// its state meanwhile not `playing`; not when it was the service that didn't look.
#[test]
fn a_silent_screen_is_started_again() {
    let d = dir("silent");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    let feed = json!({"screen": 1, "source": "BOOTH (Program)"});
    assert_eq!(post(&svc, "feed", feed).status, "200 OK");
    svc.tend();
    let playing = Status {
        state: State::Playing,
        showing: Showing::Feed,
        ..Default::default()
    };
    shared
        .lock_ok()
        .say
        .entry("DP-1".into())
        .or_default()
        .push(FromChild::Status { status: playing });
    svc.tend();
    assert_eq!(svc.state()["screens"][0]["status"]["state"], "playing");
    let quiet = |by: Duration| {
        let mut g = svc.inner.lock_ok();
        let r = g.running.get_mut("DP-1").expect("it runs");
        r.heard = Instant::now().checked_sub(by).expect("up that long");
    };
    // The service itself didn't look (the computer slept): not held against it.
    quiet(SILENT_MOST);
    {
        let mut g = svc.inner.lock_ok();
        g.tended = Instant::now().checked_sub(LOOKS_APART + Duration::from_secs(1));
    }
    svc.tend();
    assert_eq!(svc.state()["screens"][0]["running"], true);
    quiet(SILENT_MOST);
    svc.tend();
    let st = svc.state();
    let s0 = &st["screens"][0];
    assert_eq!(s0["running"], false);
    assert_eq!(s0["status"]["state"], "connecting");
    let why = s0["error"].as_str().unwrap();
    assert!(why.contains("stopped answering"), "{why}");
    let (evs, _) = svc.events_since(0);
    assert!(evs.iter().any(|e| e["event"] == "stopped"), "{evs:?}");
    assert_eq!(post(&svc, "restart", json!({"screen": 1})).status, "200 OK");
    svc.tend();
    assert_eq!(shared.lock_ok().started.get("DP-1"), Some(&2));
}

/// A screen that failed and was then unplugged is not failing any more.
#[test]
fn an_unplugged_screen_isnt_failing() {
    let d = dir("unplugged-failed");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    let feed = json!({"screen": "HDMI-A-1", "source": "BOOTH (Program)"});
    assert_eq!(post(&svc, "feed", feed).status, "200 OK");
    svc.tend();
    {
        let mut g = shared.lock_ok();
        g.end.insert("HDMI-A-1".into(), "it stopped".into());
        g.unplugged.insert("HDMI-A-1".into());
    }
    svc.tend();
    assert_eq!(svc.state()["screens"][1]["error"], "it stopped");
    svc.inner.lock_ok().list_soon();
    svc.tend();
    let st = svc.state();
    assert_eq!(st["screens"][1]["connected"], false);
    assert_eq!(st["screens"][1]["error"], "");
    assert_eq!(st["problems"], json!([]));
}

/// The disk is never looked at with the service locked: a media folder on a share that
/// stopped answering held up the state and every command. A setting changed during a look
/// is resolved at the next one, and what the look found isn't sent for it.
#[test]
fn files_are_looked_for_outside_the_lock() {
    let d = dir("look-unlocked");
    std::fs::create_dir_all(d.join("media/slides")).unwrap();
    let logo = idn_common::jpeg::encode_rgba(8, 8, &[255u8; 8 * 8 * 4], 80);
    std::fs::write(d.join("media/church.jpg"), &logo).unwrap();
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    // How many looks, and how many of them with the lock held.
    let looks = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
    let turn = Arc::new(AtomicBool::new(false));
    let (me, n, t) = (Arc::downgrade(&svc), looks.clone(), turn.clone());
    let one = Mutex::new(());
    *svc.files.on_look.lock_ok() = Some(Arc::new(move || {
        // (One look at a time: two would find the lock held by each other.)
        let _one = one.lock_ok();
        let svc = me.upgrade().expect("the service");
        n.0.fetch_add(1, Ordering::Relaxed);
        let Some(mut g) = svc.inner.try_lock_ok() else {
            n.1.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if t.swap(false, Ordering::Relaxed) {
            let s = g.saved.get_mut("DP-1").expect("saved");
            s.settings.view.rotation = 180;
        }
    }));
    let fallback = json!({"screen": "DP-1", "fallback":
        {"show": "slideshow", "logo": "church.jpg", "slideshow": "slides"}});
    let r = post(&svc, "settings", fallback);
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    let checked = looks.0.load(Ordering::Relaxed);
    assert!(checked > 0, "its files looked for");
    let feed = json!({"screen": "DP-1", "source": "BOOTH (Program)"});
    assert_eq!(post(&svc, "feed", feed).status, "200 OK");
    svc.tend();
    assert!(looks.0.load(Ordering::Relaxed) > checked, "and again");
    let rotations = || -> Vec<u16> {
        shared.lock_ok().sent["DP-1"]
            .iter()
            .filter_map(|m| match m {
                ToChild::Settings { settings } => Some(settings.view.rotation),
                _ => None,
            })
            .collect()
    };
    assert_eq!(rotations(), [0]);
    // Changed by a command, and once more while its files are looked for.
    let r = post(&svc, "settings", json!({"screen": "DP-1", "rotation": 90}));
    assert_eq!(r.status, "200 OK");
    turn.store(true, Ordering::Relaxed);
    svc.tend();
    assert_eq!(rotations(), [0], "not the settings of before");
    svc.tend();
    assert_eq!(rotations(), [0, 180]);
    assert_eq!(looks.1.load(Ordering::Relaxed), 0, "looked at while locked");
}

/// A look at the media folder that never ends (a share that stopped answering) holds up no
/// screen: a change reaches the one running, with the logo it has, and another one starts,
/// without its logo. One look at a file is made at a time, and what it finds in the end is
/// used.
#[test]
fn a_look_that_hangs_holds_up_no_screen() {
    let d = dir("look-hangs");
    std::fs::create_dir_all(d.join("media")).unwrap();
    let logo = idn_common::jpeg::encode_rgba(8, 8, &[255u8; 8 * 8 * 4], 80);
    std::fs::write(d.join("media/church.jpg"), &logo).unwrap();
    std::fs::write(d.join("media/logo.jpg"), &logo).unwrap();
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    let set = |cmd: &str, body: Value| {
        let r = post(&svc, cmd, body);
        assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    };
    // The settings a screen was last sent: its rotation and its logo's name.
    let sent = |screen: &str| -> Option<(u16, String)> {
        let g = shared.lock_ok();
        let last = g.sent.get(screen)?.iter().rev().find_map(|m| match m {
            ToChild::Settings { settings } => Some(settings.clone()),
            _ => None,
        })?;
        let logo = Path::new(&last.fallback.logo).file_name();
        let logo = logo.map(|n| n.to_string_lossy().into_owned());
        Some((last.view.rotation, logo.unwrap_or_default()))
    };
    let fallback = json!({"screen": "DP-1", "fallback": {"show": "logo", "logo": "church.jpg"}});
    set("settings", fallback);
    set(
        "feed",
        json!({"screen": "DP-1", "source": "BOOTH (Program)"}),
    );
    svc.tend();
    assert_eq!(sent("DP-1"), Some((0, "church.jpg".into())));
    // The share stops answering.
    let hangs = Arc::new(AtomicBool::new(true));
    let looks = Arc::new(AtomicU64::new(0));
    let (h, n) = (hangs.clone(), looks.clone());
    *svc.files.on_look.lock_ok() = Some(Arc::new(move || {
        n.fetch_add(1, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(120);
        while h.load(Ordering::Relaxed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }));
    svc.files.wait_ms.store(100, Ordering::Relaxed);
    let begun = Instant::now();
    set("settings", json!({"screen": "DP-1", "rotation": 90}));
    svc.tend();
    assert_eq!(
        sent("DP-1"),
        Some((90, "church.jpg".into())),
        "its logo stays"
    );
    set(
        "feed",
        json!({"screen": "HDMI-A-1", "source": "BOOTH (Program)"}),
    );
    svc.tend();
    assert_eq!(sent("HDMI-A-1"), Some((0, String::new())), "started");
    for rotation in [180, 270] {
        set("settings", json!({"screen": "DP-1", "rotation": rotation}));
        svc.tend();
        assert_eq!(sent("DP-1"), Some((rotation, "church.jpg".into())));
    }
    assert!(begun.elapsed() < Duration::from_secs(60), "not waited for");
    let asked = || looks.load(Ordering::Relaxed);
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || asked() == 2
    ));
    assert_eq!(svc.files.looks_under_way(), 2, "one a file");
    // It answers again: one file gone meanwhile, the other found.
    std::fs::remove_file(d.join("media/church.jpg")).unwrap();
    hangs.store(false, Ordering::Relaxed);
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(60), || {
            svc.tend();
            sent("DP-1") == Some((270, String::new()))
                && sent("HDMI-A-1") == Some((0, "logo.jpg".into()))
        }),
        "{:?} {:?}",
        sent("DP-1"),
        sent("HDMI-A-1")
    );
}

/// A damaged `screens.json` (a power cut mid-write) is set aside, not read as no screens
/// and then saved over at the first change: the person's settings kept to put back.
#[test]
fn a_damaged_screens_file_is_set_aside() {
    let d = dir("damaged");
    std::fs::write(d.join(FILE), b"{\"DP-1\": {\"feed\": \"BOOTH").unwrap();
    let (svc, _, _, _) = service(&d);
    svc.tend();
    assert_eq!(svc.state()["screens"][0]["feed"], "");
    let problems = || svc.state()["problems"].clone();
    assert_eq!(problems()[0]["problem"], "settings_lost");
    assert_eq!(problems()[0]["file"], FILE);
    let aside: Vec<String> = std::fs::read_dir(&*d)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("screens.json.bad-"))
        .collect();
    assert_eq!(aside.len(), 1, "set aside");
    assert_eq!(
        std::fs::read(d.join(&aside[0])).unwrap(),
        b"{\"DP-1\": {\"feed\": \"BOOTH"
    );
    // A change saves a new file; the one set aside stays as it was.
    let r = post(
        &svc,
        "feed",
        json!({"screen": "DP-1", "source": "BOOTH (Program)"}),
    );
    assert_eq!(r.status, "200 OK");
    assert!(d.join(FILE).exists() && d.join(&aside[0]).exists());
    assert_eq!(problems(), json!([]), "until the next save");
}

/// The site's tokens: a read-only one reads and is refused changes (in the audit), a
/// display token changes, another engine's is refused; on this machine, open.
#[test]
fn tokens_and_the_audit() {
    let d = dir("tokens");
    let (svc, _, key, site) = service(&d);
    svc.tend();
    let make = |sub: &str, engine: &str, scope: Scope| {
        let c = Claims::new(
            &site,
            sub,
            sub,
            engine,
            "*",
            scope,
            idn_common::epoch::secs(),
            600,
        )
        .unwrap();
        token::sign(&c, &key).unwrap()
    };
    let read = make("alice", "display", Scope::Read);
    let control = make("bob", "display", Scope::Control);
    let desk = make("bob", "desk", Scope::Control);
    let lan = |method: &str, path: &str, tok: Option<&str>, b: Value| {
        let mut r = request(method, path, "", tok, b);
        r.peer = "10.0.0.9".parse().unwrap();
        r.tls = true;
        svc.handle_lan(r)
    };
    let feed = json!({"screen": "DP-1", "source": "BOOTH (Program)"});
    // No token on the network: not logged in (401).
    assert!(
        lan("GET", "/api/v1/state", None, Value::Null)
            .status
            .starts_with("401")
    );
    let r = lan("GET", "/api/v1/state", Some(&read), Value::Null);
    assert_eq!(r.status, "200 OK");
    let r = lan("POST", "/api/v1/feed", Some(&read), feed.clone());
    assert!(r.status.starts_with("403"), "{}", r.status);
    assert_eq!(svc.state()["screens"][0]["feed"], "");
    let r = lan("POST", "/api/v1/feed", Some(&desk), feed.clone());
    assert!(r.status.starts_with("401"), "{}", r.status);
    let r = lan("POST", "/api/v1/feed", Some(&control), feed.clone());
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(svc.state()["screens"][0]["feed"], "BOOTH (Program)");
    // This machine: open, written as local.
    let r = post(&svc, "identify", json!({"screen": "all", "seconds": 2}));
    assert_eq!(r.status, "200 OK");
    // Without the change header (a cross-site form): refused.
    let mut r = request("POST", "/api/v1/feed", "", None, feed.clone());
    r.headers.remove("x-idn-display");
    assert!(svc.handle(r).status.starts_with("403"));
    svc.audit.flush();
    let log = svc.audit.newest(10);
    assert!(
        log.iter()
            .any(|l| l["user"] == "alice" && l["ok"] == false && l["action"] == "feed"),
        "{log:?}"
    );
    assert!(log.iter().any(|l| l["user"] == "bob"
        && l["ok"] == true
        && l["peer"] == "10.0.0.9"
        && l["detail"]["source"] == "BOOTH (Program)"));
    assert!(
        log.iter()
            .any(|l| l["user"] == "local" && l["action"] == "identify")
    );
    let r = svc.handle(request("GET", "/api/v1/audit", "n=5", None, Value::Null));
    assert_eq!(r.status, "200 OK");
    let r = svc.handle(request("GET", "/api/v1/schema", "", None, Value::Null));
    assert!(String::from_utf8_lossy(&r.body).contains("reconnect_cap"));
}

/// The thumbnail: what the screen's process draws, as a JPEG; none for a screen with no
/// feed.
#[test]
fn the_thumbnail_is_a_jpeg() {
    let d = dir("thumb");
    let (svc, _, _, _) = service(&d);
    svc.tend();
    let r = svc.handle(request(
        "GET",
        "/api/v1/thumbnail",
        "screen=1",
        None,
        Value::Null,
    ));
    assert!(r.status.starts_with("404"), "no feed: {}", r.status);
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    svc.tend();
    svc.tend();
    // The service's own thread answers while this waits.
    let tender = svc.start();
    let r = svc.handle(request(
        "GET",
        "/api/v1/thumbnail",
        "screen=DP-1&width=320",
        None,
        Value::Null,
    ));
    svc.stop();
    let _ = tender.join();
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.ctype, "image/jpeg");
    assert_eq!(&r.body[..2], &[0xff, 0xd8]);
    assert_eq!(&r.body[r.body.len() - 2..], &[0xff, 0xd9]);
    // When it was taken, and how long ago.
    let ms = |name: &str| {
        let h = r.headers.iter().find(|(k, _)| k == name);
        h.and_then(|(_, v)| v.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("no {name}: {:?}", r.headers))
    };
    let now = idn_common::epoch::now().as_millis() as u64;
    assert!(now.abs_diff(ms("X-IDN-Taken-Ms")) < 60_000);
    assert!(ms("X-IDN-Age-Ms") < 60_000);
}

/// Thumbnails are limited per screen: one out at a time and one a second; an asker over
/// that gets the last one, or "busy" with none yet, and the screen isn't asked (
/// a loop of askers kept the screen's drawing thread on readbacks).
#[test]
fn thumbnails_are_limited_per_screen() {
    let d = dir("thumb-limit");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    svc.tend();
    svc.tend();
    let asked = |shared: &Arc<Mutex<Shared>>| {
        shared.lock_ok().sent["DP-1"]
            .iter()
            .filter(|m| matches!(m, ToChild::Thumbnail { .. }))
            .count()
    };
    // One out, not yet answered: a second asker is told busy at once.
    let first = {
        let svc = svc.clone();
        std::thread::spawn(move || svc.thumbnail(&ScreenRef::Name("DP-1".into()), 320))
    };
    let t0 = Instant::now();
    while asked(&shared) == 0 {
        assert!(t0.elapsed() < Duration::from_secs(5), "never asked");
        std::thread::sleep(Duration::from_millis(5));
    }
    let busy = svc.thumbnail(&ScreenRef::Name("DP-1".into()), 320);
    assert_eq!(busy, Err(THUMBNAIL_BUSY.to_owned()));
    let r = svc.handle(request(
        "GET",
        "/api/v1/thumbnail",
        "screen=DP-1",
        None,
        Value::Null,
    ));
    assert!(r.status.starts_with("503"), "{}", r.status);
    assert_eq!(asked(&shared), 1);
    // Answered: the first asker has it; one asked again within the second gets the same.
    svc.tend();
    let jpeg = first.join().unwrap().unwrap();
    assert_eq!(&jpeg.jpeg[..2], &[0xff, 0xd8]);
    // (With the time it was taken at, not the time it was asked for.)
    let again = svc.thumbnail(&ScreenRef::Name("DP-1".into()), 320);
    assert_eq!(again, Ok(jpeg));
    assert_eq!(asked(&shared), 1);
}

/// The screen's status as it moves: playing, lost (reconnecting, attempt by attempt),
/// the fallback, recovered; a new picture size; each a typed event, and the state.
#[test]
fn status_changes_make_typed_events() {
    let d = dir("events");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    svc.tend();
    let seq0 = svc.event_seq();
    // The Site Manager's log (§N.41): the failures, each once.
    let logged = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let l = logged.clone();
        svc.log.set_sink(move |x| l.lock_ok().push(x.event.clone()));
    }
    let say = |st: Status| {
        shared
            .lock_ok()
            .say
            .entry("DP-1".into())
            .or_default()
            .push(FromChild::Status { status: st });
        svc.tend();
    };
    let playing = |w, h| Status {
        state: State::Playing,
        showing: Showing::Feed,
        stats: Stats {
            source_size: Some([w, h]),
            frame_rate: Some(30.0),
            ..Default::default()
        },
        ..Default::default()
    };
    say(playing(1920, 1080));
    let lost = |attempts| Status {
        state: State::Lost,
        showing: Showing::Last,
        reason: "the source went away".into(),
        attempts,
        ..playing(1920, 1080)
    };
    let v0 = svc.version();
    say(lost(0));
    assert!(svc.version() > v0, "the state moved");
    say(lost(1));
    say(lost(2));
    // A problem in the state while lost (§N.41).
    let p = &svc.state()["problems"][0];
    assert_eq!(
        (p["problem"].as_str(), p["screen"].as_str()),
        (Some("lost"), Some("DP-1"))
    );
    assert_eq!(p["attempts"], 2);
    say(Status {
        state: State::Fallback,
        showing: Showing::Logo,
        for_s: 4.0,
        ..lost(3)
    });
    say(Status {
        for_s: 9.0,
        ..playing(1920, 1080)
    });
    say(playing(1280, 720));
    // Decoder trouble: pictures failing to decode, decoding off the GPU.
    let decoding = |decode: &str, errors| Status {
        stats: Stats {
            decode: decode.into(),
            decode_errors: errors,
            ..playing(1280, 720).stats
        },
        ..playing(1280, 720)
    };
    say(decoding("gpu", 0));
    say(decoding("gpu", 4));
    say(decoding("cpu", 4));
    let (evs, _) = svc.events_since(seq0);
    let names: Vec<&str> = evs.iter().filter_map(|e| e["event"].as_str()).collect();
    assert_eq!(
        names,
        [
            "playing",
            "lost",
            "reconnecting",
            "reconnecting",
            "fallback",
            "reconnecting",
            "recovered",
            "format",
            "decoder_trouble",
            "decoder_trouble"
        ],
        "{evs:?}"
    );
    assert!(
        evs.iter()
            .all(|e| e["screen"] == "DP-1" && e["type"] == "event")
    );
    let fb = evs.iter().find(|e| e["event"] == "fallback").unwrap();
    assert_eq!(fb["show"], "logo");
    let rc: Vec<u64> = evs
        .iter()
        .filter(|e| e["event"] == "reconnecting")
        .filter_map(|e| e["attempt"].as_u64())
        .collect();
    assert_eq!(rc, [1, 2, 3]);
    let fm = evs.iter().find(|e| e["event"] == "format").unwrap();
    assert_eq!(fm["to"]["size"], json!([1280, 720]));
    assert!(
        evs.iter()
            .all(|e| e["level"].is_string() && e["text"].is_string())
    );
    assert_eq!(*logged.lock_ok(), ["lost", "fallback", "recovered"]);
    assert!(svc.state()["problems"].as_array().unwrap().is_empty());
    // A feed of another site: `other_site` beside `lost`.
    say(Status {
        reason: "BOOTH (Program) is enrolled with another site authority".into(),
        ..lost(0)
    });
    let (evs, _) = svc.events_since(seq0);
    let n = evs.len();
    assert_eq!(evs[n - 2]["event"], "lost");
    assert_eq!(evs[n - 2]["cause"], "other_site");
    assert_eq!(evs[n - 1]["event"], "other_site");
    say(playing(1280, 720));
    let st = svc.state();
    assert_eq!(st["screens"][0]["status"]["state"], "playing");
    assert_eq!(st["screens"][0]["stats"]["source_size"], json!([1280, 720]));
    // A routing source followed (§1.8).
    say(Status {
        routed_to: Some("CAM-2 (Camera)".into()),
        ..playing(1280, 720)
    });
    let (evs, _) = svc.events_since(seq0);
    assert_eq!(evs.last().unwrap()["event"], "routed");
    assert_eq!(svc.state()["screens"][0]["routed_to"], "CAM-2 (Camera)");
}

/// Identify: on a screen with no feed its process runs for the time asked, then stops.
#[test]
fn identify_shows_on_screens_without_a_feed_for_a_while() {
    let d = dir("identify");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    let r = post(
        &svc,
        "identify",
        json!({"screen": "HDMI-A-1", "seconds": 0.5}),
    );
    assert_eq!(r.status, "200 OK");
    svc.tend();
    svc.tend();
    {
        let g = shared.lock_ok();
        assert_eq!(g.started.get("HDMI-A-1"), Some(&1));
        let Some(ToChild::Identify { lines, .. }) = g.sent["HDMI-A-1"]
            .iter()
            .find(|m| matches!(m, ToChild::Identify { .. }))
        else {
            panic!("{:?}", g.sent)
        };
        assert_eq!(lines[..2], ["2".to_owned(), "HDMI-A-1".to_owned()]);
    }
    assert_eq!(svc.state()["screens"][1]["identify"], true);
    std::thread::sleep(Duration::from_millis(600));
    svc.tend();
    let st = svc.state();
    assert_eq!(st["screens"][1]["identify"], false);
    assert_eq!(st["screens"][1]["running"], false);
    assert!(
        post(&svc, "identify", json!({"screen": 1, "seconds": 0}))
            .status
            .starts_with("400")
    );
}

/// The artboard's display items (§D.8.7): a label (on identify, with the machine), who set
/// the feed, a mode from the screen's list, idle on the fallback, the test pattern for a
/// while, restart, the network API turned off, the size and drop problems.
#[test]
fn labels_modes_idle_test_pattern_restart_and_lan() {
    let d = dir("artboard");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    // A label, shown on identify above the screen's own name, and the machine's line.
    assert_eq!(
        post(&svc, "label", json!({"screen": 1, "label": "Stage left"})).status,
        "200 OK"
    );
    assert!(
        post(&svc, "label", json!({"screen": 1, "label": "x".repeat(61)}))
            .status
            .starts_with("400")
    );
    post(&svc, "identify", json!({"screen": 1, "seconds": 2}));
    svc.tend();
    svc.tend();
    {
        let g = shared.lock_ok();
        let Some(ToChild::Identify { lines, .. }) = g.sent["DP-1"]
            .iter()
            .find(|m| matches!(m, ToChild::Identify { .. }))
        else {
            panic!("{:?}", g.sent)
        };
        assert_eq!(
            lines[..3],
            ["1".to_owned(), "Stage left".into(), "DP-1".into()]
        );
        assert!(lines[3].starts_with(&idn_open_protocol::discovery::hostname()));
    }
    // A wall's tile: its place and the wall's group too (who mounts it sees where).
    assert_eq!(
        post(
            &svc,
            "settings",
            json!({"screen": 1, "wall": {"rows": 2, "cols": 3, "row": 0, "col": 1, "group": "front"}})
        )
        .status,
        "200 OK"
    );
    shared.lock_ok().sent.clear();
    post(&svc, "identify", json!({"screen": 1, "seconds": 2}));
    svc.tend();
    svc.tend();
    {
        let g = shared.lock_ok();
        let Some(ToChild::Identify { lines, .. }) = g.sent["DP-1"]
            .iter()
            .find(|m| matches!(m, ToChild::Identify { .. }))
        else {
            panic!("{:?}", g.sent)
        };
        assert!(
            lines.contains(&"Wall R1 C2 of 2×3 · front".to_owned()),
            "{lines:?}"
        );
    }
    post(&svc, "settings", json!({"screen": 1, "wall": null}));
    // Who set the feed: this machine's API is `local`.
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    let st = svc.state();
    assert_eq!(st["screens"][0]["label"], "Stage left");
    assert_eq!(st["screens"][0]["feed_by"], "local");
    assert!(st["screens"][0]["feed_at"].as_u64().unwrap() > 0);
    assert_eq!(st["screens"][0]["modes"][1]["width"], 1280);
    // A mode the screen offers, and one it doesn't.
    assert_eq!(
        post(
            &svc,
            "settings",
            json!({"screen": 1, "mode": {"width": 1280, "height": 720, "refresh_hz": 60}})
        )
        .status,
        "200 OK"
    );
    assert!(
        post(
            &svc,
            "settings",
            json!({"screen": 1, "mode": {"width": 1024, "height": 768}})
        )
        .status
        .starts_with("400")
    );
    assert_eq!(svc.state()["screens"][0]["settings"]["mode"]["width"], 1280);
    post(&svc, "settings", json!({"screen": 1, "mode": null}));
    assert!(svc.state()["screens"][0]["settings"]["mode"].is_null());
    // Idle on the fallback: the screen with no feed runs (its logo), not the desktop.
    post(&svc, "settings", json!({"screen": 2, "idle": "fallback"}));
    svc.tend();
    assert_eq!(shared.lock_ok().started.get("HDMI-A-1"), Some(&1));
    // The test pattern for a second, sent to the screen and taken off after.
    post(
        &svc,
        "test_pattern",
        json!({"screen": 2, "on": true, "seconds": 1}),
    );
    svc.tend();
    assert_eq!(svc.state()["screens"][1]["test_pattern"], true);
    std::thread::sleep(Duration::from_millis(1100));
    svc.tend();
    assert_eq!(svc.state()["screens"][1]["test_pattern"], false);
    {
        let g = shared.lock_ok();
        let tests: Vec<bool> = g.sent["HDMI-A-1"]
            .iter()
            .filter_map(|m| match m {
                ToChild::TestPattern { on } => Some(*on),
                _ => None,
            })
            .collect();
        assert_eq!(tests, [true, false]);
    }
    // Restart: the process started again, told its feed again.
    let started = shared.lock_ok().started.get("DP-1").copied();
    let seq0 = svc.event_seq();
    assert_eq!(post(&svc, "restart", json!({"screen": 1})).status, "200 OK");
    svc.tend();
    assert_eq!(
        shared.lock_ok().started.get("DP-1").copied(),
        started.map(|n| n + 1)
    );
    assert!(
        svc.events_since(seq0)
            .0
            .iter()
            .any(|e| e["event"] == "restarted")
    );
    // The network API off: refused there, kept, on again from here.
    assert_eq!(svc.state()["lan"]["on"], true);
    post(&svc, "lan", json!({"on": false}));
    let mut r = request("GET", "/api/v1/state", "", None, Value::Null);
    r.peer = "192.0.2.9".parse().unwrap();
    assert!(svc.handle_lan(r).status.starts_with("503"));
    assert!(d.join(SERVICE_FILE).exists());
    post(&svc, "lan", json!({"on": true}));
    assert!(!svc.lan_off());
}

#[test]
fn a_smaller_screen_and_dropped_pictures_are_problems() {
    let s = json!({"id": "DP-1", "width": 1280, "height": 720,
        "status": {"state": "playing"}, "settings": {"rotation": 0},
        "stats": {"source_size": [1920, 1080], "screen_size": [1280, 720]},
        "dropped_last_min": 75});
    let p = size_and_drop_problems(&s);
    let kinds: Vec<&str> = p.iter().filter_map(|x| x["problem"].as_str()).collect();
    assert_eq!(kinds, ["screen_smaller", "dropping"]);
    // A wall's screen shows a part: no problem; a screen as big: none.
    let mut w = s.clone();
    w["settings"]["wall"] = json!({"rows": 2, "cols": 2, "row": 0, "col": 0});
    w["dropped_last_min"] = json!(0);
    assert!(size_and_drop_problems(&w).is_empty());
    let mut big = s.clone();
    big["stats"]["screen_size"] = json!([1920, 1080]);
    big["dropped_last_min"] = json!(3);
    assert!(size_and_drop_problems(&big).is_empty());
}

/// A screen whose sound card isn't open is silent: a problem saying which card and why,
/// gone once the card is open.
#[test]
fn a_sound_card_that_isnt_open_is_a_problem() {
    let with = |card: Value| {
        size_and_drop_problems(&json!({"id": "DP-1", "status": {"state": "playing"},
            "stats": {"sound_card": card}}))
    };
    for state in ["missing", "lost"] {
        let p = with(json!({"device": "HDMI", "state": state, "error": "no such device"}));
        assert_eq!(p.len(), 1, "{state}");
        assert_eq!(p[0]["problem"], "card_lost");
        assert_eq!(p[0]["device"], "HDMI");
        assert_eq!(p[0]["error"], "no such device");
    }
    assert!(with(json!({"device": "HDMI", "state": "open"})).is_empty());
    // No sound card set: nothing to say.
    assert!(with(Value::Null).is_empty());
}

/// Sound that has been far from its pictures for a while is a problem that says how far and
/// which way; how far it is by itself is only a figure.
#[test]
fn sound_far_from_its_pictures_is_a_problem() {
    let with = |off_ms: f64, apart: bool| {
        let ns = (off_ms * 1e6) as i64;
        let sound = idn_display_proto::proto::SoundStats::of(1_058_000_000, None, 0)
            .beside_pictures(Some((ns, apart)));
        size_and_drop_problems(&json!({"id": "DP-1", "status": {"state": "playing"},
            "stats": {"sound": sound}}))
    };
    let p = with(1_023.6, true);
    assert_eq!((p.len(), &p[0]["problem"]), (1, &json!("sound_apart")));
    assert_eq!(
        (&p[0]["screen"], &p[0]["off_ms"], &p[0]["way"]),
        (&json!("DP-1"), &json!(1_024.0), &json!("after"))
    );
    assert_eq!(
        p[0]["text"],
        "DP-1: its sound is heard 1024 ms after its pictures"
    );
    assert_eq!(with(-300.0, true)[0]["way"], "before");
    assert!(with(1_023.6, false).is_empty());
}

/// Sound that arrives and is not heard is a problem of its own, whatever its delay says, and
/// gone once it is heard.
#[test]
fn sound_that_arrives_and_is_not_heard_is_a_problem() {
    let with = |not_heard: bool| {
        let sound = idn_display_proto::proto::SoundStats::of(35_600_000, None, 240_000)
            .beside_pictures(Some((0, false)))
            .unheard(not_heard);
        size_and_drop_problems(&json!({"id": "DP-1", "feed": "BOOTH (Clip)",
            "status": {"state": "playing"}, "stats": {"sound": sound}}))
    };
    let p = with(true);
    assert_eq!((p.len(), &p[0]["problem"]), (1, &json!("sound_not_heard")));
    assert_eq!(
        (&p[0]["screen"], &p[0]["source"], &p[0]["missing_samples"]),
        (&json!("DP-1"), &json!("BOOTH (Clip)"), &json!(240_000))
    );
    assert_eq!(p[0]["latency_ms"], json!(36));
    assert!(with(false).is_empty());
}

/// A wall's source whose site clock is wrong is a problem that names it, and an event when
/// that begins and when it is over; a feed that is lost says nothing of its clock.
#[test]
fn a_source_whose_clock_is_wrong_is_a_problem_and_an_event() {
    let status = |state, off: Option<f64>| Status {
        state,
        stats: Stats {
            sync: Some(idn_display_proto::proto::SyncStats {
                source_clock_off_ms: off,
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let problems = |off| {
        size_and_drop_problems(&json!({"id": "DP-1", "feed": "BOOTH (Program)",
            "status": {"state": "playing"},
            "stats": serde_json::to_value(status(State::Playing, off).stats).unwrap()}))
    };
    let p = problems(Some(1_000.0));
    assert_eq!(p.len(), 1);
    assert_eq!(p[0]["problem"], "source_clock_wrong");
    assert_eq!(
        (
            &p[0]["screen"],
            &p[0]["source"],
            &p[0]["off_ms"],
            &p[0]["way"]
        ),
        (
            &json!("DP-1"),
            &json!("BOOTH (Program)"),
            &json!(1_000.0),
            &json!("behind")
        )
    );
    assert_eq!(problems(Some(-300.0))[0]["way"], "ahead");
    // Set right, and watched until it is believed: told as that.
    assert!(p[0].get("looks_right").is_none());
    let watched = size_and_drop_problems(&json!({"id": "DP-1", "feed": "BOOTH (Program)",
        "status": {"state": "playing"},
        "stats": {"sync": {"source_clock_off_ms": 0.0, "source_clock_looks_right": true}}}));
    assert_eq!(watched[0]["problem"], "source_clock_wrong");
    assert_eq!(watched[0]["looks_right"], true);
    assert_eq!(
        watched[0]["text"],
        "DP-1: BOOTH (Program): its clock looks right again; it is watched for a while before \
         it is believed, and shown by its clock as measured until then"
    );
    assert!(problems(None).is_empty());
    let events = |was: &Status, now: &Status| transitions(was, now, "BOOTH (Program)");
    let (right, wrong) = (
        status(State::Playing, None),
        status(State::Playing, Some(1_000.0)),
    );
    let e = events(&right, &wrong);
    assert_eq!((e.len(), e[0].0), (1, "source_clock_wrong"));
    assert_eq!(e[0].1["off_ms"], 1_000.0);
    assert!(events(&wrong, &wrong).is_empty(), "said once");
    let e = events(&wrong, &right);
    assert_eq!((e.len(), e[0].0), (1, "source_clock_wrong"));
    assert_eq!(e[0].1["over"], true);
    let lost = events(&wrong, &status(State::Lost, None));
    assert!(lost.iter().all(|(e, _)| *e != "source_clock_wrong"));
}

/// A screen that comes in step with the site clock says so once, and once with why when it
/// falls out of it; not when its feed is taken away.
#[test]
fn a_screens_lock_to_the_site_clock_is_told() {
    use idn_display_proto::proto::{GenlockState, GenlockStats};
    let status = |state, reason: &str| Status {
        state: State::Playing,
        stats: Stats {
            genlock: Some(GenlockStats {
                state,
                locked: state == GenlockState::Locked,
                reason: reason.into(),
                hz: 59.94,
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let pulling = status(GenlockState::Pulling, "on its way");
    let locked = status(GenlockState::Locked, "");
    let holding = status(GenlockState::Holding, "the site clock is gone");
    let e = transitions(&pulling, &locked, "BOOTH (Program)");
    assert_eq!((e.len(), e[0].0), (1, "refresh_locked"));
    assert_eq!(e[0].1["hz"], 59.94);
    assert!(transitions(&locked, &locked, "BOOTH (Program)").is_empty());
    let e = transitions(&locked, &holding, "BOOTH (Program)");
    assert_eq!((e.len(), e[0].0), (1, "refresh_unlocked"));
    assert_eq!(e[0].1["state"], "holding");
    assert_eq!(e[0].1["reason"], "the site clock is gone");
    assert!(transitions(&locked, &holding, "").is_empty());
    assert!(transitions(&holding, &pulling, "BOOTH (Program)").is_empty());
}

/// A screen whose process keeps stopping before its window is up waits 3 s, then twice as
/// long each time up to a minute, and 3 s again once one came up; with no screens listed,
/// the listing waits 10 s, then twice as long each time up to 30 s, and 10 s again once
/// screens are there or a command asks for a listing soon.
#[test]
fn failing_screens_and_empty_listings_wait_longer_each_time() {
    let mut g = Inner::default();
    let now = Instant::now();
    let waits: Vec<u64> = (0..7)
        .map(|_| {
            g.failed_now("HDMI-1", "it stopped".into(), now);
            g.restart_wait("HDMI-1").as_secs()
        })
        .collect();
    assert_eq!(waits, [3, 6, 12, 24, 48, 60, 60]);
    assert_eq!(g.restart_wait("HDMI-2"), RESTART_AFTER);
    g.came_up("HDMI-1");
    assert_eq!(g.restart_wait("HDMI-1"), RESTART_AFTER);
    assert!(!g.failed.contains_key("HDMI-1"));
    assert_eq!(g.list_wait(), LIST_EVERY);
    let waits: Vec<u64> = (0..6)
        .map(|_| {
            g.listed(false);
            g.list_wait().as_secs()
        })
        .collect();
    assert_eq!(waits, [10, 20, 30, 30, 30, 30]);
    g.listed(true);
    assert_eq!(g.list_wait(), LIST_EVERY);
    g.listed(false);
    g.listed(false);
    g.listed_at = Some(Instant::now());
    g.list_soon();
    assert_eq!(g.list_wait(), LIST_EVERY);
    assert!(g.listed_at.is_none());
}

/// A screen whose process stopped waits before it is started again; a change to its
/// settings or feed starts it at the next look instead.
#[test]
fn a_setting_change_ends_the_restart_wait() {
    let d = dir("restart-wait");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Program)"}),
    );
    svc.tend();
    assert_eq!(shared.lock_ok().started.get("DP-1"), Some(&1));
    shared
        .lock_ok()
        .end
        .insert("DP-1".into(), "it stopped".into());
    svc.tend();
    svc.tend();
    // (Within its wait: not started again yet.)
    assert_eq!(shared.lock_ok().started.get("DP-1"), Some(&1));
    let r = post(&svc, "settings", json!({"screen": 1, "rotation": 90}));
    assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
    svc.tend();
    assert_eq!(shared.lock_ok().started.get("DP-1"), Some(&2));
    shared
        .lock_ok()
        .end
        .insert("DP-1".into(), "it stopped".into());
    svc.tend();
    post(
        &svc,
        "feed",
        json!({"screen": 1, "source": "BOOTH (Preview)"}),
    );
    svc.tend();
    assert_eq!(shared.lock_ok().started.get("DP-1"), Some(&3));
}

/// The TVs are asked 2 s after a `tv` command, however long before it they were last
/// asked; a command in between has an ask of its own.
#[test]
fn a_tv_is_asked_two_seconds_after_its_command() {
    let (mut soon, t) = (tv::TvSoon::default(), Instant::now());
    let at = |ms: u64| t + Duration::from_millis(ms);
    assert!(!soon.due(at(0)), "no command");
    soon.command(at(0));
    assert!(!soon.due(at(250)), "the TV still says what it was");
    assert!(!soon.due(at(1_999)));
    assert!(soon.due(at(2_000)));
    assert!(!soon.due(at(2_250)), "once");
    // The volume pressed again and again: asked meanwhile, and after the last.
    for ms in [10_000, 11_000, 12_000] {
        soon.command(at(ms));
    }
    assert!(soon.due(at(12_000)));
    assert!(!soon.due(at(13_999)));
    assert!(soon.due(at(14_000)));
    assert!(!soon.due(at(20_000)));
}

#[test]
fn tvs_over_hdmi_cec() {
    let d = dir("tv");
    let (svc, shared, _, _) = service(&d);
    svc.tend();
    // No HDMI-CEC on the machine: no TV in the state, and the command says why.
    svc.poll_tv();
    assert!(svc.state()["screens"][0].get("tv").is_none());
    let r = post(&svc, "tv", json!({"screen": 1, "power": "on"}));
    assert!(r.status.starts_with("400"), "{}", r.status);
    assert!(body(&r)["error"].as_str().unwrap().contains("HDMI-CEC"));
    // A TV on the second screen's connector, in standby; none on the first.
    shared.lock_ok().tvs = Some([("HDMI-A-1".to_owned(), Ok(TvPower::Standby))].into());
    let v = svc.version();
    svc.poll_tv();
    assert!(svc.version() > v);
    let st = svc.state();
    assert!(st["screens"][0].get("tv").is_none());
    assert_eq!(st["screens"][1]["tv"], json!({"power": "standby"}));
    // On, to this input: asked with the screen's setting (empty: its own adapter).
    let r = post(
        &svc,
        "tv",
        json!({"screen": "HDMI-A-1", "power": "on", "input": true}),
    );
    assert_eq!(r.status, "200 OK");
    assert_eq!(body(&r)["asked"], "input");
    {
        let g = shared.lock_ok();
        let (at, ask) = g.tv_asked.last().unwrap();
        assert_eq!(
            (at.screen.as_str(), at.cec.as_str(), ask),
            ("HDMI-A-1", "", &Asked::Power(TvAsk::Input))
        );
        assert!(!at.only_screen);
    }
    svc.poll_tv();
    assert_eq!(svc.state()["screens"][1]["tv"]["power"], "on");
    let (ev, _) = svc.events_since(0);
    let tv = ev.iter().find(|e| e["event"] == "tv").unwrap();
    assert_eq!(
        (tv["power"].as_str(), tv["was"].as_str()),
        (Some("on"), Some("standby"))
    );
    assert_eq!(tv["text"], "HDMI-A-1: the TV is on");
    assert!(
        ev.iter()
            .any(|e| e["event"] == "tv_asked" && e["ask"] == "input")
    );
    // Refused: nothing asked, standby with the input, power off.
    for b in [
        json!({"screen": 2}),
        json!({"screen": 2, "power": "standby", "input": true}),
        json!({"screen": 2, "power": "off"}),
    ] {
        assert!(post(&svc, "tv", b.clone()).status.starts_with("400"), "{b}");
    }
    // A device named; then off: no TV asked, none in the state.
    let r = post(&svc, "settings", json!({"screen": 2, "cec": "/dev/cec1"}));
    assert_eq!(r.status, "200 OK");
    assert_eq!(
        post(&svc, "tv", json!({"screen": 2, "power": "standby"})).status,
        "200 OK"
    );
    assert_eq!(shared.lock_ok().tv_asked.last().unwrap().0.cec, "/dev/cec1");
    assert!(
        post(&svc, "settings", json!({"screen": 2, "cec": "/dev/sda"}))
            .status
            .starts_with("400")
    );
    assert_eq!(
        post(&svc, "settings", json!({"screen": 2, "cec": "off"})).status,
        "200 OK"
    );
    svc.poll_tv();
    assert!(svc.state()["screens"][1].get("tv").is_none());
    let asked = shared.lock_ok().tv_asked.len();
    assert!(
        post(&svc, "tv", json!({"screen": 2, "power": "on"}))
            .status
            .starts_with("400")
    );
    assert_eq!(shared.lock_ok().tv_asked.len(), asked);
    // `auto` is the empty setting; the screen's process never gets it.
    assert_eq!(
        post(&svc, "settings", json!({"screen": 2, "cec": "auto"})).status,
        "200 OK"
    );
    assert!(svc.state()["screens"][1]["settings"].get("cec").is_none());
    post(&svc, "settings", json!({"screen": 2, "cec": "/dev/cec0"}));
    post(
        &svc,
        "feed",
        json!({"screen": 2, "source": "BOOTH (Program)"}),
    );
    svc.tend();
    svc.tend();
    let sent = shared
        .lock_ok()
        .sent
        .get("HDMI-A-1")
        .cloned()
        .unwrap_or_default();
    assert!(
        sent.iter()
            .any(|m| matches!(m, ToChild::Settings { settings } if settings.cec.is_empty()))
    );
    // An adapter that can't be reached: said in the state.
    shared.lock_ok().tvs = Some(
        [(
            "HDMI-A-1".to_owned(),
            Err("/dev/cec0: no such device".to_owned()),
        )]
        .into(),
    );
    svc.poll_tv();
    let tv = &svc.state()["screens"][1]["tv"];
    assert_eq!(
        (tv["power"].clone(), tv["error"].as_str()),
        (Value::Null, Some("/dev/cec0: no such device"))
    );
}

/// The TV's volume and mute: the command's checks, its asks in order, the answer and the
/// event; the state's volume and mute where the TV says them, and their changes as events.
#[test]
fn tv_volume_and_mute_over_hdmi_cec() {
    let d = dir("tv-volume");
    let (svc, shared, _, _) = service(&d);
    // (The TVs asked by this test alone: the service's own asker stopped.)
    svc.stop();
    svc.tend();
    // A TV on the second screen, on, not saying its sound: only its power in the state,
    // and no error.
    shared.lock_ok().tvs = Some([("HDMI-A-1".to_owned(), Ok(TvPower::On))].into());
    svc.poll_tv();
    assert_eq!(svc.state()["screens"][1]["tv"], json!({"power": "on"}));
    let asks = |n: usize| -> Vec<Asked> {
        let g = shared.lock_ok();
        g.tv_asked[g.tv_asked.len() - n..]
            .iter()
            .map(|(_, a)| a.clone())
            .collect()
    };
    // Up three steps: the answer and the event say what was asked; no `asked` without a
    // power or input.
    let r = post(&svc, "tv", json!({"screen": 2, "volume": "up", "steps": 3}));
    assert_eq!(r.status, "200 OK");
    let b = body(&r);
    assert_eq!(
        (&b["screen"], &b["volume"], &b["steps"]),
        (&json!("HDMI-A-1"), &json!("up"), &json!(3))
    );
    assert!(b.get("asked").is_none() && b.get("mute").is_none());
    assert_eq!(asks(1), [Asked::Volume { up: true, steps: 3 }]);
    // Down: one step by default.
    let r = post(&svc, "tv", json!({"screen": "HDMI-A-1", "volume": "down"}));
    assert_eq!(body(&r)["steps"], 1);
    assert_eq!(
        asks(1),
        [Asked::Volume {
            up: false,
            steps: 1
        }]
    );
    let (ev, _) = svc.events_since(0);
    let e = ev.iter().rfind(|e| e["event"] == "tv_asked").unwrap();
    assert_eq!((&e["volume"], &e["steps"]), (&json!("down"), &json!(1)));
    assert!(e.get("ask").is_none());
    assert_eq!(e["text"], "HDMI-A-1: the TV asked its volume down 1 step");
    // Refused, nothing asked: steps out of range, steps without volume, volume or mute
    // with standby, nothing given, a number for the volume.
    let before = shared.lock_ok().tv_asked.len();
    for (b, says) in [
        (json!({"screen": 2, "volume": "up", "steps": 0}), "1 to 20"),
        (json!({"screen": 2, "volume": "up", "steps": 21}), "1 to 20"),
        (json!({"screen": 2, "steps": 2}), "with volume"),
        (
            json!({"screen": 2, "steps": 2, "mute": true}),
            "with volume",
        ),
        (
            json!({"screen": 2, "power": "standby", "volume": "down"}),
            "standby",
        ),
        (
            json!({"screen": 2, "power": "standby", "mute": true}),
            "standby",
        ),
        (json!({"screen": 2, "input": false}), "volume"),
        (json!({"screen": 2, "volume": 30}), "tv"),
    ] {
        let r = post(&svc, "tv", b.clone());
        assert!(r.status.starts_with("400"), "{b}");
        assert!(
            body(&r)["error"].as_str().unwrap().contains(says),
            "{b}: {}",
            body(&r)
        );
    }
    assert_eq!(shared.lock_ok().tv_asked.len(), before);
    // The mute: true, false, "toggle"; a TV that doesn't say whether it is muted takes
    // only the toggle, and the library's words come back as the 400's.
    let r = post(&svc, "tv", json!({"screen": 2, "mute": "toggle"}));
    assert_eq!((r.status, &body(&r)["mute"]), ("200 OK", &json!("toggle")));
    assert_eq!(asks(1), [Asked::Mute(None)]);
    let r = post(&svc, "tv", json!({"screen": 2, "mute": true}));
    assert!(r.status.starts_with("400"));
    assert_eq!(
        body(&r)["error"],
        "HDMI-A-1: this TV doesn't say whether it is muted: only changing it over works on it"
    );
    // One that says its sound: in the state.
    shared.lock_ok().tv_audio.insert(
        "HDMI-A-1".into(),
        TvAudio {
            volume: Some(20),
            muted: false,
        },
    );
    svc.poll_tv();
    assert_eq!(
        svc.state()["screens"][1]["tv"],
        json!({"power": "on", "volume": 20, "muted": false})
    );
    let r = post(&svc, "tv", json!({"screen": 2, "mute": true}));
    assert_eq!(body(&r)["mute"], true);
    assert_eq!(asks(1), [Asked::Mute(Some(true))]);
    post(&svc, "tv", json!({"screen": 2, "mute": false}));
    assert_eq!(asks(1), [Asked::Mute(Some(false))]);
    // All at once: the power and input first, then the volume, then the mute.
    let r = post(
        &svc,
        "tv",
        json!({"screen": 2, "mute": true, "volume": "up", "steps": 10, "input": true, "power": "on"}),
    );
    assert_eq!(r.status, "200 OK");
    let b = body(&r);
    assert_eq!(
        (&b["asked"], &b["volume"], &b["steps"], &b["mute"]),
        (&json!("input"), &json!("up"), &json!(10), &json!(true))
    );
    assert_eq!(
        asks(3),
        [
            Asked::Power(TvAsk::Input),
            Asked::Volume {
                up: true,
                steps: 10
            },
            Asked::Mute(Some(true)),
        ]
    );
    let (ev, _) = svc.events_since(0);
    let e = ev.iter().rfind(|e| e["event"] == "tv_asked").unwrap();
    assert_eq!(e["ask"], "input");
    assert_eq!(
        e["text"],
        "HDMI-A-1: the TV asked on, to this input, then its volume up 10 steps, then to mute"
    );
    // The changes are a `tv` event with the fields that changed.
    let (_, seq) = svc.events_since(0);
    svc.poll_tv();
    assert_eq!(
        svc.state()["screens"][1]["tv"],
        json!({"power": "on", "volume": 30, "muted": true})
    );
    let (ev, _) = svc.events_since(seq);
    let tv: Vec<&Value> = ev.iter().filter(|e| e["event"] == "tv").collect();
    assert_eq!(tv.len(), 1);
    assert_eq!(
        (&tv[0]["volume"], &tv[0]["muted"]),
        (&json!(30), &json!(true))
    );
    assert!(tv[0].get("power").is_none() && tv[0].get("was").is_none());
    assert_eq!(
        tv[0]["text"],
        "HDMI-A-1: the TV's volume is 30, it is muted"
    );
    // The volume alone, then the mute alone.
    let (_, seq) = svc.events_since(0);
    post(
        &svc,
        "tv",
        json!({"screen": 2, "volume": "down", "steps": 5}),
    );
    svc.poll_tv();
    post(&svc, "tv", json!({"screen": 2, "mute": false}));
    svc.poll_tv();
    let (ev, _) = svc.events_since(seq);
    let words: Vec<&str> = ev
        .iter()
        .filter(|e| e["event"] == "tv")
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        words,
        [
            "HDMI-A-1: the TV's volume is 25",
            "HDMI-A-1: the TV is unmuted"
        ]
    );
    // A TV that stops saying its sound: the fields go, no event, no error.
    let (_, seq) = svc.events_since(0);
    shared.lock_ok().tv_audio.clear();
    svc.poll_tv();
    assert_eq!(svc.state()["screens"][1]["tv"], json!({"power": "on"}));
    let (ev, _) = svc.events_since(seq);
    assert!(!ev.iter().any(|e| e["event"] == "tv"));
    // The power and the sound changed together: one event with both.
    shared.lock_ok().tv_audio.insert(
        "HDMI-A-1".into(),
        TvAudio {
            volume: Some(40),
            muted: false,
        },
    );
    svc.poll_tv();
    let (_, seq) = svc.events_since(0);
    {
        let mut g = shared.lock_ok();
        g.tvs = Some([("HDMI-A-1".to_owned(), Ok(TvPower::TurningOff))].into());
        g.tv_audio.get_mut("HDMI-A-1").unwrap().volume = Some(41);
    }
    svc.poll_tv();
    let (ev, _) = svc.events_since(seq);
    let e = ev.iter().find(|e| e["event"] == "tv").unwrap();
    assert_eq!(
        (&e["power"], &e["was"], &e["volume"]),
        (&json!("turning_off"), &json!("on"), &json!(41))
    );
    assert!(e.get("muted").is_none());
    assert_eq!(
        e["text"],
        "HDMI-A-1: the TV is going to standby, its volume is 41"
    );
    // A TV that doesn't answer: its sound isn't asked.
    shared.lock_ok().tvs = Some(
        [(
            "HDMI-A-1".to_owned(),
            Err("the TV didn't answer in time".to_owned()),
        )]
        .into(),
    );
    svc.poll_tv();
    assert_eq!(
        svc.state()["screens"][1]["tv"],
        json!({"power": null, "error": "the TV didn't answer in time"})
    );
}
