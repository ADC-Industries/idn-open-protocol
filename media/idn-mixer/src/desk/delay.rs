//! The desk's delay lines at work: one line, a stage of insert chains' and a set of
//! channels' that stay in line with one.

use super::*;

impl Delay {
    /// A delay line for a desk at `hz`, its ring not made yet (nothing allocated).
    pub(super) fn new(hz: u32) -> Delay {
        Delay {
            hz,
            buf: Vec::new(),
            pos: 0,
            cap: 0,
            used: 0,
            len: 0,
            from: 0,
            fade: 0,
        }
    }

    /// 2 ms at the desk's rate.
    pub(super) fn fade_len(&self) -> usize {
        (self.hz / 500) as usize
    }

    /// The ring a delay of up to `need - 1` samples grows to.
    fn ring_for(&self, need: usize) -> usize {
        // At least the suppression's line-up at the desk's rate from the first block, so
        // turning it on doesn't grow every channel's ring on the clock thread (
        // 960 fit 1024 at 48 kHz, not 1370 at 44.1 or 2400 at 96).
        let least = (idn_dsp::denoise::latency(self.hz) + 1)
            .next_power_of_two()
            .max(1024);
        need.next_power_of_two().max(least)
    }

    /// A delay line at `hz` with its ring made now for delays up to `most` samples.
    pub(super) fn with_room(hz: u32, most: usize) -> Delay {
        let mut d = Delay::new(hz);
        d.reserve(most);
        d
    }

    /// Room made for delays up to `most` samples, the sound so far kept; nothing when there
    /// is room. (Not for the clock thread: that takes a ring made before,
    /// [`reserve_from`](Self::reserve_from).)
    pub(super) fn reserve(&mut self, most: usize) {
        self.reserve_from(most, &mut Rings::default());
    }

    /// The ring's length for delays up to `most` samples, when it is shorter now.
    pub(super) fn short_for(&self, most: usize) -> Option<usize> {
        let want = self.ring_for(most.saturating_add(1));
        (self.buf.len() < want).then_some(want)
    }

    /// As [`reserve`](Self::reserve), the longer ring taken from `rings` and the old one
    /// left there.
    pub(super) fn reserve_from(&mut self, most: usize, rings: &mut Rings) {
        let Some(want) = self.short_for(most) else {
            return;
        };
        let n = self.buf.len();
        let mut buf = rings.take(want);
        // The last `cap` samples (all that is read), the oldest first.
        let keep = self.cap;
        for k in 0..keep {
            buf[want - keep + k] = self.buf[(self.pos + n - keep + k) & (n - 1)];
        }
        rings.give(std::mem::replace(&mut self.buf, buf));
        self.pos = 0;
        self.used = keep;
    }

    /// As a new delay line (silent, its first block next), its ring kept: a strip waking
    /// afresh on the clock thread makes and frees nothing.
    pub(super) fn restart(&mut self) {
        (self.cap, self.len, self.from, self.fade) = (0, 0, 0, 0);
    }

    pub(super) fn run(&mut self, x: &mut [f32], len: usize) {
        if self.cap == 0 {
            // Its first block: nothing before it to fade from (a set delay from the start).
            (self.len, self.from, self.fade) = (len, len, 0);
        } else if len != self.len {
            // (Mid-fade: from the length being faded to.)
            self.from = self.len;
            self.len = len;
            self.fade = self.fade_len();
        }
        // (Run at 0 too, so the samples a longer delay needs are there when it comes.)
        let need = self.len.max(self.from) + 1;
        if self.cap < need {
            self.grow(need);
        }
        let mask = self.buf.len() - 1;
        self.used = (self.used + x.len()).min(self.buf.len());
        if self.len == 0 && self.fade == 0 && x.len() <= self.buf.len() {
            // No delay and no fade (most lines, most of the time): the sound stays as it
            // is, and is only kept, in one piece or two.
            let (a, b) = x.split_at(x.len().min(self.buf.len() - self.pos));
            self.buf[self.pos..self.pos + a.len()].copy_from_slice(a);
            self.buf[..b.len()].copy_from_slice(b);
            self.pos = (self.pos + x.len()) & mask;
            return;
        }
        let fade_len = self.fade_len();
        for v in x {
            self.buf[self.pos] = *v;
            let to = self.buf[(self.pos + self.buf.len() - self.len) & mask];
            *v = if self.fade > 0 {
                let from = self.buf[(self.pos + self.buf.len() - self.from) & mask];
                let n = fade_len.max(self.fade).max(1);
                let t = (n - self.fade) as f32 / n as f32;
                self.fade -= 1;
                from + (to - from) * t
            } else {
                to
            };
            self.pos = (self.pos + 1) & mask;
        }
    }

