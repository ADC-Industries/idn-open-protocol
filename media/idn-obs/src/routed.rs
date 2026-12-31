//! IDN Routed Audio: an OBS source that is a routable receiver on the IDN Node
//! (spec/extensions/idn-routing.md). The receiver is the kit's (`RoutedSide`); here
//! OBS's callbacks and its blocks handed to OBS.

use crate::audio::{self, SourcePtr};
use crate::entry::{guarded, object_mut, on};
use crate::names::{ROUTED_ID, ROUTED_NAME};
use crate::{ObsSettings, ffi};
use idn_plugin_kit::keys::{CHANNELS, LOSSLESS, LOW_LATENCY, RECEIVER};
use idn_plugin_kit::{AudioFrame, RoutedSettings, RoutedSide};
use std::ffi::{c_char, c_void};

struct Routed {
    source: *mut ffi::obs_source_t,
    side: RoutedSide,
}

pub(crate) fn register() {
    let info = Box::leak(Box::new(ffi::obs_source_info {
        id: ROUTED_ID.as_ptr(),
        type_: ffi::obs_source_type_OBS_SOURCE_TYPE_INPUT,
        output_flags: ffi::OBS_SOURCE_AUDIO | ffi::OBS_SOURCE_DO_NOT_DUPLICATE,
        get_name: Some(get_name),
        create: Some(create),
        destroy: Some(destroy),
        get_defaults: Some(get_defaults),
        get_properties: Some(get_properties),
        update: Some(update),
        icon_type: ffi::obs_icon_type_OBS_ICON_TYPE_AUDIO_INPUT,
        ..Default::default()
    }));
    // SAFETY: `info` is leaked, so it outlives OBS's use of it; its size as built.
    unsafe { ffi::obs_register_source_s(info, std::mem::size_of::<ffi::obs_source_info>()) };
}

unsafe extern "C" fn get_name(_: *mut c_void) -> *const c_char {
    ROUTED_NAME.as_ptr()
}

unsafe extern "C" fn get_defaults(settings: *mut ffi::obs_data_t) {
    guarded("IDN Routed Audio: get_defaults", (), || {
        // SAFETY: settings OBS gives for the call.
        unsafe { crate::set_defaults(settings, &RoutedSettings::defaults()) };
    });
}

unsafe extern "C" fn get_properties(_: *mut c_void) -> *mut ffi::obs_properties_t {
    guarded(
        "IDN Routed Audio: get_properties",
        std::ptr::null_mut(),
        page,
    )
}

/// Its settings page.
fn page() -> *mut ffi::obs_properties_t {
    // SAFETY: a properties page made here and handed to OBS; the list is one of its own;
    // NUL-ended strings.
    unsafe {
        let props = ffi::obs_properties_create();
        ffi::obs_properties_add_text(
            props,
            RECEIVER.as_ptr(),
            c"Receiver name (in the IDN Site Manager's routing matrix)".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
        let ch = ffi::obs_properties_add_list(
            props,
            CHANNELS.as_ptr(),
            c"Channels".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_INT,
        );
        for (label, n) in [
            (c"Mono", 1),
            (c"Stereo", 2),
            (c"4.0", 4),
            (c"5.1", 6),
            (c"7.1", 8),
        ] {
            ffi::obs_property_list_add_int(ch, label.as_ptr(), n);
        }
        ffi::obs_properties_add_bool(
            props,
            LOW_LATENCY.as_ptr(),
            c"Low latency (the lowest delay the path allows; wired network)".as_ptr(),
        );
        ffi::obs_properties_add_bool(
            props,
            LOSSLESS.as_ptr(),
            c"Lossless float sound from IDN sources (twice the bandwidth)".as_ptr(),
        );
        props
    }
}

unsafe extern "C" fn create(
    settings: *mut ffi::obs_data_t,
    source: *mut ffi::obs_source_t,
) -> *mut c_void {
    guarded("IDN Routed Audio: create", std::ptr::null_mut(), || {
        let p = Box::into_raw(Box::new(Routed {
            source,
            side: RoutedSide::new(),
        })) as *mut c_void;
        // SAFETY: `p` was just made from a Box, and the settings are OBS's for this call.
        unsafe { update(p, settings) };
        p
    })
}

unsafe extern "C" fn destroy(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    // SAFETY: `data` is the Box from `create`; OBS calls `destroy` once, last.
    let mut r = unsafe { Box::from_raw(data as *mut Routed) };
    // (The box let go apart: a fault in the stop still frees what it can.)
    guarded("IDN Routed Audio: destroy", (), || r.side.stop());
    guarded("IDN Routed Audio: destroy", (), move || drop(r));
}

unsafe extern "C" fn update(data: *mut c_void, settings: *mut ffi::obs_data_t) {
    // SAFETY: `data` is null or the Box from `create`, alive until `destroy`; OBS calls
    // `update` on its UI thread, and nothing else borrows the `Routed` (the pump has its
    // own `Arc`s).
    let r = unsafe { object_mut::<Routed>(data) };
    on("IDN Routed Audio: update", r, (), |r| {
        // SAFETY: settings OBS gives for this call, read before it returns.
        let cfg = RoutedSettings::read(&unsafe { ObsSettings::new(settings) });
        let source = SourcePtr(r.source);
        // Each of the receiver's 10 ms blocks, handed to OBS on the pump's thread.
        let sink = move |a: &AudioFrame<'_>| {
            // SAFETY: the source lives until `destroy`, which joins the pump's thread
            // first.
            unsafe { audio::output(source, a) }
        };
        r.side.update(&cfg, Box::new(sink));
    });
}
