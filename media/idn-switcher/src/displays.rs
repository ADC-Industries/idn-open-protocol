//! Screens (spec/extensions/idn-display.md §D.3): an output of the switcher full screen on
//! a display of its machine — a projector, a confidence monitor. The machine's display
//! service (§D.8, `idn-display --service`, run by the IDN Node) drives the screens: the
//! switcher sets each screen's feed to the output and its sound, through the service's
//! API on this machine, so one program owns the screens (with no desktop on Linux, it
//! holds the cards and leases each screen's connector). The virtual camera (`vcam`, a
//! webcam for Zoom, Teams, browsers, §D.5) isn't a screen: its own `idn-display`, kept
//! running by the shared rules (`idn_common::supervisor`).

use idn_common::paths::Helper;
use idn_common::supervisor::{ChildSpec, Keeper};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// One screen and what it shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    /// The screen: its number from 1 or name (as the display service lists them),
    /// `kms:CONNECTOR` for a display with no desktop on Linux (the connector's name), or
    /// `vcam`: the virtual camera (a webcam).
    pub screen: String,
    /// The output's full name (`HOST (Switcher)`), as [`crate::Switcher::outputs`] gives it.
    pub output: String,
    /// Its sound on this sound card (`Some("")`: the default), or none.
    pub audio: Option<String>,
}

impl Screen {
    pub fn to_json(&self) -> Value {
        json!({"screen": self.screen, "output": self.output, "audio": self.audio})
    }

    pub fn from_json(v: &Value) -> Option<Screen> {
        Some(Screen {
            screen: v["screen"].as_str().filter(|s| !s.is_empty())?.to_owned(),
            output: v["output"].as_str().filter(|s| !s.is_empty())?.to_owned(),
            audio: v["audio"].as_str().map(str::to_owned),
        })
    }

    /// The screen as the display service's API names it (`ScreenRef`): its number, or
    /// its name.
    fn service_ref(&self) -> Value {
        let s = self.screen.strip_prefix("kms:").unwrap_or(&self.screen);
        match s.parse::<u64>() {
            Ok(n) if !self.screen.starts_with("kms:") => json!(n),
            _ => json!(s),
        }
    }

    /// The display service's sound setting for it (`device` null: no sound).
    fn service_audio(&self) -> Value {
        let device = self
            .audio
            .as_deref()
            .map(|a| if a.is_empty() { "default" } else { a });
        json!({"device": device, "channels": [0, 1], "volume_db": 0.0, "mute": false})
    }

    fn is_vcam(&self) -> bool {
        self.screen == VCAM
    }
}

/// The virtual camera's screen name.
const VCAM: &str = "vcam";
/// How often the screens are brought in line with the display service (and its state
/// read for the status).
const TEND_EVERY: Duration = Duration::from_secs(2);
/// The longest one call to the display service may take.
const CALL_WAIT: Duration = Duration::from_secs(3);
/// The header a change to the display service carries (§D.8.3).
const DISPLAY_HEADER: &str = idn_web::guard::DISPLAY.header;
/// The display service isn't answering: said in each screen's status.
const NO_SERVICE: &str =
    "the display service isn't running on this machine (the IDN Node runs it: turn on Displays)";

/// Where an output is on this machine, by its full name (`None`: not here now).
pub type Resolve = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The virtual camera's program, and what it was started with.
struct Vcam {
    keeper: Keeper,
    with: (Screen, String),
}

struct Inner {
    exe: Helper,
    resolve: Resolve,
    want: Mutex<Vec<Screen>>,
    /// The screens this switcher gave a feed (by `screen`), and what: cleared when no
    /// longer wanted.
    ours: Mutex<BTreeMap<String, Screen>>,
    /// The display service's state as last read (`Err`: why it couldn't be).
    service: Mutex<Result<Value, String>>,
    /// Each screen's last failed call, by `screen`.
    errors: Mutex<BTreeMap<String, String>>,
    vcam: Mutex<Option<Vcam>>,
    stop: AtomicBool,
    wake: (Mutex<bool>, Condvar),
}

