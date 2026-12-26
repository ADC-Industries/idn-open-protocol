//! An output's own thread: each frame sent is checked, encoded and handed to the sender,
//! and its state reported to the Node.

use super::*;

pub(super) fn worker(shared: Arc<Shared>, sender: Arc<Sender>, cfg: OutputConfig) {
    let _stop_on_panic = StopOnPanic(&shared);
    let mut st = WorkerState::default();
    loop {
        let item = {
            let mut slot = shared.slot.lock_ok();
            loop {
                if shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(f) = slot.take() {
                    break f;
                }
                slot = shared
                    .ready
                    .wait(slot)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        // A frame whose conversion panics (a bug) is dropped and logged; the output keeps
        // running: drop frames, never stall.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            process(&shared, &sender, &cfg, &mut st, item)
        }));
        if r.is_err() {
            st.last = None;
            st.last16 = None;
            crate::log::log(&format!(
                "output {}: dropped a frame: conversion failed (internal error)",
                cfg.name
            ));
        }
    }
}

/// Converts one handed-over frame (and its audio) and offers it to the receivers.
pub(super) fn process(
    shared: &Shared,
    sender: &Sender,
    cfg: &OutputConfig,
    st: &mut WorkerState,
    item: (VideoFrame, Instant, usize),
) {
    let (mut frame, handed_over, carried) = item;
    let format = *shared.format.lock_ok();
    let (fourcc, frame_dur) = (format.fourcc(), format.frame_dur() as i64);
    let timecode = frame.timecode.unwrap_or_else(|| {
        clock_tc(
            shared.clock.at(handed_over),
            st.expected,
            frame_dur / 2,
            frame_dur / 8,
        )
    });
    st.expected = Some(timecode + frame_dur);
    // The site clock's tag (§C.3), for the picture and the sound with it.
    let clock = clock_tag();
    // Audio carried over from replaced frames starts before this frame: it goes out
    // on its own, its timecode moved back by the carried samples, so every sample
    // keeps its time (the first sample of a frame's own audio is at the frame's
    // timecode).
    if carried > 0
        && let Some(a) = frame.audio.take()
    {
        // Its timestamp too: with the site clock's tag receivers play it by that time,
        // and at the frame's own it read as up to a second later than it was (lanes
        // correcting without end).
        let back = carried as i64 * 10_000_000 / a.sample_rate.max(1) as i64;
        sender.send(MediaFrame {
            fourcc,
            frame_rate: format.frame_rate,
            timecode: timecode - back,
            audio: a.channels,
            sample_rate: a.sample_rate,
            timestamp: frame.timestamp.unwrap_or_else(now_100ns) - back,
            metadata: clock.clone(),
            ..Default::default()
        });
    }
    let (w, h) = (frame.width, frame.height);
    // 16-bit Y'CbCr: 4:2:2 (P216) or 4:2:0 (P016, sent as SHQ0).
    let precise16 = match &frame.pixels {
        Pixels::P216(d) => Some((d, Fourcc::Shq2)),
        Pixels::P016(d) => Some((d, Fourcc::Shq0)),
        Pixels::Rgba { .. } => None,
    };
    if let Some((data, layout)) = precise16 {
        *shared.layout.lock_ok() = Some(layout);
        if st.rests(sender, (w, h, layout)) && !st.is_last16(data, w, h, layout) {
            shared.rested.fetch_add(1, Ordering::Relaxed);
            let stamps = (timecode, frame.timestamp.unwrap_or_else(now_100ns));
            sound_alone(sender, &format, frame.audio, stamps, clock);
            return;
        }
        let (planes, precise, same) = st.precise_planes(data, w, h, layout);
        st.made = Some((w, h, layout));
        if same {
            shared.repeated.fetch_add(1, Ordering::Relaxed);
        }
        let (audio, sample_rate) = match frame.audio {
            Some(a) => (a.channels, a.sample_rate),
            None => (Vec::new(), 48_000),
        };
        sender.send(MediaFrame {
            fourcc: layout,
            width: frame.width,
            height: frame.height,
            planes,
            frame_rate: format.frame_rate,
            audio,
            sample_rate,
            timecode,
            timestamp: frame.timestamp.unwrap_or_else(now_100ns),
            metadata: clock,
            content_id: Some(st.content_id),
            precise: Some(precise),
            ..Default::default()
        });
        return;
    }
    // RGBA (or BGRA) from here.
    let Pixels::Rgba {
        data: rgba,
        stride,
        alpha,
        bgr,
    } = &frame.pixels
    else {
        unreachable!("16-bit pictures were sent above");
    };
    let (stride, alpha, bgr) = (*stride, *alpha, *bgr);
    st.last16 = None;
    // Identical to the previous frame? Then reuse its planes and encoded payload.
    let same = st.last.as_ref().filter(|l| {
        l.width == w
            && l.height == h
            && l.stride == stride
            && l.alpha == alpha
            && l.layout == fourcc
            && l.bgr == bgr
            && (Arc::ptr_eq(&l.rgba, rgba) || *l.rgba == **rgba)
    });
    let planes = if let Some(l) = same {
        shared.repeated.fetch_add(1, Ordering::Relaxed);
        l.planes.clone()
    } else if st.rests(sender, (w, h, fourcc)) {
        // Nothing takes it: not converted (it was, every picture, for nobody).
        *shared.layout.lock_ok() = Some(fourcc);
        shared.rested.fetch_add(1, Ordering::Relaxed);
        let stamps = (timecode, frame.timestamp.unwrap_or_else(now_100ns));
        sound_alone(sender, &format, frame.audio, stamps, clock);
        return;
    } else {
        st.content_id += 1;
        // (A screen's BGRx as it is: the converter's red and blue weights swapped.)
        let convert = if bgr {
            crate::color::bgra_to_planes
        } else {
            rgba_to_planes
        };
        let p = Arc::new(convert(rgba, w, h, stride, fourcc, alpha, &cfg.color));
        let last = st.last.replace(LastFrame {
            rgba: rgba.clone(),
            width: w,
            height: h,
            stride,
            alpha,
            layout: fourcc,
            bgr,
            planes: p.clone(),
        });
        // The replaced picture's memory for the next one's, once nothing sends it still.
        if let Some(planes) = last.and_then(|l| Arc::try_unwrap(l.planes).ok()) {
            planes.into_iter().for_each(Plane::recycle);
        }
        st.made = Some((w, h, fourcc));
        p
    };
    *shared.layout.lock_ok() = Some(fourcc);
    let (audio, sample_rate) = match frame.audio {
        Some(a) => (a.channels, a.sample_rate),
        None => (Vec::new(), 48_000),
    };
    sender.send(MediaFrame {
        fourcc,
        width: frame.width,
        height: frame.height,
        planes,
        frame_rate: format.frame_rate,
        audio,
        sample_rate,
        timecode,
        timestamp: frame.timestamp.unwrap_or_else(now_100ns),
        metadata: clock,
        content_id: Some(st.content_id),
        ..Default::default()
    });
}

