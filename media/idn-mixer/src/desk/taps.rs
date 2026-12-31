//! The desk's sound listened to beside its outputs: the EQ analyzer, feedback detection, the
//! IEM flow and exports.

use super::*;

impl Desk {
    /// A channel (from 0) asked for from the EQ analyzer, which listens to up to
    /// [`ANALYZERS`] at once and to each until it hasn't been asked for in
    /// [`ANALYZER_KEEP_S`]; none: it stops listening to all. Returns whether that changed
    /// (a channel that joins starts with an empty scope).
    pub fn set_analyze(&mut self, ch: Option<usize>) -> bool {
        match ch {
            Some(ch) => self.metering.analyzers.ask(ch),
            None => self.metering.analyzers.stop(),
        }
    }

    /// Channel `ch`'s (from 0) last [`SCOPE`] processed samples, oldest first; none while
    /// the EQ analyzer doesn't listen to it ([`Desk::set_analyze`]).
    pub fn scope(&self, ch: usize) -> Option<Vec<f32>> {
        let mut v = Vec::with_capacity(SCOPE);
        self.scope_into(ch, &mut v).then_some(v)
    }

    /// [`Desk::scope`] into `out` (made by the caller before it takes the desk, with room
    /// for [`SCOPE`]); `false`: not listened to, `out` empty.
    pub fn scope_into(&self, ch: usize, out: &mut Vec<f32>) -> bool {
        self.metering.analyzers.scope_into(ch, out)
    }

    /// Feedback detection (§M.31): bus strip `k`'s samples written since it was watched
    /// (0 while it isn't).
    pub fn feedback_written(&self, k: usize) -> u64 {
        self.metering.fb_written.get(k).copied().unwrap_or(0)
    }

    /// Bus strip `k`'s last samples after its fader (its two sides' mean), oldest first,
    /// into `out` (a frame's length, [`crate::feedback::frame_len`]): copied, nothing made.
    pub fn feedback_frame(&self, k: usize, out: &mut [f32]) {
        let Some(ring) = self.metering.fb_ring.get(k) else {
            return;
        };
        let at = self.metering.fb_at[k];
        let n = ring.len();
        if out.len() != n {
            return;
        }
        out[..n - at].copy_from_slice(&ring[at..]);
        out[n - at..].copy_from_slice(&ring[..at]);
    }

    /// Bus strip `k`'s peak meter after its fader (the louder side), as a gain.
    pub fn feedback_peak(&self, k: usize) -> f32 {
        let first = bus_strip(k).1;
        let side = |j: usize| self.metering.meters.outputs.get(j).map_or(0.0, |m| m.peak);
        side(first).max(side(first + 1))
    }

    /// Bus strip `k`'s feedback notches (§M.31), by place: (Hz, depth dB), each `q` wide.
    /// They glide in and out on the clock thread.
    pub fn set_feedback_notches(
        &mut self,
        k: usize,
        targets: &[Option<(f32, f32)>; crate::feedback::MAX_NOTCHES],
        q: f32,
    ) {
        if let Some(st) = self.bus_state_mut(k) {
            st.notch.set(targets, q);
        }
    }

    /// Bus strip `k`'s feedback notches as they play now: (Hz, cut dB) by place.
    pub fn feedback_notches(&self, k: usize) -> [(f32, f32); crate::feedback::MAX_NOTCHES] {
        self.bus_state(k)
            .map_or([(0.0, 0.0); crate::feedback::MAX_NOTCHES], |st| {
                st.notch.now()
            })
    }

    /// The channels in the IEM flow (§M.26), from 0, in order.
    pub fn iem_channels(&self) -> Arc<Vec<usize>> {
        self.patching.iem.clone()
    }

    /// The last block for an export (§M.33): bus channel `j` (the output patch's `bus:J`
    /// numbers, from 0: main L/R are 0 and 1, aux `k`'s 2k and 2k + 1), or `None` past
    /// the last.
    pub fn export_bus(&self, j: usize) -> Option<&[f32]> {
        self.bus.buses.get(j).map(|b| &b[..self.block.min(b.len())])
    }

    /// The last block of channel `i` (from 0) after its processing, fader and mute, for
    /// an export's stems; `None` for a channel parked or not run this block (a desk at
    /// rest: every input silent for a while), whose buffer may hold an older block.
    pub fn export_stem(&self, i: usize) -> Option<&[f32]> {
        let resting = self.rest.quiet_blocks >= self.rest_after;
        self.chans
            .direct
            .get(i)
            .filter(|_| !resting && self.active(i))
            .map(|b| &b[..self.block.min(b.len())])
    }

    /// How many channels the IEM flow has now.
    pub fn iem_len(&self) -> usize {
        self.patching.iem.len()
    }

    /// Whether the last block's IEM channels, as [`iem_tap`](Self::iem_tap) gives them, are
    /// exactly silent, on a desk that isn't at rest.
    pub(super) fn iem_silent(&self) -> bool {
        let quiet_tb = self
            .patching
            .iem_talkback
            .filter(|_| !self.settings.talkback.on);
        self.patching
            .iem
            .iter()
            .filter(|&&i| quiet_tb != Some(i) && self.active(i))
            .filter_map(|&i| self.chans.pre.get(i))
            .all(|p| p.iter().all(|&v| v == 0.0))
    }

    /// The last block's IEM channels (§M.26): each after its processing and inserts,
    /// before its fader, mute and automix (the talkback's tap), into `out` (one buffer a
    /// channel, kept between calls). Which channels they are.
    pub fn iem_tap(&self, out: &mut Vec<Vec<f32>>) -> Arc<Vec<usize>> {
        out.resize_with(self.patching.iem.len(), Vec::new);
        // At rest (every input silent for 10 s) the chains didn't run: silence.
        let resting = self.rest.quiet_blocks >= self.rest_after;
        // The talkback microphone's lane (§M.28): silent while talkback is off.
        let quiet_tb = self
            .patching
            .iem_talkback
            .filter(|_| !self.settings.talkback.on);
        for (o, &i) in out.iter_mut().zip(self.patching.iem.iter()) {
            o.clear();
            if quiet_tb == Some(i) {
                o.resize(self.block, 0.0);
                continue;
            }
            match self.chans.pre.get(i) {
                // A channel parked or never run this block: its buffer may hold an old
                // block (silence instead).
                Some(p) if !resting && self.active(i) => o.extend_from_slice(p),
                _ => o.resize(self.block, 0.0),
            }
        }
        self.patching.iem.clone()
    }
}