    /// A longer ring, the samples so far kept in order (only when a delay grows): what
    /// lies further back than the old one held is silence.
    fn grow(&mut self, need: usize) {
        let cap = self.ring_for(need);
        let old = self.cap;
        let n = self.buf.len();
        if n < cap {
            // No room made ready: a longer ring made here.
            let mut buf = vec![0.0f32; cap];
            // The oldest sample kept first.
            for k in 0..old {
                buf[cap - old + k] = self.buf[(self.pos + n - old + k) & (n - 1)];
            }
            self.buf = buf;
            self.pos = 0;
            self.used = old;
        } else {
            // Room made ready: what lies further back than the last `old` samples silenced,
            // where it isn't yet. (The whole ring was, of every channel in one block, when a
            // plugin with a long delay came.)
            let mask = n - 1;
            for back in old + 1..=self.used {
                self.buf[(self.pos + n - back) & mask] = 0.0;
            }
            self.used = self.used.min(old);
        }
        self.cap = cap;
    }
}

impl Stage {
    /// A stage of `strips` strips for a desk at `hz` of `block` samples a block. (Its delay
    /// lines' rings come with the first plugins: [`stage_room`].)
    pub(super) fn new(hz: u32, strips: usize, block: usize) -> Stage {
        let slots = 2 * strips;
        Stage {
            hz,
            prev: vec![vec![0.0; block]; slots],
            dry: vec![Delay::new(hz); slots],
            delay: vec![Delay::new(hz); slots],
            wet: vec![Wet::default(); slots],
        }
    }
}

impl Wet {
    /// The way to the dry sound, and the way back: 5 ms at `hz`, in samples.
    pub(super) fn fade_len(hz: u32) -> usize {
        (hz / 200).max(1) as usize
    }

    /// A block: `x` the dry sound, replaced by what is heard. `wet`: the chain's sound of
    /// that same block, if it came; `late`: it was due and didn't. `len`: the fades'
    /// length ([`Wet::fade_len`]).
    pub(super) fn run(&mut self, x: &mut [f32], wet: Option<&[f32]>, late: bool, len: usize) {
        let Some(&dry_last) = x.last() else {
            return;
        };
        match wet {
            Some(_) => self.late = false,
            None if late => {
                if !self.late {
                    (self.carried, self.carry) = (self.over, len);
                }
                (self.late, self.back) = (true, len);
            }
            // (No chain, or one asleep: nothing to come back.)
            None => (self.late, self.back) = (false, 0),
        }
        if self.carry == 0 && (wet.is_none() || self.back == 0) {
            // All of it the one or the other (nearly always).
            self.over = 0.0;
            if let Some(w) = wet {
                x.copy_from_slice(w);
                self.over = x.last().map_or(0.0, |w| w - dry_last);
            }
            return;
        }
        let part = |left: usize| left as f32 / len as f32;
        for (k, v) in x.iter_mut().enumerate() {
            self.carry = self.carry.saturating_sub(1);
            self.over = self.carried * part(self.carry);
            if let Some(w) = wet {
                self.back = self.back.saturating_sub(1);
                self.over += (w[k] - *v) * (1.0 - part(self.back));
            }
            *v += self.over;
        }
    }
}

impl Lag {
    /// For `chans` channels at `hz`, their delay lines made now (they run every block:
    /// made on the clock thread's first before).
    pub(super) fn for_chans(chans: usize, hz: u32) -> Lag {
        Lag {
            hz,
            lines: vec![Delay::with_room(hz, 0); chans],
        }
    }

    /// Room for a lag of up to `most` samples (see [`Delay::reserve_from`]).
    pub(super) fn reserve(&mut self, most: usize, rings: &mut Rings) {
        for d in &mut self.lines {
            d.reserve_from(most, rings);
        }
    }

    pub(super) fn run(&mut self, chans: &mut [Vec<f32>], len: usize) {
        self.lines.resize(chans.len(), Delay::new(self.hz));
        for (d, c) in self.lines.iter_mut().zip(chans) {
            d.run(c, len);
        }
    }
}
