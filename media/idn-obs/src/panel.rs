//! The IDN Output's program and preview outputs: OBS's program output turned on and off,
//! and a second one with the preview (studio mode's preview scene, through an OBS view),
//! their names, quality, encoding and network options, and how they do. The settings are
//! kept in the plugin's OBS configuration ([`names::CONFIG_FILE`]), and an output that was
//! on starts with OBS.
//!
//! There is no settings page: the plugin's own UI reads and changes them, from Rust with
//! [`state`] and [`change_settings`], or from another program on this machine over a small
//! JSON API on 127.0.0.1 only (port 29217, another free one if a second OBS has it; the
//! address is in OBS's log and in the state's `api`):
//!
//! - `GET /api/v1/state`: [`state`].
//! - `POST /api/v1/settings` with some of the settings as a JSON object:
//!   [`change_settings`], answered with the new state; 400 with `{"ok": false, "error"}`
//!   when it is refused. It needs the header `X-IDN-OBS: 1`, which no web page elsewhere
//!   can send (403 without).

use crate::entry::guarded;
use crate::{ffi, log, names};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::Output;
use idn_plugin_kit::output_page;
use idn_web::{Handler, Request, Response, serve};
use serde_json::{Value, json};
use std::ffi::{CStr, CString};
use std::os::raw::c_void;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak};

/// The local API's port (a fixed one, so a program that uses it finds it; another free
/// one if a second OBS has it).
const PORT: u16 = idn_common::ports::OBS_PANEL;

/// Which of the two outputs: OBS's program, or its preview. Both are made, started,
/// stopped and told of in the same way; what differs is here.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Program,
    Preview,
}

impl Which {
    const ALL: [Which; 2] = [Which::Program, Which::Preview];

    fn of(preview: bool) -> Which {
        if preview {
            Which::Preview
        } else {
            Which::Program
        }
    }

    fn is_preview(self) -> bool {
        self == Which::Preview
    }

    /// Its on/off setting.
    fn enabled_key(self) -> &'static str {
        match self {
            Which::Program => "enabled",
            Which::Preview => "preview_enabled",
        }
    }

    /// Whether `settings` have it on.
    fn enabled(self, settings: &Value) -> bool {
        settings[self.enabled_key()] == true
    }

    /// Its name in OBS.
    fn name(self) -> &'static CStr {
        match self {
            Which::Program => names::OUTPUT_NAME,
            Which::Preview => names::PREVIEW_OUTPUT_NAME,
        }
    }

    /// What is said when it didn't start and OBS has no reason.
    fn not_started(self) -> &'static str {
        match self {
            Which::Program => "the output didn't start (see OBS's log)",
            Which::Preview => "the preview's output didn't start (see OBS's log)",
        }
    }
}

/// An output OBS made for us, and for the preview the view that renders the preview scene
/// for it (null for the program's).
struct Running {
    out: *mut ffi::obs_output_t,
    view: *mut ffi::obs_view_t,
}
// SAFETY: libobs outputs are reference counted and may be used from any thread; this one
// is only started and stopped, and its view only made, changed and destroyed, on OBS's UI
// thread (`obs_queue_task`).
unsafe impl Send for Running {}

/// One of the outputs, as it is now.
#[derive(Default)]
struct Side {
    running: Option<Running>,
    /// The running output's library side (receivers), from `output.rs`.
    live: Weak<Output>,
    error: Option<String>,
}

#[derive(Default)]
struct State {
    /// The settings as saved: the output's (`name`, `quality`, `encoding`,
    /// `video_threads`, `use_node`, `passphrase`, `server`, `trust_dir`), `enabled`, and
    /// the preview's `preview_enabled` and `preview_name`.
    settings: Value,
    program: Side,
    preview: Side,
    /// The local API's address (`http://127.0.0.1:PORT/api/v1/`), empty when it couldn't
    /// start.
    api: String,
}