/// The screens, kept showing what they were given; their feeds cleared when dropped.
pub struct Displays {
    inner: Arc<Inner>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// How `idn-display` is started: the program in IDN's programs folder (this program's, or
/// the one a program hosting IDN set), else on the `PATH`; or the host's program that runs
/// it ([`idn_common::paths::helper`]).
pub fn display_exe() -> Helper {
    idn_common::paths::helper("idn-display")
}

/// The display service's API on this machine.
fn service_url(path: &str) -> String {
    format!(
        "http://127.0.0.1:{}/api/v1/{path}",
        idn_common::ports::DISPLAY
    )
}

/// `GET /api/v1/state` of the display service.
fn service_state() -> Result<Value, String> {
    let (code, body) =
        idn_web::httpc::request("GET", &service_url("state"), &[], None, false, CALL_WAIT)
            .map_err(|_| NO_SERVICE.to_owned())?;
    if code != 200 {
        return Err(format!("the display service answered {code}"));
    }
    serde_json::from_slice(&body).map_err(|_| "the display service's state can't be read".into())
}

/// `POST /api/v1/<cmd>` to the display service.
fn service_call(cmd: &str, body: &Value) -> Result<(), String> {
    let headers = [
        (DISPLAY_HEADER.to_owned(), "1".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
    ];
    let (code, answer) = idn_web::httpc::request(
        "POST",
        &service_url(cmd),
        &headers,
        Some(body.to_string().as_bytes()),
        false,
        CALL_WAIT,
    )
    .map_err(|_| NO_SERVICE.to_owned())?;
    if (200..300).contains(&code) {
        return Ok(());
    }
    let why = serde_json::from_slice::<Value>(&answer)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("answered {code}"));
    Err(format!("the display service: {why}"))
}

/// The screens listed now in the display service's `state`, as [`Displays::list`] gives
/// them. The service puts a listed screen's number, size, place and modes beside its `id`;
/// one saved but not there now has none of them.
fn listed(state: &Value) -> Vec<Value> {
    state["screens"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| x["number"].is_u64())
        .map(|x| {
            json!({
                "screen": x["number"], "name": x["id"],
                "width": x["width"], "height": x["height"],
                "refresh_mhz": (x["refresh_hz"].as_f64().unwrap_or(0.0) * 1000.0).round(),
                "x": x["x"], "y": x["y"], "modes": x["modes"],
            })
        })
        .collect()
}

/// The display service's screen for `s`, in its state.
fn service_screen<'a>(state: &'a Value, s: &Screen) -> Option<&'a Value> {
    let list = state["screens"].as_array()?;
    match s.service_ref() {
        Value::Number(n) => list
            .iter()
            .find(|x| x["number"].is_u64() && x["number"].as_u64() == n.as_u64()),
        r => list.iter().find(|x| x["id"] == r),
    }
}

impl Displays {
    /// Starts looking after the screens; `resolve` finds an output's address (for the
    /// virtual camera, and to say an output isn't here).
    pub fn start(exe: Helper, resolve: Resolve) -> Displays {
        let inner = Arc::new(Inner {
            exe,
            resolve,
            want: Mutex::new(Vec::new()),
            ours: Mutex::new(BTreeMap::new()),
            service: Mutex::new(Err(NO_SERVICE.to_owned())),
            errors: Mutex::new(BTreeMap::new()),
            vcam: Mutex::new(None),
            stop: AtomicBool::new(false),
            wake: (Mutex::new(false), Condvar::new()),
        });
        let thread = {
            let inner = inner.clone();
            std::thread::Builder::new()
                .name("idn-switcher-screens".into())
                .spawn(move || {
                    while !inner.stop.load(Ordering::Relaxed) {
                        tend(&inner);
                        let (m, cv) = &inner.wake;
                        let g = m.lock_ok();
                        let (mut g, _) = cv
                            .wait_timeout_while(g, TEND_EVERY, |woken| !*woken)
                            .unwrap_or_else(|e| e.into_inner());
                        *g = false;
                    }
                })
                .expect("a thread")
        };
        Displays {
            inner,
            thread: Some(thread),
        }
    }

    /// What the screens show from now on (one entry a screen; screens not named go back
    /// to what the display service shows with no feed).
    pub fn set(&self, mut screens: Vec<Screen>) {
        let mut seen = std::collections::BTreeSet::new();
        screens.retain(|s| seen.insert(s.screen.clone()));
        *self.inner.want.lock_ok() = screens;
        self.inner.errors.lock_ok().clear();
        let (m, cv) = &self.inner.wake;
        *m.lock_ok() = true;
        cv.notify_all();
    }

    pub fn screens(&self) -> Vec<Screen> {
        self.inner.want.lock_ok().clone()
    }