/// The sound of a picture that isn't sent, stamped as it (timecode, timestamp).
fn sound_alone(
    sender: &Sender,
    format: &LiveFormat,
    audio: Option<AudioBlock>,
    (timecode, timestamp): (i64, i64),
    clock: Option<String>,
) {
    if let Some(a) = audio {
        sender.send(MediaFrame {
            fourcc: format.fourcc(),
            frame_rate: format.frame_rate,
            audio: a.channels,
            sample_rate: a.sample_rate,
            timecode,
            timestamp,
            metadata: clock,
            ..Default::default()
        });
    }
}

impl WorkerState {
    /// Whether a new picture of this `shape` needn't be made planar: nothing takes pictures,
    /// nor is a connection about to, and one of this shape was made (the first always is).
    fn rests(&self, sender: &Sender, shape: (usize, usize, Fourcc)) -> bool {
        self.made == Some(shape) && !sender.pictures_awaited()
    }

    /// Whether this 16-bit picture is the one last made planar.
    fn is_last16(&self, data: &Arc<[u16]>, w: usize, h: usize, layout: Fourcc) -> bool {
        self.last16.as_ref().is_some_and(|l| {
            l.width == w
                && l.height == h
                && l.layout == layout
                && (Arc::ptr_eq(&l.data, data) || *l.data == **data)
        })
    }