impl State {
    fn side(&mut self, which: Which) -> &mut Side {
        match which {
            Which::Program => &mut self.program,
            Which::Preview => &mut self.preview,
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static STOP: AtomicBool = AtomicBool::new(false);

/// Where the settings are kept: [`names::CONFIG_FILE`] in the plugin's OBS configuration.
fn config_file() -> Option<std::path::PathBuf> {
    // SAFETY: the module pointer OBS gave at load; the path OBS returns is copied, then
    // freed with `bfree` as it asks.
    unsafe {
        let p = ffi::obs_module_get_config_path(
            crate::obs_current_module(),
            names::CONFIG_FILE.as_ptr(),
        );
        if p.is_null() {
            return None;
        }
        let path = CStr::from_ptr(p).to_string_lossy().into_owned();
        ffi::bfree(p as *mut c_void);
        Some(path.into())
    }
}

fn save(settings: &Value) {
    let Some(f) = config_file() else { return };
    if let Some(dir) = f.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // (The site's passphrase is in it: readable by this user only.)
    if let Err(e) = idn_common::fsutil::write_private(
        &f,
        &serde_json::to_vec_pretty(settings).unwrap_or_default(),
    ) {
        log(
            ffi::LOG_WARNING,
            &format!("IDN Output settings: saving {}: {e}", f.display()),
        );
    }
}

/// From `output.rs`: the program's (or the preview's) output started (its library side)
/// or stopped or failed.
pub(crate) fn note(preview: bool, live: Option<&Arc<Output>>, error: Option<String>) {
    if let Some(s) = STATE.lock_ok().as_mut() {
        let side = s.side(Which::of(preview));
        side.live = live.map(Arc::downgrade).unwrap_or_default();
        if error.is_some() || live.is_some() {
            side.error = error;
        }
    }
}

/// After the frontend exists: the settings, the local API, and the outputs started with
/// OBS if they were on.
pub(crate) fn start() {
    // A damaged file is set aside (`idn-output.json.bad-SECS-PID-N`), never saved over.
    let saved = match config_file().map(|f| idn_common::fsutil::load_json::<Value>(&f)) {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            log(ffi::LOG_WARNING, &format!("IDN Output settings: {e}"));
            None
        }
        None => None,
    };
    let settings = output_page::with_defaults(saved.as_ref());
    let listener = std::net::TcpListener::bind(("127.0.0.1", PORT))
        .or_else(|_| std::net::TcpListener::bind(("127.0.0.1", 0)));
    let api = match listener {
        Ok(l) => {
            let port = l.local_addr().map(|a| a.port()).unwrap_or(PORT);
            let handler: Handler = Arc::new(handle);
            match serve(l, None, handler, Arc::new(AtomicBool::new(false))) {
                Ok(()) => format!("http://127.0.0.1:{port}/api/v1/"),
                Err(e) => {
                    log(ffi::LOG_WARNING, &format!("IDN Output API: {e}"));
                    String::new()
                }
            }
        }
        Err(e) => {
            log(ffi::LOG_WARNING, &format!("IDN Output API: {e}"));
            String::new()
        }
    };
    if !api.is_empty() {
        log(ffi::LOG_INFO, &format!("IDN Output API: {api}"));
    }
    *STATE.lock_ok() = Some(State {
        settings,
        api,
        ..Default::default()
    });
    // SAFETY: from `obs_module_post_load` on OBS's UI thread; a callback that lives as
    // long as the (pinned) library.
    unsafe { ffi::obs_frontend_add_event_callback(Some(on_event), std::ptr::null_mut()) };
}

/// At unload: the outputs stopped and let go.
pub(crate) fn stop() {
    STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: the callback and data added in `start`.
    unsafe { ffi::obs_frontend_remove_event_callback(Some(on_event), std::ptr::null_mut()) };
    Which::ALL.into_iter().for_each(stop_output);
}

unsafe extern "C" fn on_event(event: ffi::obs_frontend_event, _: *mut c_void) {
    guarded("IDN Output: frontend event", (), || frontend_event(event));
}

/// What the outputs do at one of the frontend's events (on OBS's UI thread).
fn frontend_event(event: ffi::obs_frontend_event) {
    match event {
        // Started with OBS when it was on.
        ffi::obs_frontend_event_OBS_FRONTEND_EVENT_FINISHED_LOADING => {
            let on = STATE
                .lock_ok()
                .as_ref()
                .map(|s| Which::ALL.map(|w| w.enabled(&s.settings)))
                .unwrap_or_default();
            for (which, on) in Which::ALL.into_iter().zip(on) {
                if on {
                    start_output(which);
                }
            }
        }
        // The preview follows the preview scene (the current scene outside studio mode).
        ffi::obs_frontend_event_OBS_FRONTEND_EVENT_PREVIEW_SCENE_CHANGED
        | ffi::obs_frontend_event_OBS_FRONTEND_EVENT_SCENE_CHANGED
        | ffi::obs_frontend_event_OBS_FRONTEND_EVENT_STUDIO_MODE_ENABLED
        | ffi::obs_frontend_event_OBS_FRONTEND_EVENT_STUDIO_MODE_DISABLED => retarget_preview(),
        ffi::obs_frontend_event_OBS_FRONTEND_EVENT_EXIT => {
            Which::ALL.into_iter().for_each(stop_output);
        }
        _ => {}
    }
}

/// Why `out` didn't start, as it told OBS; `general` when it said nothing.
///
/// # Safety
/// `out` is an output we hold.
unsafe fn why_not(out: *mut ffi::obs_output_t, general: &str) -> String {
    // SAFETY: the caller holds `out`; its error text is copied while it lives.
    let why = unsafe {
        let e = ffi::obs_output_get_last_error(out);
        if e.is_null() {
            String::new()
        } else {
            CStr::from_ptr(e).to_string_lossy().into_owned()
        }
    };
    if why.is_empty() { general.into() } else { why }
}

/// Makes output `which` with `settings` (JSON), not started yet (on OBS's UI thread). The
/// preview's is given a view of the preview scene, rendered at OBS's output size and rate,
/// and OBS's sound.
fn make_output(which: Which, settings: &CStr) -> Result<Running, String> {
    // SAFETY: on OBS's UI thread; the view is ours, the scene is released after the view
    // takes its own reference, the data once the output has its own, and every pointer is
    // checked before use and let go once on each path.
    unsafe {
        let mut view = std::ptr::null_mut();
        let mut video = std::ptr::null_mut();
        if which.is_preview() {
            view = ffi::obs_view_create();
            show_preview_scene(view);
            video = ffi::obs_view_add(view);
            if video.is_null() {
                ffi::obs_view_destroy(view);
                return Err("OBS couldn't render the preview".into());
            }
        }
        let data = ffi::obs_data_create_from_json(settings.as_ptr());
        let out = ffi::obs_output_create(
            names::OUTPUT_ID.as_ptr(),
            which.name().as_ptr(),
            data,
            std::ptr::null_mut(),
        );
        ffi::obs_data_release(data);
        if out.is_null() {
            let_view_go(view);
            return Err("OBS couldn't make the output".into());
        }
        if !video.is_null() {
            ffi::obs_output_set_media(out, video, ffi::obs_get_audio());
        }
        Ok(Running { out, view })
    }
}

/// Takes a view of ours off OBS's rendering and destroys it; nothing for null.
///
/// # Safety
/// `view` is null, or ours, added with `obs_view_add` and not let go yet; on OBS's UI
/// thread.
unsafe fn let_view_go(view: *mut ffi::obs_view_t) {
    if view.is_null() {
        return;
    }
    // SAFETY: the caller's view, not used again.
    unsafe {
        ffi::obs_view_remove(view);
        ffi::obs_view_set_source(view, 0, std::ptr::null_mut());
        ffi::obs_view_destroy(view);
    }
}

impl Running {
    /// Released, with its view (on OBS's UI thread; stopped first if it was started).
    fn let_go(self) {
        // SAFETY: our reference and our view, consumed here, so let go once.
        unsafe {
            ffi::obs_output_release(self.out);
            let_view_go(self.view);
        }
    }
}

/// Starts output `which` with the saved settings (on OBS's UI thread); nothing when it
/// runs.
fn start_output(which: Which) {
    let settings = {
        let mut st = STATE.lock_ok();
        let Some(s) = st.as_mut() else { return };
        if s.side(which).running.is_some() {
            return;
        }
        output_page::for_output(&s.settings, which.is_preview()).to_string()
    };
    let Ok(settings) = CString::new(settings) else {
        return;
    };
    let started = make_output(which, &settings).and_then(|r| {
        if let Some(s) = STATE.lock_ok().as_mut() {
            s.side(which).error = None;
        }
        // (The state let go: `note` takes it while the output starts.)
        // SAFETY: the output just made, held until `let_go`.
        if unsafe { ffi::obs_output_start(r.out) } {
            return Ok(r);
        }
        // SAFETY: as above.
        let why = unsafe { why_not(r.out, which.not_started()) };
        r.let_go();
        Err(why)
    });
    let mut st = STATE.lock_ok();
    let Some(s) = st.as_mut() else { return };
    let side = s.side(which);
    match started {
        Ok(r) => side.running = Some(r),
        Err(e) => side.error = Some(e),
    }
}

/// Stops output `which` and lets it go (on OBS's UI thread); nothing when it doesn't run.
fn stop_output(which: Which) {
    let running = STATE
        .lock_ok()
        .as_mut()
        .and_then(|s| s.side(which).running.take());
    if let Some(r) = running {
        // SAFETY: our reference, taken out of the state, so stopped once.
        unsafe { ffi::obs_output_stop(r.out) };
        r.let_go();
    }
}

/// The scene the preview shows: studio mode's preview scene, else the current scene (a
/// new reference, or null).
fn preview_scene() -> *mut ffi::obs_source_t {
    // SAFETY: frontend calls on OBS's UI thread; each returns a new reference or null.
    unsafe {
        let s = ffi::obs_frontend_get_current_preview_scene();
        if s.is_null() {
            ffi::obs_frontend_get_current_scene()
        } else {
            s
        }
    }
}

/// Points `view` at the scene now in preview.
///
/// # Safety
/// `view` is ours; on OBS's UI thread.
unsafe fn show_preview_scene(view: *mut ffi::obs_view_t) {
    let scene = preview_scene();
    // SAFETY: the caller's view; the scene is released after the view takes its own
    // reference.
    unsafe {
        ffi::obs_view_set_source(view, 0, scene);
        if !scene.is_null() {
            ffi::obs_source_release(scene);
        }
    }
}

/// Points the preview's view at the scene now in preview (on OBS's UI thread).
fn retarget_preview() {
    let st = STATE.lock_ok();
    let Some(r) = st.as_ref().and_then(|s| s.preview.running.as_ref()) else {
        return;
    };
    // SAFETY: the view stays ours while the state lock is held.
    unsafe { show_preview_scene(r.view) };
}

/// What to do with an output on OBS's UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Start,
    Stop,
    Restart,
}

unsafe extern "C" fn run_op(param: *mut c_void) {
    // SAFETY: the `Box<(Which, Op)>` from `on_ui`; OBS runs each task once.
    let task = unsafe { Box::from_raw(param as *mut (Which, Op)) };
    guarded("IDN Output: UI task", (), || run(task.0, task.1));
}

/// Runs `op` on output `which` (on OBS's UI thread), unless the plugin is stopping.
fn run(which: Which, op: Op) {
    if STOP.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    match op {
        Op::Start => start_output(which),
        Op::Stop => stop_output(which),
        Op::Restart => {
            stop_output(which);
            start_output(which);
        }
    }
}

/// Runs `op` on OBS's UI thread and waits for it: at once when called there.
fn on_ui(which: Which, op: Op) {
    // SAFETY: a plain libobs query about the calling thread.
    if unsafe { ffi::obs_in_task_thread(ffi::obs_task_type_OBS_TASK_UI) } {
        run(which, op);
        return;
    }
    let p = Box::into_raw(Box::new((which, op))) as *mut c_void;
    // SAFETY: the box goes to `run_op`, which takes it back; not on OBS's UI thread (seen
    // above), so waiting for it can't wait on itself.
    unsafe { ffi::obs_queue_task(ffi::obs_task_type_OBS_TASK_UI, Some(run_op), p, true) };
}

/// The outputs' state, as `GET /api/v1/state` answers it:
///
/// - `settings`: the saved settings, the passphrase always `""` (`passphrase_set` says
///   whether there is one): `enabled`, `name`, `quality` (50–100), `encoding`
///   (`machine`, `auto`, `offer`, `cpu`, `force`), `video_threads` (0–64), `use_node`,
///   `passphrase`, `server`, `trust_dir`, and the preview's `preview_enabled` and
///   `preview_name`;
/// - the program output's `running`, `full_name` (as receivers see it, or null),
///   `receivers`, `frames`, `dropped` and `error` (the last, or null);
/// - `preview`: the same for the preview's output;
/// - `api`: the local API's address (empty when it couldn't start).
///
/// `{}` before the frontend has loaded. Callable from any thread.
pub fn state() -> Value {
    let st = STATE.lock_ok();
    let Some(s) = st.as_ref() else {
        return json!({});
    };
    let mut settings = s.settings.clone();
    let has_pass = output_page::has_passphrase(&settings);
    settings["passphrase"] = json!("");
    let mut v = side_state(&s.program);
    v["preview"] = side_state(&s.preview);
    v["settings"] = settings;
    v["passphrase_set"] = json!(has_pass);
    v["api"] = json!(s.api);
    v
}

/// How one output does: its part of [`state`].
fn side_state(side: &Side) -> Value {
    let (running, frames, dropped) = match &side.running {
        // SAFETY: the output stays ours while the state lock is held (`stop_output` takes
        // it out under the lock first); these libobs getters may be called from any thread.
        Some(r) => unsafe {
            (
                ffi::obs_output_active(r.out),
                ffi::obs_output_get_total_frames(r.out),
                ffi::obs_output_get_frames_dropped(r.out),
            )
        },
        None => (false, 0, 0),
    };
    let live = side.live.upgrade();
    json!({
        "running": running,
        "full_name": live.as_ref().map(|o| o.name().to_owned()),
        "receivers": live.as_ref().map_or(0, |o| o.receivers()),
        "frames": frames,
        "dropped": dropped,
        "error": side.error,
    })
}

/// A change (checked by the kit), saved. Says for each output (as [`Which::ALL`] lists
/// them) what is to be done with it, if anything.
fn apply(v: &Value) -> Result<[Option<Op>; 2], String> {
    let mut st = STATE.lock_ok();
    let s = st.as_mut().ok_or("not ready")?;
    let before = s.settings.clone();
    // Into a copy, taken only once every key is right: a refused request changes nothing.
    let next = output_page::apply_patch(&s.settings, v)?;
    s.settings = next;
    save(&s.settings);
    // The passphrase cleared: gone from the disk too, with any copy of the file set aside
    // as damaged before.
    if output_page::has_passphrase(&before)
        && !output_page::has_passphrase(&s.settings)
        && let Some(f) = config_file()
    {
        idn_common::fsutil::remove_set_asides(&f);
    }
    Ok(Which::ALL.map(|which| {
        // A running output takes new settings by starting again.
        let of = |settings| output_page::for_output(settings, which.is_preview());
        let changed = of(&before) != of(&s.settings);
        let running = s.side(which).running.is_some();
        what_to_do(which.enabled(&s.settings), running, changed)
    }))
}

/// What an output needs after a change: whether it is `on` in the settings, whether it is
/// `running`, and whether what it runs with `changed`.
fn what_to_do(on: bool, running: bool, changed: bool) -> Option<Op> {
    match (on, running) {
        (true, false) => Some(Op::Start),
        (false, true) => Some(Op::Stop),
        (true, true) if changed => Some(Op::Restart),
        _ => None,
    }
}

/// Changes the outputs' settings, as `POST /api/v1/settings` does: `patch` is a JSON
/// object with some of the keys of [`state`]'s `settings`, each of the right kind (a
/// name not blank, at most 100 bytes, trimmed; `passphrase: ""` removes the passphrase). A wrong key
/// or value refuses the whole change (the error names it) and nothing changes. Taken, it
/// is saved in the plugin's OBS configuration at once; an output turned on starts, one
/// turned off stops, and a running one whose settings changed starts again with them.
/// Answers the new [`state`].
///
/// Callable from any thread, OBS's UI thread too (the outputs are started and stopped
/// there; from another thread this waits for it). Before the frontend has loaded: an
/// error ("not ready").
pub fn change_settings(patch: &Value) -> Result<Value, String> {
    for (which, op) in Which::ALL.into_iter().zip(apply(patch)?) {
        if let Some(op) = op {
            on_ui(which, op);
        }
    }
    Ok(state())
}

/// The local API (on 127.0.0.1 only).
fn handle(r: Request) -> Response {
    let err = |status: &'static str, e: &str| {
        Response::new(
            status,
            "application/json",
            json!({"ok": false, "error": e}).to_string(),
        )
    };
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/api/v1/state") => {
            Response::json(state().to_string()).with("Cache-Control", "no-store")
        }
        ("POST", "/api/v1/settings") => {
            if !r.may_change(idn_web::guard::OBS.header) {
                return err("403 Forbidden", "missing X-IDN-OBS: 1");
            }
            let v: Value = match serde_json::from_slice(&r.body) {
                Ok(v) => v,
                Err(e) => return err("400 Bad Request", &format!("bad JSON: {e}")),
            };
            match change_settings(&v) {
                Ok(state) => Response::json(state.to_string()),
                Err(e) => err("400 Bad Request", &e),
            }
        }
        _ => err("404 Not Found", "no such page"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change starts, stops or restarts an output only when it must.
    #[test]
    fn an_output_follows_its_settings() {
        assert_eq!(what_to_do(true, false, false), Some(Op::Start));
        assert_eq!(what_to_do(false, true, true), Some(Op::Stop));
        assert_eq!(what_to_do(true, true, true), Some(Op::Restart));
        assert_eq!(what_to_do(true, true, false), None);
        assert_eq!(what_to_do(false, false, true), None);
    }

    /// Each output reads its own switch.
    #[test]
    fn each_output_has_its_own_switch() {
        let settings = json!({"enabled": true, "preview_enabled": false});
        assert_eq!(Which::ALL.map(|w| w.enabled(&settings)), [true, false]);
        assert!(!Which::Preview.enabled(&json!({})));
    }

    /// One output's fault is its own, and the state has the same fields for both.
    #[test]
    fn the_outputs_are_told_apart() {
        let mut s = State::default();
        s.side(Which::of(true)).error = Some("why".into());
        assert_eq!(side_state(&s.program)["error"], Value::Null);
        assert_eq!(side_state(&s.preview)["error"], "why");
        for key in ["running", "full_name", "receivers", "frames", "dropped"] {
            assert!(side_state(&s.program).get(key).is_some(), "{key}");
        }
    }
}
