//! IDN Source: a network source (IDN or NDI-Compatible) into OBS, with tally back to it.
//! The receiving is the kit's (`SourceSide`); here OBS's callbacks, and the pictures and
//! sound handed to OBS ([`sink`]).

use crate::names::{SOURCE_GPU_ID, SOURCE_GPU_NAME, SOURCE_ID, SOURCE_NAME};
use crate::{ObsSettings, ffi, log};
use idn_plugin_kit::{SourceSettings, SourceSide, Tally, Timing};
use std::ffi::CStr;
use std::os::raw::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod properties;
mod sink;
mod tally;
use properties::{get_defaults, get_properties};
use tally::{recompute_tally, tally_register, tally_unregister};
pub(crate) use tally::{unwatch_frontend, watch_frontend};

/// One IDN source. `update` runs on OBS's UI thread while `get_width`/`get_height` run
/// on its graphics thread: the kit's side takes both through `&self`.
struct IdnSource {
    source: *mut ffi::obs_source_t,
    /// "IDN Source (GPU)": its GPU and the textures OBS draws (§E.27); `None` for "IDN
    /// Source" (pictures handed over as samples).
    gpu: Option<Arc<crate::gpu_view::GpuView>>,
    side: SourceSide,
}

/// The source behind OBS's pointer, shared (see [`IdnSource`]).
unsafe fn get<'a>(data: *mut c_void) -> &'a IdnSource {
    // SAFETY: `data` is the Box from `create`, alive until `destroy`; shared, never `&mut`
    // (its fields are under locks or atomic).
    unsafe { &*(data as *const IdnSource) }
}

/// The OBS source pointer, handed to threads and the registry (OBS keeps it valid
/// until `destroy`, which removes it from both first).
#[derive(Clone, Copy)]
struct SourcePtr(*mut ffi::obs_source_t);
// SAFETY: libobs's source calls used with it (output video and sound, active, name) may be
// made from any thread; that the source is still alive is each use's to show.
unsafe impl Send for SourcePtr {}

static WATCHING: AtomicBool = AtomicBool::new(false);

