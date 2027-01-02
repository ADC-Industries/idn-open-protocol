//! The source's settings page: its defaults and its properties.

use super::*;
use idn_plugin_kit::NetSettings;
use idn_plugin_kit::keys::{
    ADDRESS, CODEC, DECODER, HDR, LOW_BANDWIDTH, MDNS_FALLBACK, PARALLEL, RECEIVER, SDR_WHITE, SHQ,
    SOURCE, TIMING,
};
use std::ffi::CString;
use std::time::Duration;

pub(super) unsafe extern "C" fn get_defaults(settings: *mut ffi::obs_data_t) {
    guarded("IDN Source: get_defaults", (), || {
        // SAFETY: settings OBS gives for the call.
        unsafe { crate::set_defaults(settings, &SourceSettings::defaults()) };
    });
}

pub(super) unsafe extern "C" fn get_properties(data: *mut c_void) -> *mut ffi::obs_properties_t {
    // SAFETY: `data` is null or the source from `create`, alive until `destroy`.
    let s = unsafe { object::<IdnSource>(data) };
    guarded("IDN Source: get_properties", std::ptr::null_mut(), || {
        page(&s.map_or_else(
            // (No source yet: as a new one has them.)
            || NetSettings {
                use_node: true,
                ..Default::default()
            },
            network_of,
        ))
    })
}

/// The network settings `s` has now.
fn network_of(s: &IdnSource) -> NetSettings {
    // SAFETY: our source, alive until `destroy`; its settings are a reference of our own,
    // read before it is given back.
    unsafe {
        let settings = ffi::obs_source_get_settings(s.source);
        let net = NetSettings::read(&ObsSettings::new(settings));
        ffi::obs_data_release(settings);
        net
    }
}

/// The settings page, made anew each time it opens; the sources listed are those `net`
/// finds.
fn page(net: &NetSettings) -> *mut ffi::obs_properties_t {
    // SAFETY: a properties page made here and handed to OBS; the lists are its own;
    // NUL-ended strings that outlive each call.
    unsafe {
        let props = ffi::obs_properties_create();
        let list = ffi::obs_properties_add_list(
            props,
            SOURCE.as_ptr(),
            c"Source (found on the network)".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        ffi::obs_property_list_add_string(list, c"(none)".as_ptr(), c"".as_ptr());
        // A one-second look at the network when the properties open.
        let found = idn_plugin_kit::find_sources(Duration::from_secs(1), net);
        if let Err(e) = &found {
            log(
                ffi::LOG_WARNING,
                &format!("IDN Source: the source list: {e}"),
            );
        }
        for found in found.unwrap_or_default() {
            if let Ok(name) = CString::new(found) {
                ffi::obs_property_list_add_string(list, name.as_ptr(), name.as_ptr());
            }
        }
        ffi::obs_properties_add_text(
            props,
            ADDRESS.as_ptr(),
            c"Or an address (host:port, or \"HOST (name)\")".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
        ffi::obs_properties_add_text(
            props,
            RECEIVER.as_ptr(),
            c"Receiver name (shown to the sender; default: OBS + this source's name)".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
        ffi::obs_properties_add_bool(
            props,
            LOW_BANDWIDTH.as_ptr(),
            c"Low bandwidth (preview quality)".as_ptr(),
        );
        ffi::obs_properties_add_bool(
            props,
            MDNS_FALLBACK.as_ptr(),
            c"Look on the local network for a source the site doesn't know (received unencrypted)"
                .as_ptr(),
        );
        let timing = ffi::obs_properties_add_list(
            props,
            TIMING.as_ptr(),
            c"Timing".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        for (label, value) in [
            (c"Automatic (buffered)", c"auto"),
            (
                c"Buffered: smooth timing, sound in sync (adds delay)",
                c"buffered",
            ),
            (
                c"Unbuffered: each frame at once, lowest delay",
                c"unbuffered",
            ),
        ] {
            ffi::obs_property_list_add_string(timing, label.as_ptr(), value.as_ptr());
        }
        let codec = ffi::obs_properties_add_list(
            props,
            CODEC.as_ptr(),
            c"Compressed video from IDN senders (H.264/HEVC)".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        ffi::obs_property_list_add_string(
            codec,
            c"Never (SpeedHQ only)".as_ptr(),
            c"never".as_ptr(),
        );
        ffi::obs_property_list_add_string(
            codec,
            c"When the sender chooses it (default: 4K pictures, or when it insists)".as_ptr(),
            c"allow".as_ptr(),
        );
        ffi::obs_property_list_add_string(
            codec,
            c"Prefer it (Wi-Fi, remote rooms)".as_ptr(),
            c"prefer".as_ptr(),
        );
        let dec = ffi::obs_properties_add_list(
            props,
            DECODER.as_ptr(),
            c"Decoding of H.264/HEVC".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        for (label, value) in [
            (
                c"The machine's setting in the IDN Node (default; automatic without one)",
                c"machine",
            ),
            (c"Automatic (CPU, the GPU if the CPU falls behind)", c"auto"),
            (c"GPU (VA-API, NVIDIA NVDEC or Windows D3D11VA)", c"gpu"),
            (c"CPU (software)", c"software"),
        ] {
            ffi::obs_property_list_add_string(dec, label.as_ptr(), value.as_ptr());
        }
        let shq = ffi::obs_properties_add_list(
            props,
            SHQ.as_ptr(),
            c"Decoding of SpeedHQ (IDN, NDI-Compatible full bandwidth)".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        for (label, value) in [
            (
                c"Automatic (default: tries the GPU and the CPU, keeps the cheaper)",
                c"auto",
            ),
            (
                c"GPU (hybrid: the bitstream on the CPU, the transform on the GPU)",
                c"gpu",
            ),
            (c"CPU", c"cpu"),
        ] {
            ffi::obs_property_list_add_string(shq, label.as_ptr(), value.as_ptr());
        }
        let par = ffi::obs_properties_add_list(
            props,
            PARALLEL.as_ptr(),
            c"Decode two pictures at once (4K at 50/60 fps)".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        for (label, value) in [
            (
                c"The machine's setting in the IDN Node (default; on without one)",
                c"machine",
            ),
            (c"On", c"on"),
            (c"Off", c"off"),
        ] {
            ffi::obs_property_list_add_string(par, label.as_ptr(), value.as_ptr());
        }
        crate::add_threads_property(props);
        let hdr = ffi::obs_properties_add_list(
            props,
            HDR.as_ptr(),
            c"HDR sources (PQ/HLG, e.g. a Windows HDR desktop)".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        ffi::obs_property_list_add_string(
            hdr,
            c"Convert to SDR here (default; white at the level below)".as_ptr(),
            c"plugin".as_ptr(),
        );
        ffi::obs_property_list_add_string(
            hdr,
            c"Hand to OBS as HDR (OBS tone-maps with its SDR White Level)".as_ptr(),
            c"host".as_ptr(),
        );
        ffi::obs_properties_add_int(
            props,
            SDR_WHITE.as_ptr(),
            c"SDR white of HDR sources (nits; Windows HDR desktops: often 80, the \"SDR content brightness\" setting)".as_ptr(),
            50,
            1000,
            1,
        );
        crate::net_settings::add_properties(props, c"Site passphrase (encryption, IDN sources)");
        props
    }
}
