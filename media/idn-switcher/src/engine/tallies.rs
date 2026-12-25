//! Tally: what is on air and on preview, told to the sources.

use super::*;

impl SlotLink {
    /// Whether its pictures may be smaller than its source's own: a network input asked for
    /// at its tile's size, or whole only just now.
    pub(super) fn small(&self) -> bool {
        self.input_cfg.get().is_some()
            && self
                .whole_since
                .lock_ok()
                .is_none_or(|t| t.elapsed() < WHOLE_SETTLES)
    }
}

/// Tally to the sources, the size each is wanted at, and which inputs are in use (§S.3),
/// all from this frame's [`Usage`]: in a scene on program, preview or a mix (hidden layers
/// too: shown, they are ready at once), on the multiview while it is drawn, a stinger's
/// clip or a luma wipe's pattern, recorded, heard, soloed, a camera moved over its own
/// connection, or kept active. Red for what is on air (a stinger's clip and the source it
/// brings in too, while it runs), green for what preview shows.
pub(super) fn tally(inputs: &BTreeMap<u32, Arc<Slot>>, usage: &Usage) {
    let now = Instant::now();
    for (id, slot) in inputs {
        let full = usage.held.contains(id);
        let used = full || usage.tiles.contains_key(id);
        if used {
            let was = slot.link.used_at.lock_ok().replace(now);
            // Coming into use (not used in the frames just before): its worker, asleep
            // while it was unused, wakes to connect.
            if was.is_none_or(|t| now.saturating_duration_since(t) > Duration::from_millis(500)) {
                slot.link.use_changed.notify_all();
            }
        }
        let input = slot.link.input.lock_ok().clone();
        let Some(input) = input else {
            // Not a network input: in use or not is all there is to say.
            if slot.link.input_cfg.get().is_none() {
                slot.link.active.store(used, Ordering::Relaxed);
            }
            continue;
        };
        let program = usage.on_air.contains(id);
        let preview = usage.on_preview.contains(id);
        // The size it is needed at: full wherever it may be shown at the program's size;
        // its tile's when the multiview is all that shows it.
        let size = if full {
            None
        } else {
            Some(usage.tiles.get(id).copied().unwrap_or((640, 360)))
        };
        let now = (program, preview, size);
        let mut told = slot.link.told.lock_ok();
        if *told != Some(now) {
            input.set_tally(program, preview);
            if told.is_none_or(|t| t.2 != size) {
                input.set_max_size(size);
                *slot.link.whole_since.lock_ok() = size.is_none().then(Instant::now);
            }
            *told = Some(now);
        }
    }
}

/// The tally message other programs follow (§S.23): what is on air, program and preview
/// by label, and every input's label (a mixer's audio follows video, §M.12). One element;
/// lists one label a line (`&#10;`). `on_air` by the one rule ([`on_air_and_preview`]).
pub(super) fn tally_xml(
    s: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    on_air: &std::collections::BTreeSet<u32>,
) -> String {
    use idn_open_protocol::control::escape_attr;
    let label = |id: u32| {
        inputs.get(&id).map_or(String::new(), |sl| {
            escape_attr(&sl.label.lock_ok().replace(['\n', '\r'], " "))
        })
    };
    let list =
        |ids: &mut dyn Iterator<Item = u32>| ids.map(label).collect::<Vec<_>>().join("&#10;");
    format!(
        "<idn_tally program=\"{}\" preview=\"{}\" on_air=\"{}\" inputs=\"{}\"/>",
        s.program.map(label).unwrap_or_default(),
        s.preview.map(label).unwrap_or_default(),
        list(&mut on_air.iter().copied()),
        list(&mut inputs.keys().copied()),
    )
}

/// A picture with alpha as it keys: over black (a keyed input's tile in the multiview
/// shows what stays, not what the key took out).
pub(super) fn over_black(mut f: Frame) -> Frame {
    let Some(a) = f.a.take() else {
        return f;
    };
    let (w, h) = (f.width, f.height);
    let cw = Frame::chroma_width(w);
    let [fy, fcb, fcr] = f.planes_mut();
    for (i, y) in fy.iter_mut().enumerate() {
        *y = (16 + (*y as u32).saturating_sub(16) * a[i] as u32 / 255) as u8;
    }
    for row in 0..h {
        for c in 0..cw {
            let k = (a[row * w + 2 * c] as i32 + a[row * w + (2 * c + 1).min(w - 1)] as i32) / 2;
            for p in [&mut fcb[row * cw + c], &mut fcr[row * cw + c]] {
                *p = (128 + (*p as i32 - 128) * k / 255) as u8;
            }
        }
    }
    f
}

/// A scene thumbnail's inputs' size while it is asked for.
pub(super) const THUMB: (usize, usize) = (320, 180);
