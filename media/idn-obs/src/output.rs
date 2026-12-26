//! IDN Output: OBS's program (what it renders) out to the network as an IDN output. The
//! sending is the kit's (`OutputSide`); here OBS's callbacks, the format asked of OBS, and
//! OBS's frames and sound turned into the kit's.

use crate::entry::{guarded, object, on};
use crate::names::{OUTPUT_ID, OUTPUT_NAME};
use crate::{ObsSettings, ffi};
use idn_open_protocol::api::Output;
use idn_plugin_kit::keys::{ENCODING, NAME, QUALITY};
use idn_plugin_kit::{
    ColorSpace, FrameFormat, OutputFormat, OutputSettings, OutputSide, PixelFormat, PlaneRef,
    Range, Started, VideoFrame,
};
use std::ffi::CString;
use std::os::raw::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// The sound OBS is asked for.
const RATE: u32 = 48_000;

/// One IDN Output. OBS calls `start`, `stop` and the rest on its UI thread, but
/// `raw_video` and `raw_audio` on its video and audio threads, and these may still be
/// inside a call when `stop` runs (OBS disconnects them on a thread of its own after
/// `obs_output_end_data_capture`): the kit's side takes them all through `&self`.
struct IdnOutput {
    output: *mut ffi::obs_output_t,
    side: OutputSide,
    /// The picture size asked of OBS at `start`.
    width: AtomicU32,
    height: AtomicU32,
}

pub(crate) fn register() {
    let info = Box::leak(Box::new(ffi::obs_output_info {
        id: OUTPUT_ID.as_ptr(),
        flags: ffi::OBS_OUTPUT_AV,
        get_name: Some(get_name),
        create: Some(create),
        destroy: Some(destroy),
        start: Some(start),
        stop: Some(stop),
        raw_video: Some(raw_video),
        raw_audio: Some(raw_audio),
        update: Some(output_update),
        get_defaults: Some(get_defaults),
        get_properties: Some(get_properties),
        // No `get_total_bytes`: the network output doesn't count what it sends, and the
        // raw pictures' bytes (about 2 Gbit/s at 1080p60) are not what goes out.
        get_dropped_frames: Some(get_dropped_frames),
        ..Default::default()
    }));
    // SAFETY: `info` is leaked, so it outlives OBS's use of it; its size as built.
    unsafe { ffi::obs_register_output_s(info, std::mem::size_of::<ffi::obs_output_info>()) };
}

unsafe extern "C" fn get_name(_: *mut c_void) -> *const c_char {
    OUTPUT_NAME.as_ptr()
}

unsafe extern "C" fn create(
    _settings: *mut ffi::obs_data_t,
    output: *mut ffi::obs_output_t,
) -> *mut c_void {
    guarded("IDN Output: create", std::ptr::null_mut(), || {
        Box::into_raw(Box::new(IdnOutput {
            output,
            side: OutputSide::new(),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
        })) as *mut c_void
    })
}

unsafe extern "C" fn destroy(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    // (After `stop`: no media callback runs any more.)
    // SAFETY: `data` is the Box from `create`; OBS calls `destroy` once, after `stop` and
    // the media callbacks. Dropping the kit's side lets the network output go.
    let o = unsafe { Box::from_raw(data as *mut IdnOutput) };
    guarded("IDN Output: destroy", (), move || drop(o));
}

unsafe extern "C" fn output_update(_data: *mut c_void, _settings: *mut ffi::obs_data_t) {
    // Settings are read at start.
}

unsafe extern "C" fn get_defaults(settings: *mut ffi::obs_data_t) {
    guarded("IDN Output: get_defaults", (), || {
        // SAFETY: settings OBS gives for the call.
        unsafe { crate::set_defaults(settings, &OutputSettings::defaults()) };
    });
}

unsafe extern "C" fn get_properties(_: *mut c_void) -> *mut ffi::obs_properties_t {
    guarded("IDN Output: get_properties", std::ptr::null_mut(), page)
}

