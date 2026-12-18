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

/// The output OBS made for us.
struct Obj(*mut ffi::obs_output_t);
// SAFETY: libobs outputs are reference counted and may be used from any thread; this
// one is only started and stopped on OBS's UI thread (`obs_queue_task`).
unsafe impl Send for Obj {}

/// The preview's output and the view that renders the preview scene for it.
struct PreviewObj {
    out: *mut ffi::obs_output_t,
    view: *mut ffi::obs_view_t,
}
// SAFETY: as `Obj`; the view too is only made, changed and destroyed on OBS's UI thread.
unsafe impl Send for PreviewObj {}

#[derive(Default)]
struct State {
    /// The settings as saved: the output's (`name`, `quality`, `encoding`,
    /// `video_threads`, `use_node`, `passphrase`, `server`, `trust_dir`) and `enabled`.
    settings: Value,
    output: Option<Obj>,
    /// The running output's library side (receivers), from `output.rs`.
    live: Weak<Output>,
    error: Option<String>,
    /// The same for the preview's output (`preview_enabled`, `preview_name`).
    preview: Option<PreviewObj>,
    live_preview: Weak<Output>,
    preview_error: Option<String>,
    /// The local API's address (`http://127.0.0.1:PORT/api/v1/`), empty when it couldn't
    /// start.
    api: String,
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
        let (l, e) = if preview {
            (&mut s.live_preview, &mut s.preview_error)
        } else {
            (&mut s.live, &mut s.error)
        };
        *l = live.map(Arc::downgrade).unwrap_or_default();
        if error.is_some() || live.is_some() {
            *e = error;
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

/// At unload: the output stopped and let go.
pub(crate) fn stop() {
    STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: the callback and data added in `start`.
    unsafe { ffi::obs_frontend_remove_event_callback(Some(on_event), std::ptr::null_mut()) };
    stop_output();
    stop_preview();
}

unsafe extern "C" fn on_event(event: ffi::obs_frontend_event, _: *mut c_void) {
    match event {
        // Started with OBS when it was on.
        ffi::obs_frontend_event_OBS_FRONTEND_EVENT_FINISHED_LOADING => {
            let (on, preview) = STATE.lock_ok().as_ref().map_or((false, false), |s| {
                (
                    s.settings["enabled"] == true,
                    s.settings["preview_enabled"] == true,
                )
            });
            if on {
                start_output();
            }
            if preview {
                start_preview();
            }
        }
        // The preview follows the preview scene (the current scene outside studio mode).
        ffi::obs_frontend_event_OBS_FRONTEND_EVENT_PREVIEW_SCENE_CHANGED
        | ffi::obs_frontend_event_OBS_FRONTEND_EVENT_SCENE_CHANGED
        | ffi::obs_frontend_event_OBS_FRONTEND_EVENT_STUDIO_MODE_ENABLED
        | ffi::obs_frontend_event_OBS_FRONTEND_EVENT_STUDIO_MODE_DISABLED => retarget_preview(),
        ffi::obs_frontend_event_OBS_FRONTEND_EVENT_EXIT => {
            stop_output();
            stop_preview();
        }
        _ => {}
    }
}

/// Starts the output with the saved settings (on OBS's UI thread).
fn start_output() {
    let mut st = STATE.lock_ok();
    let Some(s) = st.as_mut() else { return };
    if s.output.is_some() {
        return;
    }
    let settings = output_page::for_output(&s.settings, false);
    let Ok(text) = CString::new(settings.to_string()) else {
        return;
    };
    // SAFETY: on OBS's UI thread; the data is released once the output has its own, the
    // output is checked non-null and then either kept or released once, and its error text
    // is copied while it lives.
    unsafe {
        let data = ffi::obs_data_create_from_json(text.as_ptr());
        let out = ffi::obs_output_create(
            names::OUTPUT_ID.as_ptr(),
            names::OUTPUT_NAME.as_ptr(),
            data,
            std::ptr::null_mut(),
        );
        ffi::obs_data_release(data);
        if out.is_null() {
            s.error = Some("OBS couldn't make the output".into());
            return;
        }
        s.error = None;
        drop(st);
        let ok = ffi::obs_output_start(out);
        let mut st = STATE.lock_ok();
        let Some(s) = st.as_mut() else { return };
        if ok {
            s.output = Some(Obj(out));
        } else {
            let e = ffi::obs_output_get_last_error(out);
            let why = if e.is_null() {
                String::new()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            };
            s.error = Some(if why.is_empty() {
                "the output didn't start (see OBS's log)".into()
            } else {
                why
            });
            ffi::obs_output_release(out);
        }
    }
}

/// Stops the output and lets it go (on OBS's UI thread).
fn stop_output() {
    let out = STATE.lock_ok().as_mut().and_then(|s| s.output.take());
    if let Some(Obj(out)) = out {
        // SAFETY: our reference, taken out of the state, so stopped and released once.
        unsafe {
            ffi::obs_output_stop(out);
            ffi::obs_output_release(out);
        }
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

/// Starts the preview's output: a view of the preview scene, rendered at OBS's output
/// size and rate, as a second IDN output with OBS's sound (on OBS's UI thread).
fn start_preview() {
    let mut st = STATE.lock_ok();
    let Some(s) = st.as_mut() else { return };
    if s.preview.is_some() {
        return;
    }
    let settings = output_page::for_output(&s.settings, true);
    let Ok(text) = CString::new(settings.to_string()) else {
        return;
    };
    // SAFETY: on OBS's UI thread; the view is ours, the scene is released after the view
    // takes its own reference, and every pointer is checked before use and let go once on
    // each path.
    unsafe {
        let view = ffi::obs_view_create();
        let scene = preview_scene();
        ffi::obs_view_set_source(view, 0, scene);
        if !scene.is_null() {
            ffi::obs_source_release(scene);
        }
        let video = ffi::obs_view_add(view);
        if video.is_null() {
            ffi::obs_view_destroy(view);
            s.preview_error = Some("OBS couldn't render the preview".into());
            return;
        }
        let data = ffi::obs_data_create_from_json(text.as_ptr());
        let out = ffi::obs_output_create(
            names::OUTPUT_ID.as_ptr(),
            names::PREVIEW_OUTPUT_NAME.as_ptr(),
            data,
            std::ptr::null_mut(),
        );
        ffi::obs_data_release(data);
        if out.is_null() {
            ffi::obs_view_remove(view);
            ffi::obs_view_destroy(view);
            s.preview_error = Some("OBS couldn't make the output".into());
            return;
        }
        ffi::obs_output_set_media(out, video, ffi::obs_get_audio());
        s.preview_error = None;
        drop(st);
        let ok = ffi::obs_output_start(out);
        let mut st = STATE.lock_ok();
        let Some(s) = st.as_mut() else { return };
        if ok {
            s.preview = Some(PreviewObj { out, view });
        } else {
            let e = ffi::obs_output_get_last_error(out);
            let why = if e.is_null() {
                String::new()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            };
            s.preview_error = Some(if why.is_empty() {
                "the preview's output didn't start (see OBS's log)".into()
            } else {
                why
            });
            ffi::obs_output_release(out);
            ffi::obs_view_remove(view);
            ffi::obs_view_destroy(view);
        }
    }
}

/// Stops the preview's output and its view (on OBS's UI thread).
fn stop_preview() {
    let p = STATE.lock_ok().as_mut().and_then(|s| s.preview.take());
    if let Some(p) = p {
        // SAFETY: our output and view, taken out of the state, so stopped, released and
        // destroyed once.
        unsafe {
            ffi::obs_output_stop(p.out);
            ffi::obs_output_release(p.out);
            ffi::obs_view_remove(p.view);
            ffi::obs_view_set_source(p.view, 0, std::ptr::null_mut());
            ffi::obs_view_destroy(p.view);
        }
    }
}

/// Points the preview's view at the scene now in preview (on OBS's UI thread).
fn retarget_preview() {
    let st = STATE.lock_ok();
    let Some(view) = st.as_ref().and_then(|s| s.preview.as_ref()).map(|p| p.view) else {
        return;
    };
    // SAFETY: the view stays ours while the state lock is held; the scene is released after
    // the view takes its own reference.
    unsafe {
        let scene = preview_scene();
        ffi::obs_view_set_source(view, 0, scene);
        if !scene.is_null() {
            ffi::obs_source_release(scene);
        }
    }
}

/// What to do on OBS's UI thread.
enum Op {
    Start,
    Stop,
    Restart,
    StartPreview,
    StopPreview,
    RestartPreview,
}

unsafe extern "C" fn run_op(param: *mut c_void) {
    // SAFETY: the `Box<Op>` from `on_ui`; OBS runs each task once.
    let op = unsafe { Box::from_raw(param as *mut Op) };
    run(*op);
}

/// Runs `op` (on OBS's UI thread), unless the plugin is stopping.
fn run(op: Op) {
    if STOP.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    match op {
        Op::Start => start_output(),
        Op::Stop => stop_output(),
        Op::Restart => {
            stop_output();
            start_output();
        }
        Op::StartPreview => start_preview(),
        Op::StopPreview => stop_preview(),
        Op::RestartPreview => {
            stop_preview();
            start_preview();
        }
    }
}

/// Runs `op` on OBS's UI thread and waits for it: at once when called there.
fn on_ui(op: Op) {
    // SAFETY: a plain libobs query about the calling thread.
    if unsafe { ffi::obs_in_task_thread(ffi::obs_task_type_OBS_TASK_UI) } {
        run(op);
        return;
    }
    let p = Box::into_raw(Box::new(op)) as *mut c_void;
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
    let (running, frames, dropped) = match &s.output {
        // SAFETY: the output stays ours while the state lock is held (`stop_output` takes
        // it out under the lock first); these libobs getters may be called from any thread.
        Some(Obj(o)) => unsafe {
            (
                ffi::obs_output_active(*o),
                ffi::obs_output_get_total_frames(*o),
                ffi::obs_output_get_frames_dropped(*o),
            )
        },
        None => (false, 0, 0),
    };
    let live = s.live.upgrade();
    let (p_running, p_frames, p_dropped) = match &s.preview {
        // SAFETY: as above, for the preview's output.
        Some(p) => unsafe {
            (
                ffi::obs_output_active(p.out),
                ffi::obs_output_get_total_frames(p.out),
                ffi::obs_output_get_frames_dropped(p.out),
            )
        },
        None => (false, 0, 0),
    };
    let live_preview = s.live_preview.upgrade();
    json!({
        "preview": {
            "running": p_running,
            "full_name": live_preview.as_ref().map(|o| o.name().to_owned()),
            "receivers": live_preview.as_ref().map_or(0, |o| o.receivers()),
            "frames": p_frames,
            "dropped": p_dropped,
            "error": s.preview_error,
        },
        "settings": settings,
        "passphrase_set": has_pass,
        "running": running,
        "full_name": live.as_ref().map(|o| o.name().to_owned()),
        "receivers": live.as_ref().map_or(0, |o| o.receivers()),
        "frames": frames,
        "dropped": dropped,
        "error": s.error,
        "api": s.api,
    })
}

/// A change (checked by the kit), saved. Says whether the program's and the preview's
/// outputs need starting again.
fn apply(v: &Value) -> Result<(Value, bool, bool), String> {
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
    // A running output takes new settings by starting again.
    let changed = |preview| {
        output_page::for_output(&before, preview) != output_page::for_output(&s.settings, preview)
    };
    Ok((s.settings.clone(), changed(false), changed(true)))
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
    let (settings, changed, changed_preview) = apply(patch)?;
    let (running, preview_running) = STATE.lock_ok().as_ref().map_or((false, false), |s| {
        (s.output.is_some(), s.preview.is_some())
    });
    match (settings["enabled"] == true, running) {
        (true, false) => on_ui(Op::Start),
        (false, true) => on_ui(Op::Stop),
        (true, true) if changed => on_ui(Op::Restart),
        _ => {}
    }
    match (settings["preview_enabled"] == true, preview_running) {
        (true, false) => on_ui(Op::StartPreview),
        (false, true) => on_ui(Op::StopPreview),
        (true, true) if changed_preview => on_ui(Op::RestartPreview),
        _ => {}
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
