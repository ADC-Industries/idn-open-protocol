//! IDN Source: a network source (IDN or NDI-Compatible) into OBS, with tally back to it.
//! The receiving is the kit's (`SourceSide`); here OBS's callbacks, and the pictures and
//! sound handed to OBS ([`sink`]).

use crate::audio::SourcePtr;
use crate::entry::{guarded, object, on};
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
    guarded("IDN Source (GPU): create", std::ptr::null_mut(), || {
        let gpu = match crate::gpu_view::GpuView::new() {
            Ok(g) => Some(Arc::new(g)),
            Err(e) => {
                log(ffi::LOG_WARNING, &format!("IDN Source (GPU): {e}"));
                None
            }
        };
        // SAFETY: OBS's source and settings, for this call.
        unsafe { made(source, gpu, settings) }
    })
}

/// A source of ours for OBS's `source`, started with `settings`: what OBS hands back to
/// every callback.
///
/// # Safety
/// `source` is OBS's, alive until `destroy`; `settings` are OBS's, live for the call.
unsafe fn made(
    source: *mut ffi::obs_source_t,
    gpu: Option<Arc<crate::gpu_view::GpuView>>,
    settings: *mut ffi::obs_data_t,
) -> *mut c_void {
    let p = Box::into_raw(Box::new(IdnSource {
        source,
        gpu,
        side: SourceSide::new(),
    })) as *mut c_void;
    // SAFETY: `p` was just made from a Box; the caller's settings.
    unsafe { update(p, settings) };
    p
}

unsafe extern "C" fn video_render(data: *mut c_void, _effect: *mut ffi::gs_effect_t) {
    // SAFETY: `data` is null or the source from `create_gpu`, alive until `destroy`.
    let s = unsafe { object::<IdnSource>(data) };
    on("IDN Source (GPU): video_render", s, (), |s| {
        if let Some(g) = &s.gpu {
            g.render();
        }
    });
}

unsafe extern "C" fn get_name(_: *mut c_void) -> *const c_char {
    SOURCE_NAME.as_ptr()
}

unsafe extern "C" fn create(
    settings: *mut ffi::obs_data_t,
    source: *mut ffi::obs_source_t,
) -> *mut c_void {
    guarded("IDN Source: create", std::ptr::null_mut(), || {
        // SAFETY: OBS's source and settings, for this call.
        unsafe { made(source, None, settings) }
    })
}

unsafe extern "C" fn destroy(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    // SAFETY: `data` is the Box from `create` (or `create_gpu`); OBS calls `destroy` once,
    // last.
    let s = unsafe { Box::from_raw(data as *mut IdnSource) };
    // (Each step on its own: a fault in one must not leave the others undone, as OBS frees
    // the source after this.)
    guarded("IDN Source: destroy", (), || tally_unregister(s.source));
    guarded("IDN Source: destroy", (), || s.side.stop());
    guarded("IDN Source: destroy", (), move || drop(s));
}

unsafe extern "C" fn update(data: *mut c_void, settings: *mut ffi::obs_data_t) {
    // SAFETY: `data` is null or the source from `create`, alive until `destroy`.
    let s = unsafe { object::<IdnSource>(data) };
    on("IDN Source: update", s, (), |s| {
        // SAFETY: the settings and the source are OBS's for this call.
        unsafe { s.update(settings) };
    });
}

impl IdnSource {
    /// The settings taken: the receiving started again if it needs to be.
    ///
    /// # Safety
    /// `settings` are OBS's, live for the call, and so is the source.
    unsafe fn update(&self, settings: *mut ffi::obs_data_t) {
        // SAFETY: the caller's settings and our source; read before this returns.
        let cfg =
            unsafe { SourceSettings::read(&ObsSettings::new(settings), &own_name(self.source)) };
        if !self.side.needs_restart(&cfg) {
            return;
        }
        self.side.stop();
        tally_unregister(self.source);
        if cfg.source.is_empty() {
            return;
        }
        // SAFETY: our source, alive until `destroy`.
        unsafe {
            ffi::obs_source_set_async_unbuffered(self.source, cfg.timing == Timing::Unbuffered)
        };
        let sink = sink::ObsSink::new(SourcePtr(self.source), self.gpu.clone());
        let tally = self.side.start(cfg, Box::new(sink));
        tally_register(self.source, tally);
        if WATCHING.load(Ordering::Relaxed) {
            recompute_tally();
        }
    }

    /// The shown picture's size.
    fn size(&self) -> (u32, u32) {
        match &self.gpu {
            Some(g) => g.size(),
            None => self.side.size(),
        }
    }
}

unsafe extern "C" fn activate(data: *mut c_void) {
    // SAFETY: `data` is null or the source from `create`, alive until `destroy`.
    let s = unsafe { object::<IdnSource>(data) };
    on("IDN Source: activate", s, (), |s| {
        s.side.tally().set(Tally {
            program: true,
            preview: false,
        });
        if WATCHING.load(Ordering::Relaxed) {
            recompute_tally();
        }
    });
}

unsafe extern "C" fn deactivate(data: *mut c_void) {
    // SAFETY: `data` is null or the source from `create`, alive until `destroy`.
    let s = unsafe { object::<IdnSource>(data) };
    on("IDN Source: deactivate", s, (), |s| {
        let tally = s.side.tally();
        tally.set(Tally {
            program: false,
            preview: tally.get().preview,
        });
        if WATCHING.load(Ordering::Relaxed) {
            recompute_tally();
        }
    });
}

unsafe extern "C" fn recompute_cb(_: *mut c_void) {
    guarded("IDN Source: show or hide", (), || {
        if WATCHING.load(Ordering::Relaxed) {
            recompute_tally();
        }
    });
}

unsafe extern "C" fn get_width(data: *mut c_void) -> u32 {
    // SAFETY: `data` is null or the source from `create`, alive until `destroy`.
    let s = unsafe { object::<IdnSource>(data) };
    on("IDN Source: get_width", s, 0, |s| s.size().0)
}

unsafe extern "C" fn get_height(data: *mut c_void) -> u32 {
    // SAFETY: `data` is null or the source from `create`, alive until `destroy`.
    let s = unsafe { object::<IdnSource>(data) };
    on("IDN Source: get_height", s, 0, |s| s.size().1)
}