/// The output's settings page in OBS.
fn page() -> *mut ffi::obs_properties_t {
    // SAFETY: a properties page made here and handed to OBS; the list is its own; NUL-ended
    // strings.
    unsafe {
        let props = ffi::obs_properties_create();
        ffi::obs_properties_add_text(
            props,
            NAME.as_ptr(),
            c"Output name (shown as \"HOST (name)\")".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
        ffi::obs_properties_add_int_slider(
            props,
            QUALITY.as_ptr(),
            c"Quality".as_ptr(),
            50,
            100,
            1,
        );
        let enc = ffi::obs_properties_add_list(
            props,
            ENCODING.as_ptr(),
            c"Encoding".as_ptr(),
            ffi::obs_combo_type_OBS_COMBO_TYPE_LIST,
            ffi::obs_combo_format_OBS_COMBO_FORMAT_STRING,
        );
        for (label, value) in [
            (
                c"The machine's setting in the IDN Node (default; automatic without one)",
                c"machine",
            ),
            (
                c"GPU for 4K to IDN receivers, CPU (SpeedHQ) otherwise",
                c"auto",
            ),
            (
                c"CPU (SpeedHQ); GPU only for IDN receivers that ask for it",
                c"offer",
            ),
            (c"CPU (SpeedHQ) only", c"cpu"),
            (c"GPU for every IDN receiver that can decode it", c"force"),
        ] {
            ffi::obs_property_list_add_string(enc, label.as_ptr(), value.as_ptr());
        }
        crate::add_threads_property(props);
        crate::net_settings::add_properties(
            props,
            c"Site passphrase (encryption with IDN receivers)",
        );
        props
    }
}

/// Why output `o` can't start, told to OBS: whoever started it (OBS, a script, the panel)
/// reads it there.
///
/// # Safety
/// `o` is an output of ours that OBS still has.
unsafe fn say_why(o: &IdnOutput, why: &str) {
    let text = CString::new(why.replace('\0', " ")).unwrap_or_default();
    // SAFETY: our output (the caller's promise); OBS copies the text.
    unsafe { ffi::obs_output_set_last_error(o.output, text.as_ptr()) };
}

unsafe extern "C" fn start(data: *mut c_void) -> bool {
    // SAFETY: `data` is null or the output from `create`, alive until `destroy`; shared,
    // never `&mut` (see [`IdnOutput`]), here and in the callbacks below.
    let o = unsafe { object::<IdnOutput>(data) };
    let begun = on("IDN Output: start", o, None, |o| Some(begin(o)));
    begun.unwrap_or_else(|| {
        // A fault: what had started is let go, and whoever started it told.
        on("IDN Output: start undone", o, false, |o| {
            o.side.abort();
            let why = "an internal error in the IDN plugin (see OBS's log)";
            // SAFETY: our output, which OBS is starting.
            unsafe { say_why(o, why) };
            crate::panel::note(o.side.is_preview(), None, Some(why.into()));
            false
        })
    })
}

/// The output started: `false` when it can't be, with the reason told to OBS and the
/// panel.
fn begin(o: &IdnOutput) -> bool {
    // SAFETY: our output, on OBS's UI thread; its settings are a new reference, read here
    // and released once; the video info is checked non-null before it is read.
    unsafe {
        let settings = ffi::obs_output_get_settings(o.output);
        let cfg = OutputSettings::read(&ObsSettings::new(settings));
        ffi::obs_data_release(settings);

        // The picture as 4:2:2 planes, 709 limited range, at OBS's output size and rate.
        let video = ffi::obs_output_video(o.output);
        let vinfo = ffi::video_output_get_info(video);
        if vinfo.is_null() {
            say_why(o, "OBS has no video to send");
            return false;
        }
        let (width, height, fps) = (
            (*vinfo).width,
            (*vinfo).height,
            ((*vinfo).fps_num, (*vinfo).fps_den.max(1)),
        );
        let conv = ffi::video_scale_info {
            format: ffi::video_format_VIDEO_FORMAT_I422,
            width,
            height,
            range: ffi::video_range_type_VIDEO_RANGE_PARTIAL,
            colorspace: ffi::video_colorspace_VIDEO_CS_709,
        };
        ffi::obs_output_set_video_conversion(o.output, &conv);
        let aconv = ffi::audio_convert_info {
            samples_per_sec: RATE,
            format: ffi::audio_format_AUDIO_FORMAT_FLOAT_PLANAR,
            speakers: ffi::speaker_layout_SPEAKERS_STEREO,
            allow_clipping: false,
        };
        ffi::obs_output_set_audio_conversion(o.output, &aconv);
        o.width.store(width, Ordering::Relaxed);
        o.height.store(height, Ordering::Relaxed);

        let fmt = OutputFormat {
            width,
            height,
            fps,
            sample_rate: RATE,
        };
        // (An output that waited for the IDN Node: on the network now, or why it can't be.)
        let preview = cfg.preview;
        let later = move |r: Result<Arc<Output>, String>| match r {
            Ok(out) => crate::panel::note(preview, Some(&out), None),
            Err(e) => crate::panel::note(preview, None, Some(e)),
        };
        let started = match o.side.start(&cfg, fmt, later) {
            Ok(s) => s,
            Err(e) => {
                say_why(o, &e);
                crate::panel::note(o.side.is_preview(), None, Some(e));
                return false;
            }
        };
        match &started {
            Started::Sending(out) => crate::panel::note(preview, Some(out), None),
            Started::Waiting(why) => crate::panel::note_waiting(preview, why),
        }
        if !ffi::obs_output_begin_data_capture(o.output, 0) {
            o.side.abort();
            let why = "OBS didn't start giving its picture and sound";
            say_why(o, why);
            crate::panel::note(o.side.is_preview(), None, Some(why.into()));
            return false;
        }
    }
    true
}

unsafe extern "C" fn stop(data: *mut c_void, _ts: u64) {
    // SAFETY: `data` is null or the output from `create`, alive until `destroy`.
    let o = unsafe { object::<IdnOutput>(data) };
    on("IDN Output: stop", o, (), |o| {
        // SAFETY: our output, on OBS's UI thread.
        unsafe { ffi::obs_output_end_data_capture(o.output) };
        o.side.stop();
    });
    // (Apart: the panel is told also after a fault in the stop.)
    on("IDN Output: stopped", o, (), |o| {
        crate::panel::note(o.side.is_preview(), None, None);
    });
}

unsafe extern "C" fn raw_video(data: *mut c_void, frame: *mut ffi::video_data) {
    // SAFETY: `data` is null or the output from `create`, alive until `destroy`.
    let o = unsafe { object::<IdnOutput>(data) };
    // SAFETY: null or OBS's frame for this call.
    let Some(f) = (unsafe { frame.as_ref() }) else {
        return;
    };
    on("IDN Output: raw_video", o, (), |o| picture(o, f));
}

/// One of OBS's pictures to the network.
fn picture(o: &IdnOutput, f: &ffi::video_data) {
    if f.data[0].is_null() || f.data[1].is_null() || f.data[2].is_null() {
        return;
    }
    let (w, h) = (
        o.width.load(Ordering::Relaxed),
        o.height.load(Ordering::Relaxed),
    );
    // I422: luma w×h, chroma (w/2)×h, in OBS's strided buffers.
    let plane = |i: usize, pw: u32| {
        let stride = f.linesize[i];
        let len = if h == 0 {
            0
        } else {
            stride as usize * (h as usize - 1) + pw as usize
        };
        // SAFETY: OBS converts to I422 at the size set in `start` (before capture began):
        // `h` rows of `linesize` bytes per plane, each row at least `pw` wide, so the last
        // row's `pw` bytes end the plane at the latest.
        let data = unsafe { std::slice::from_raw_parts(f.data[i], len) };
        PlaneRef { data, stride }
    };
    let cw = w.div_ceil(2);
    let planes = [plane(0, w), plane(1, cw), plane(2, cw)];
    o.side.video(&VideoFrame::new(
        w,
        h,
        f.timestamp,
        FrameFormat::sdr(PixelFormat::I422, ColorSpace::Bt709, Range::Partial),
        &planes,
    ));
}

unsafe extern "C" fn raw_audio(data: *mut c_void, frames: *mut ffi::audio_data) {
    // SAFETY: `data` is null or the output from `create`, alive until `destroy`.
    let o = unsafe { object::<IdnOutput>(data) };
    // SAFETY: null or OBS's sound for this call.
    let Some(a) = (unsafe { frames.as_ref() }) else {
        return;
    };
    on("IDN Output: raw_audio", o, (), |o| sound(o, a));
}

/// One of OBS's blocks of sound to the network.
fn sound(o: &IdnOutput, a: &ffi::audio_data) {
    let n = a.frames as usize;
    if n == 0 || a.data[0].is_null() {
        return;
    }
    // Planar float, as asked for: one channel per plane.
    let mut channels = Vec::with_capacity(2);
    for plane in a.data.iter().take(2) {
        if plane.is_null() {
            break;
        }
        // SAFETY: planar float, as asked for in `start`: each non-null plane holds `frames`
        // samples.
        let s = unsafe { std::slice::from_raw_parts(*plane as *const f32, n) };
        channels.push(s.to_vec());
    }
    o.side.audio(a.timestamp, channels);
}

unsafe extern "C" fn get_dropped_frames(data: *mut c_void) -> i32 {
    // SAFETY: `data` is null or the output from `create`, alive until `destroy`.
    let o = unsafe { object::<IdnOutput>(data) };
    on("IDN Output: get_dropped_frames", o, 0, |o| o.side.dropped())
}