    /// Each screen given an output: whether it shows now, and what went wrong.
    pub fn status(&self) -> Value {
        let service = self.inner.service.lock_ok().clone();
        let errors = self.inner.errors.lock_ok().clone();
        let vcam_up = self.inner.vcam.lock_ok().as_ref().map(|v| v.keeper.state());
        Value::Array(
            self.inner
                .want
                .lock_ok()
                .iter()
                .map(|s| {
                    let here = (self.inner.resolve)(&s.output).is_some();
                    let (running, why) = if s.is_vcam() {
                        match &vcam_up {
                            Some(st) => (st.up, (!st.up).then(|| st.line.clone())),
                            None => (false, None),
                        }
                    } else {
                        match &service {
                            Err(e) => (false, Some(e.clone())),
                            Ok(state) => match service_screen(state, s) {
                                None => (false, Some("no such screen on this machine".to_owned())),
                                Some(x) => {
                                    let running = x["running"].as_bool().unwrap_or(false);
                                    let why = [&x["error"], &x["status"]["reason"]]
                                        .into_iter()
                                        .filter_map(|v| v.as_str())
                                        .find(|e| !e.is_empty())
                                        .map(str::to_owned);
                                    (running, why.filter(|_| !running))
                                }
                            },
                        }
                    };
                    let error = errors
                        .get(&s.screen)
                        .cloned()
                        .or_else(|| (!here).then(|| "the output isn't here now".to_owned()))
                        .or(why)
                        .unwrap_or_default();
                    json!({
                        "screen": s.screen, "output": s.output, "audio": s.audio,
                        "running": running,
                        "error": error,
                    })
                })
                .collect(),
        )
    }

    /// The machine's screens as the display service lists them (as `idn-display
    /// --list-screens` gives them: `{"screens": [{"screen", "name", "width", "height",
    /// "refresh_mhz", "x", "y", "modes"}]}`), and the virtual camera.
    pub fn list(&self) -> Result<Value, String> {
        let state = service_state()?;
        Ok(json!({"screens": listed(&state), "vcam": VCAM}))
    }
}

/// Whether the display service has anything to do for this switcher: a screen to show, or one
/// it still shows (`ours`) to clear. (The virtual camera isn't its.)
fn needs_service(want: &[Screen], ours: &BTreeMap<String, Screen>) -> bool {
    !ours.is_empty() || want.iter().any(|s| !s.is_vcam())
}

/// Brings the screens in line with what is wanted: the display service's feeds and sound,
/// the virtual camera's program.
fn tend(inner: &Inner) {
    let want = inner.want.lock_ok().clone();
    tend_vcam(inner, want.iter().find(|s| s.is_vcam()));
    if !needs_service(&want, &inner.ours.lock_ok()) {
        // Nothing to show or to clear, as at the start: the service isn't asked (it was,
        // every 2 s on every machine).
        inner.errors.lock_ok().clear();
        *inner.service.lock_ok() = Err(NO_SERVICE.to_owned());
        return;
    }
    let state = service_state();
    // (The calls made with no lock held: the status reads these meanwhile.)
    let mut failed = BTreeMap::new();
    if let Ok(state) = &state {
        let mut fed = Vec::new();
        for s in want.iter().filter(|s| !s.is_vcam()) {
            let now = service_screen(state, s);
            let mut done = Ok(());
            if now.is_none_or(|x| x["feed"].as_str() != Some(s.output.as_str())) {
                done = service_call(
                    "feed",
                    &json!({"screen": s.service_ref(), "source": s.output}),
                );
            }
            // Showing the output once its feed is set: ours (cleared when dropped) even
            // when its sound setting then fails.
            let showing = done.is_ok();
            let audio = s.service_audio();
            if done.is_ok()
                && now.is_none_or(|x| x["settings"]["audio"]["device"] != audio["device"])
            {
                done = service_call(
                    "settings",
                    &json!({"screen": s.service_ref(), "audio": audio}),
                );
            }
            if showing {
                fed.push(s.clone());
            }
            if let Err(e) = done {
                failed.insert(s.screen.clone(), e);
            }
        }
        // Screens no longer wanted: their feed cleared (the service's own idle picture).
        let gone: Vec<Screen> = inner
            .ours
            .lock_ok()
            .values()
            .filter(|o| !want.iter().any(|s| s.screen == o.screen))
            .cloned()
            .collect();
        let cleared: Vec<String> = gone
            .into_iter()
            .filter(|o| {
                service_call("feed", &json!({"screen": o.service_ref(), "source": ""})).is_ok()
            })
            .map(|o| o.screen)
            .collect();
        let mut ours = inner.ours.lock_ok();
        for k in cleared {
            ours.remove(&k);
        }
        for s in fed {
            ours.insert(s.screen.clone(), s);
        }
    }
    *inner.errors.lock_ok() = failed;
    *inner.service.lock_ok() = state;
}

