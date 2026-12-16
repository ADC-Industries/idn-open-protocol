//! IDN Routed Audio: an OBS source that is a routable receiver on the IDN Node
//! (spec/extensions/idn-routing.md). The receiver is the kit's (`RoutedSide`); here
//! OBS's callbacks and its blocks handed to OBS.

use crate::names::{ROUTED_ID, ROUTED_NAME};
use crate::{ObsSettings, ffi, this};
use idn_plugin_kit::keys::{CHANNELS, LOSSLESS, LOW_LATENCY, RECEIVER};
use idn_plugin_kit::{AudioFrame, RoutedSettings, RoutedSide};
use std::ffi::{c_char, c_void};

struct Routed {
    source: *mut ffi::obs_source_t,
    side: RoutedSide,
}

#[derive(Clone, Copy)]
struct SourcePtr(*mut ffi::obs_source_t);
// SAFETY: OBS takes a source's sound from any thread; the pump thread that holds this is
// joined in `destroy`, before OBS frees the source.
unsafe impl Send for SourcePtr {}

impl SourcePtr {
    /// The pointer (a method, so a closure takes the whole `Send` value, not the field).
    fn get(self) -> *mut ffi::obs_source_t {
        self.0
    }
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
    // SAFETY: settings OBS gives for the call.
    unsafe { crate::set_defaults(settings, &RoutedSettings::defaults()) };
}

unsafe extern "C" fn get_properties(_: *mut c_void) -> *mut ffi::obs_properties_t {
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
            c"Low latency (30 ms buffer instead of 60; wired network)".as_ptr(),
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
    let p = Box::into_raw(Box::new(Routed {
        source,
        side: RoutedSide::new(),
    }));
    // SAFETY: `p` was just made from a Box, and the settings are OBS's for this call.
    unsafe { update(p as *mut c_void, settings) };
    p as *mut c_void
}

unsafe extern "C" fn destroy(data: *mut c_void) {
    // SAFETY: `data` is the Box from `create`; OBS calls `destroy` once, last.
    let mut r = unsafe { Box::from_raw(data as *mut Routed) };
    r.side.stop();
}

unsafe extern "C" fn update(data: *mut c_void, settings: *mut ffi::obs_data_t) {
    // SAFETY: `data` is the Box from `create`, alive until `destroy`; OBS calls `update` on
    // its UI thread, and nothing else borrows the `Routed` (the pump has its own `Arc`s).
    let r: &mut Routed = unsafe { this(data) };
    // SAFETY: settings OBS gives for this call, read before it returns.
    let cfg = RoutedSettings::read(&unsafe { ObsSettings::new(settings) });
    let source = SourcePtr(r.source);
    r.side
        .update(&cfg, Box::new(move |a: &AudioFrame<'_>| output(source, a)));
}

fn speakers(n: usize) -> ffi::speaker_layout {
    match n {
        1 => ffi::speaker_layout_SPEAKERS_MONO,
        4 => ffi::speaker_layout_SPEAKERS_4POINT0,
        6 => ffi::speaker_layout_SPEAKERS_5POINT1,
        8 => ffi::speaker_layout_SPEAKERS_7POINT1,
        _ => ffi::speaker_layout_SPEAKERS_STEREO,
    }
}

/// One of the receiver's 10 ms blocks, handed to OBS on the pump's thread.
fn output(source: SourcePtr, a: &AudioFrame<'_>) {
    let mut audio = ffi::obs_source_audio {
        frames: a.frames() as u32,
        speakers: speakers(a.channels.len()),
        format: ffi::audio_format_AUDIO_FORMAT_FLOAT_PLANAR,
        samples_per_sec: a.sample_rate,
        timestamp: a.timestamp_ns,
        ..Default::default()
    };
    for (i, p) in a
        .channels
        .iter()
        .enumerate()
        .take(ffi::MAX_AV_PLANES as usize)
    {
        audio.data[i] = p.as_ptr() as *const u8;
    }
    // SAFETY: the source lives until `destroy`, which joins the pump's thread first; the
    // planes point into the block (each as long as `frames`, at least as many as the
    // layout reads), alive through the call; OBS copies them.
    unsafe { ffi::obs_source_output_audio(source.get(), &audio) };
}