/// The source's own name in OBS (its default receiver name is made from it).
///
/// # Safety
/// `source` is OBS's, live for the call.
unsafe fn own_name(source: *mut ffi::obs_source_t) -> String {
    // SAFETY: the caller's source; the name is copied at once.
    unsafe {
        let p = ffi::obs_source_get_name(source);
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

pub(crate) fn register() {
    // Kept for OBS's lifetime: OBS keeps the pointer.
    let info = Box::leak(Box::new(ffi::obs_source_info {
        id: SOURCE_ID.as_ptr(),
        type_: ffi::obs_source_type_OBS_SOURCE_TYPE_INPUT,
        output_flags: ffi::OBS_SOURCE_ASYNC_VIDEO
            | ffi::OBS_SOURCE_AUDIO
            | ffi::OBS_SOURCE_DO_NOT_DUPLICATE,
        get_name: Some(get_name),
        create: Some(create),
        destroy: Some(destroy),
        get_width: Some(get_width),
        get_height: Some(get_height),
        get_defaults: Some(get_defaults),
        get_properties: Some(get_properties),
        update: Some(update),
        activate: Some(activate),
        deactivate: Some(deactivate),
        show: Some(recompute_cb),
        hide: Some(recompute_cb),
        icon_type: ffi::obs_icon_type_OBS_ICON_TYPE_CAMERA,
        ..Default::default()
    }));
    // SAFETY: `info` is leaked, so it outlives OBS's use of it; its size as built.
    unsafe { ffi::obs_register_source_s(info, std::mem::size_of::<ffi::obs_source_info>()) };
    // "IDN Source (GPU)": drawn by OBS from textures it shares with this plugin (§E.27).
    let gpu_info = Box::leak(Box::new(ffi::obs_source_info {
        id: SOURCE_GPU_ID.as_ptr(),
        type_: ffi::obs_source_type_OBS_SOURCE_TYPE_INPUT,
        // (Custom draw: OBS otherwise calls `video_render` inside its own default effect's
        // pass, where this source's effect drew nothing.)
        output_flags: ffi::OBS_SOURCE_VIDEO
            | ffi::OBS_SOURCE_CUSTOM_DRAW
            | ffi::OBS_SOURCE_AUDIO
            | ffi::OBS_SOURCE_DO_NOT_DUPLICATE,
        get_name: Some(get_name_gpu),
        create: Some(create_gpu),
        video_render: Some(video_render),
        ..*info
    }));
    // SAFETY: as above.
    unsafe { ffi::obs_register_source_s(gpu_info, std::mem::size_of::<ffi::obs_source_info>()) };
}

unsafe extern "C" fn get_name_gpu(_: *mut c_void) -> *const c_char {
    SOURCE_GPU_NAME.as_ptr()
}

unsafe extern "C" fn create_gpu(
    settings: *mut ffi::obs_data_t,
    source: *mut ffi::obs_source_t,
) -> *mut c_void {
    let gpu = match crate::gpu_view::GpuView::new() {
        Ok(g) => Some(Arc::new(g)),
        Err(e) => {
            log(ffi::LOG_WARNING, &format!("IDN Source (GPU): {e}"));
            None
        }
    };
    let s = Box::new(IdnSource {
        source,
        gpu,
        side: SourceSide::new(),
    });
    let p = Box::into_raw(s);
    // SAFETY: `p` was just made from a Box, and the settings are OBS's for this call.
    unsafe { update(p as *mut c_void, settings) };
    p as *mut c_void
}

unsafe extern "C" fn video_render(data: *mut c_void, _effect: *mut ffi::gs_effect_t) {
    // SAFETY: `data` is the source from `create_gpu`, alive until `destroy`.
    if let Some(g) = &unsafe { get(data) }.gpu {
        g.render();
    }
}

unsafe extern "C" fn get_name(_: *mut c_void) -> *const c_char {
    SOURCE_NAME.as_ptr()
}

unsafe extern "C" fn create(
    settings: *mut ffi::obs_data_t,
    source: *mut ffi::obs_source_t,
) -> *mut c_void {
    let s = Box::new(IdnSource {
        source,
        gpu: None,
        side: SourceSide::new(),
    });
    let p = Box::into_raw(s);
    // SAFETY: `p` was just made from a Box, and the settings are OBS's for this call.
    unsafe { update(p as *mut c_void, settings) };
    p as *mut c_void
}

unsafe extern "C" fn destroy(data: *mut c_void) {
    // SAFETY: `data` is the Box from `create` (or `create_gpu`); OBS calls `destroy` once,
    // last.
    let s = unsafe { Box::from_raw(data as *mut IdnSource) };
    tally_unregister(s.source);
    s.side.stop();
}

unsafe extern "C" fn update(data: *mut c_void, settings: *mut ffi::obs_data_t) {
    // SAFETY: `data` is the source from `create`, alive until `destroy`.
    let s = unsafe { get(data) };
    // SAFETY: the settings and the source are OBS's for this call; read before it returns.
    let cfg = unsafe { SourceSettings::read(&ObsSettings::new(settings), &own_name(s.source)) };
    if !s.side.needs_restart(&cfg) {
        return;
    }
    s.side.stop();
    tally_unregister(s.source);
    if cfg.source.is_empty() {
        return;
    }
    // SAFETY: our source, alive until `destroy`.
    unsafe { ffi::obs_source_set_async_unbuffered(s.source, cfg.timing == Timing::Unbuffered) };
    let sink = sink::ObsSink::new(SourcePtr(s.source), s.gpu.clone());
    let tally = s.side.start(cfg, Box::new(sink));
    tally_register(s.source, tally);
    if WATCHING.load(Ordering::Relaxed) {
        recompute_tally();
    }
}

unsafe extern "C" fn activate(data: *mut c_void) {
    // SAFETY: `data` is the source from `create`, alive until `destroy`.
    let s = unsafe { get(data) };
    s.side.tally().set(Tally {
        program: true,
        preview: false,
    });
    if WATCHING.load(Ordering::Relaxed) {
        recompute_tally();
    }
}
unsafe extern "C" fn deactivate(data: *mut c_void) {
    // SAFETY: `data` is the source from `create`, alive until `destroy`.
    let s = unsafe { get(data) };
    let tally = s.side.tally();
    tally.set(Tally {
        program: false,
        preview: tally.get().preview,
    });
    if WATCHING.load(Ordering::Relaxed) {
        recompute_tally();
    }
}
unsafe extern "C" fn recompute_cb(_: *mut c_void) {
    if WATCHING.load(Ordering::Relaxed) {
        recompute_tally();
    }
}

unsafe extern "C" fn get_width(data: *mut c_void) -> u32 {
    // SAFETY: `data` is the source from `create`, alive until `destroy`.
    let s = unsafe { get(data) };
    match &s.gpu {
        Some(g) => g.size().0,
        None => s.side.size().0,
    }
}
unsafe extern "C" fn get_height(data: *mut c_void) -> u32 {
    // SAFETY: `data` is the source from `create`, alive until `destroy`.
    let s = unsafe { get(data) };
    match &s.gpu {
        Some(g) => g.size().1,
        None => s.side.size().1,
    }
}