/// The virtual camera: its program kept running with the output's address and sound;
/// stopped when not wanted, started again when changed.
fn tend_vcam(inner: &Inner, want: Option<&Screen>) {
    let wanted = want.and_then(|s| Some((s.clone(), (inner.resolve)(&s.output)?)));
    let mut vcam = inner.vcam.lock_ok();
    if vcam.as_ref().map(|v| &v.with) == wanted.as_ref() {
        return;
    }
    // The old program ended first (its goodbye waited for): a camera device that takes
    // one writer is free for the new one.
    if let Some(old) = vcam.take() {
        old.keeper.stop();
    }
    *vcam = wanted.map(|(s, address)| {
        let mut args = vec![
            address.clone(),
            "--parent-pipe".to_owned(),
            "--name".to_owned(),
            format!("Screen {}", s.screen),
            "--virtual-camera".to_owned(),
        ];
        if let Some(a) = &s.audio {
            args.extend([
                "--audio".to_owned(),
                if a.is_empty() { "default" } else { a }.to_owned(),
            ]);
        }
        let exe = &inner.exe;
        let spec = exe
            .env
            .iter()
            .fold(ChildSpec::new(&exe.program), |c, (k, v)| c.env(k, v))
            .args(exe.before.iter().cloned().chain(args));
        Vcam {
            keeper: Keeper::start(
                spec.stdin_goodbye(Duration::from_secs(1))
                    .log_as("switcher: virtual camera"),
            ),
            with: (s, address),
        }
    });
}

impl Drop for Displays {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        {
            let (m, cv) = &self.inner.wake;
            *m.lock_ok() = true;
            cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // The screens this switcher fed go back to the service's idle picture.
        for o in std::mem::take(&mut *self.inner.ours.lock_ok()).into_values() {
            let _ = service_call("feed", &json!({"screen": o.service_ref(), "source": ""}));
        }
        self.inner.vcam.lock_ok().take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_is_asked_only_for_screens() {
        let s = |screen: &str| Screen {
            screen: screen.into(),
            output: "H (Switcher)".into(),
            audio: None,
        };
        let none = BTreeMap::new();
        assert!(!needs_service(&[], &none));
        assert!(!needs_service(&[s(VCAM)], &none), "the camera isn't its");
        assert!(needs_service(&[s(VCAM), s("2")], &none));
        // One no longer wanted, still to be cleared.
        assert!(needs_service(&[], &BTreeMap::from([("2".into(), s("2"))])));
    }

    #[test]
    fn screens_are_named_as_the_display_service_takes_them() {
        let s = |screen: &str| Screen {
            screen: screen.into(),
            output: "H (Switcher)".into(),
            audio: None,
        };
        assert_eq!(s("2").service_ref(), json!(2));
        assert_eq!(s("DP-2").service_ref(), json!("DP-2"));
        assert_eq!(s("kms:HDMI-A-1").service_ref(), json!("HDMI-A-1"));
        assert_eq!(s("kms:1").service_ref(), json!("1"));
        assert_eq!(s("1").service_audio()["device"], Value::Null);
        let mut a = s("1");
        a.audio = Some(String::new());
        assert_eq!(a.service_audio()["device"], "default");
        let state = json!({"screens": [
            {"id": "DP-2", "connected": true, "feed": "", "number": 1,
             "width": 1920, "height": 1080, "refresh_hz": 59.94, "x": 0, "y": 0, "modes": []},
            {"id": "HDMI-A-1", "connected": true, "feed": "H (Switcher)", "number": 2,
             "width": 3840, "height": 2160, "refresh_hz": 60.0, "x": 1920, "y": 0, "modes": []},
            {"id": "DP-9", "connected": false, "feed": ""}
        ]});
        assert_eq!(service_screen(&state, &s("2")).unwrap()["id"], "HDMI-A-1");
        assert_eq!(service_screen(&state, &s("DP-2")).unwrap()["number"], 1);
        assert_eq!(
            service_screen(&state, &s("kms:HDMI-A-1")).unwrap()["feed"],
            "H (Switcher)"
        );
        assert!(service_screen(&state, &s("3")).is_none());
        // The switcher's own list: the screens there now, not the one only saved.
        let all = listed(&state);
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(
            all[0],
            json!({"screen": 1, "name": "DP-2", "width": 1920, "height": 1080,
                   "refresh_mhz": 59_940.0, "x": 0, "y": 0, "modes": []})
        );
        assert_eq!((&all[1]["screen"], &all[1]["x"]), (&json!(2), &json!(1920)));
    }
}