    /// A 16-bit picture's planes at 8 bits and at 16, and whether it is the one sent
    /// before: its planes and its content id then stay, so it isn't encoded again. (Every
    /// one was taken as new, a still picture encoded at the full rate.)
    #[allow(clippy::type_complexity)]
    fn precise_planes(
        &mut self,
        data: &Arc<[u16]>,
        w: usize,
        h: usize,
        layout: Fourcc,
    ) -> (Arc<Vec<Plane>>, Arc<Vec<crate::shq::Plane16>>, bool) {
        self.last = None;
        if self.is_last16(data, w, h, layout)
            && let Some(l) = &self.last16
        {
            return (l.planes.clone(), l.precise.clone(), true);
        }
        self.content_id += 1;
        let chroma_rows = if layout == Fourcc::Shq0 {
            h.div_ceil(2)
        } else {
            h
        };
        let precise = Arc::new(planes16(data, w, h, chroma_rows));
        let planes: Arc<Vec<Plane>> =
            Arc::new(precise.iter().map(crate::shq::Plane16::to_8bit).collect());
        self.last16 = Some(Last16 {
            data: data.clone(),
            width: w,
            height: h,
            layout,
            planes: planes.clone(),
            precise: precise.clone(),
        });
        (planes, precise, false)
    }
}

/// Updates an output's monitor properties once a second (§E.5.1) until it stops.
pub(super) fn report_status(
    shared: &Shared,
    sender: &Sender,
    props: &Mutex<std::collections::BTreeMap<String, String>>,
) {
    // `replaced` is loaded first: it never exceeds `submitted`, which only grows, so the
    // difference can't underflow when a send lands between the two loads.
    let processed = || {
        let replaced = shared.replaced.load(Ordering::Relaxed);
        shared
            .submitted
            .load(Ordering::Relaxed)
            .saturating_sub(replaced)
    };
    let (mut at, mut last) = (std::time::Instant::now(), processed());
    while !shared.stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let dt = at.elapsed().as_secs_f64();
        if dt < 1.0 {
            continue;
        }
        let now = processed();
        let fps = now.saturating_sub(last) as f64 / dt;
        (at, last) = (std::time::Instant::now(), now);
        let st = sender.status();
        let (w, h) = *shared.size.lock_ok();
        let format = *shared.format.lock_ok();
        let b = |v: bool| v.to_string();
        let mut p = props.lock_ok();
        for (k, v) in [
            (
                "connection-state",
                if st.receivers > 0 {
                    "connected"
                } else {
                    "disconnected"
                }
                .to_owned(),
            ),
            ("connected-receivers", st.receivers.to_string()),
            ("video-resolution", format!("{w}x{h}")),
            ("video-codec", codec_property(shared)),
            ("video-has-alpha", b(format.alpha)),
            (
                "video-frame-rate",
                format!("{}/{}", format.frame_rate.0, format.frame_rate.1),
            ),
            ("audio-present", b(st.sent.2 > 0)),
            ("tally-on-program", b(st.on_program)),
            ("tally-on-preview", b(st.on_preview)),
            ("video-frames-sent", st.sent.0.to_string()),
            ("video-bytes-sent", st.sent.1.to_string()),
            ("audio-frames-sent", st.sent.2.to_string()),
            ("audio-bytes-sent", st.sent.3.to_string()),
            ("metadata-frames-sent", st.metadata_sent.0.to_string()),
            ("metadata-bytes-sent", st.metadata_sent.1.to_string()),
            ("x-idn-fps", format!("{fps:.2}")),
            ("x-idn-receivers-encrypted", st.encrypted.to_string()),
            ("x-idn-frames-skipped", st.skipped.to_string()),
            // Same-machine pictures (§E.26): receivers on the ring, and the encoding done.
            ("x-idn-machine-receivers", st.machine_readers.to_string()),
            ("x-idn-gpu-receivers", st.gpu_readers.to_string()),
            ("x-idn-shq-encodes", st.shq_encodes.to_string()),
            ("x-idn-codec-encoders", st.codec_encoders.to_string()),
        ] {
            p.insert(k.to_owned(), v);
        }
    }
}

/// The `video-codec` monitor property (§E.5.1): the layout pictures last went out in
/// (`shq2`, `shq7`, `shq0` for P016, a `send_planes` frame's own), before the first the
/// output's own.
pub(super) fn codec_property(shared: &Shared) -> String {
    let own = shared.format.lock_ok().fourcc();
    let layout = shared.layout.lock_ok().unwrap_or(own);
    String::from_utf8_lossy(&layout.bytes()).to_lowercase()
}

/// Audio the wire can carry: 1–256 channels of equal length, 1 sample to 1 s (at most
/// [`crate::media::MAX_AUDIO_SAMPLES`], which receivers accept), a rate receivers play
/// ([`crate::media::AUDIO_RATES`]; any rate but 0 was sent, and every
/// IDN receiver dropped it without the sender knowing), and no more samples in all than
/// receivers decode ([`crate::media::MAX_AUDIO_TOTAL`]): a bigger block would be dropped
/// by every receiver as a bad length, and the sender would never know.
pub(super) fn check_audio(a: &AudioBlock) -> Result<(), SendError> {
    let n = a.channels.first().map_or(0, |c| c.len());
    let bad = if a.channels.is_empty() || a.channels.len() > 256 {
        Some(format!("{} channels (1 to 256)", a.channels.len()))
    } else if a.channels.iter().any(|c| c.len() != n) {
        Some("channels of different lengths".into())
    } else if !crate::media::AUDIO_RATES.contains(&a.sample_rate) {
        Some(format!(
            "{} Hz (receivers play {} to {} Hz)",
            a.sample_rate,
            crate::media::AUDIO_RATES.start(),
            crate::media::AUDIO_RATES.end()
        ))
    } else if n == 0 || n > (a.sample_rate as usize).min(crate::media::MAX_AUDIO_SAMPLES) {
        Some(format!("{n} samples at {} Hz", a.sample_rate))
    } else if a.channels.len() * n > crate::media::MAX_AUDIO_TOTAL {
        Some(format!(
            "{} channels of {n} samples (at most {} samples in all per block; send shorter blocks)",
            a.channels.len(),
            crate::media::MAX_AUDIO_TOTAL
        ))
    } else {
        None
    };
    bad.map_or(Ok(()), |m| Err(SendError::BadAudio(m)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16-bit picture sent again, as the same buffer or as an equal one, keeps its planes
    /// and its content id; another picture, layout or size gets a new one.
    #[test]
    fn a_repeated_16_bit_picture_keeps_its_id() {
        let mut st = WorkerState::default();
        let picture = |v: u16| -> Arc<[u16]> { vec![v; 4 * 2 * 2].into() };
        let a = picture(100 << 8);
        let (planes, precise, same) = st.precise_planes(&a, 4, 2, Fourcc::Shq2);
        assert!(!same);
        assert_eq!((planes.len(), precise.len(), st.content_id), (3, 3, 1));
        for again in [a.clone(), picture(100 << 8)] {
            let (p8, p16, same) = st.precise_planes(&again, 4, 2, Fourcc::Shq2);
            assert!(same);
            assert!(Arc::ptr_eq(&p8, &planes) && Arc::ptr_eq(&p16, &precise));
            assert_eq!(st.content_id, 1);
        }
        // (The low byte counts: it is sent.)
        let b = picture((100 << 8) + 1);
        assert!(!st.precise_planes(&b, 4, 2, Fourcc::Shq2).2);
        assert_eq!(st.content_id, 2);
        assert!(!st.precise_planes(&b, 4, 2, Fourcc::Shq0).2);
        assert!(!st.precise_planes(&b, 2, 4, Fourcc::Shq0).2);
        assert_eq!(st.content_id, 4);
    }
}
