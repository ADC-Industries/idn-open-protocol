//! Pictures and sound from a source on this machine through its shared memory (§E.26)
//! and its GPU ring (§E.27).

use super::*;
#[cfg(feature = "gpu")]
use crate::picture::Depth;

/// Picture `sh` copied out of its slot in the source's GPU ring (§E.27) into a buffer of
/// this input's; `None` when it isn't there, was written over meanwhile, or can't be copied.
/// With 16 bits a sample where the slot has them and the input takes them (`precise`): else
/// rounded to 8 as it is copied.
#[cfg(feature = "gpu")]
fn copy_from_gpu_ring(
    slots: &crate::gpu::GpuSlots,
    control: &crate::machine::Control,
    sh: &crate::machine::Shared,
    precise: bool,
) -> Option<crate::gpu::GpuPicture> {
    let (slot, gseq) = sh.gpu?;
    let takes = if precise {
        Depth::Sixteen
    } else {
        Depth::Eight
    };
    let sizes: Vec<(u32, u32)> = sh
        .planes
        .iter()
        .map(|p| (p.width as u32, p.height as u32))
        .collect();
    let (planes, _) = crate::gpu::slot_layout(&sizes, sh.gpu_depth);
    let stamp = control.gpu_stamp(slot as usize)?;
    let current = || stamp.load(Ordering::Acquire) == gseq * 2;
    if !current() {
        return None;
    }
    let got = slots
        .copy_out(slot as usize, planes, sh.gpu_depth, takes)
        .ok()?;
    current().then_some(got)
}

impl MachineIn {
    /// [`sound_ring_slots`] of the source's.
    pub(super) fn sound_slots(&self) -> usize {
        sound_ring_slots(self.sound.as_ref())
    }
}

/// How many blocks a source's sound ring holds; without one, as few as any ring.
pub(super) fn sound_ring_slots(ring: Option<&crate::machine::Ring>) -> usize {
    ring.map_or(crate::machine::AUDIO_SLOTS, crate::machine::Ring::slots)
}

impl Worker {
    /// Item `seq` of the source's rings (§E.26): a picture (`sound` false) or a block of
    /// sound, handed over as one that came over the connection is. One gone from its slot
    /// (this input fell behind) is counted and dropped.
    pub(super) fn machine_item(&mut self, epoch: u64, sound: bool, seq: u64) {
        let Some(m) = self.session.rings_mut(epoch) else {
            return;
        };
        let (seen, from) = if sound {
            (&mut m.seen.1, m.from.1)
        } else {
            (&mut m.seen.0, m.from.0)
        };
        let before = *seen;
        *seen = before.max(seq);
        // Before the source said it left the connection: it came over the connection.
        let Some(from) = from.filter(|&f| seq >= f) else {
            return;
        };
        // Those between this and the last one: gone before the watcher looked, or (pictures)
        // refused by a full inbox. (A block held until now was looked at so as it came.)
        let gone = seq.saturating_sub(from.max(before + 1)) as usize;
        if sound {
            let held = m.held.as_mut().map(|h| h.blocks.push(seq)).is_some();
            self.count_sound_gone(gone);
            if held {
                return;
            }
        } else {
            self.count_gone(gone);
            if self.passes_over(epoch) {
                return;
            }
        }
        #[cfg(feature = "gpu")]
        let Some(m) = self.session.rings_mut(epoch) else {
            return;
        };
        // The picture ring imported as a GPU buffer, the first time (S2).
        #[cfg(feature = "gpu")]
        if !sound
            && m.host.is_none()
            && let (Some(hand), Some(ring)) = (&self.cfg.gpu, &m.pic)
        {
            let (ptr, len) = ring.memory();
            // SAFETY: the buffer is dropped before the ring (field order), and every
            // copy from it is waited for before the picture is handed over.
            let imported = unsafe { crate::gpu::import_host(&hand.device, ptr, len) };
            let msg = match &imported {
                Ok(Some(_)) => "<- media: the GPU reads pictures from shared memory itself".to_owned(),
                Ok(None) => "<- media: pictures from shared memory copied to the GPU (this GPU can't read it)".to_owned(),
                Err(e) => format!("<- media: pictures from shared memory copied to the GPU ({e})"),
            };
            m.host = Some(imported.ok().flatten());
            self.log(msg);
        }
        let Some(m) = self.session.rings(epoch) else {
            return;
        };
        // (Above 8 bits only when they are decoded so too.)
        let precise = self.precise_now();
        if sound {
            match m
                .sound
                .as_ref()
                .and_then(|r| crate::machine::get_sound_in(r, seq, Some(&self.sound.pool)))
            {
                Some(snd) => self.machine_sound(snd),
                None => self.count_sound_gone(1),
            }
        } else {
            // For an input that draws on the GPU, straight from the ring to the GPU.
            #[cfg(feature = "gpu")]
            if let Some(hand) = &self.cfg.gpu {
                // In the source's GPU ring too (§E.27): from there, its samples not copied
                // here first. When that fails, uploaded below like one that isn't there.
                let there = m
                    .pic
                    .as_ref()
                    .and_then(|r| crate::machine::get_picture_in_gpu_ring(r, seq, precise));
                if let Some(sh) = there {
                    match &m.gpu {
                        Some((slots, control)) => {
                            if let Some(g) = copy_from_gpu_ring(slots, control, &sh, precise) {
                                return self.machine_gpu_picture(epoch, sh, g, "machine (GPU)");
                            }
                            if sh.gpu_only {
                                return self.picture_gone(epoch);
                            }
                        }
                        // That ring isn't open here (another GPU): through memory.
                        None => {
                            let sh = m
                                .pic
                                .as_ref()
                                .and_then(|r| crate::machine::get_picture(r, seq, precise));
                            return match sh {
                                Some(sh) => self.machine_picture(epoch, sh),
                                None => self.picture_gone(epoch),
                            };
                        }
                    }
                }
                let fresh = self.video.uploads.is_none();
                let up = self
                    .video
                    .uploads
                    .get_or_insert_with(|| crate::gpu::Uploads::new(hand));
                let got = m.pic.as_ref().and_then(|r| {
                    let host = m.host.as_ref().and_then(|h| h.as_ref());
                    crate::machine::get_picture_gpu(r, seq, up, host, precise)
                });
                if fresh {
                    self.log("<- media: pictures from shared memory go straight to the GPU");
                }
                match got {
                    Some((sh, Some(g))) => {
                        self.machine_gpu_picture(epoch, sh, g, "machine (upload)")
                    }
                    Some((sh, None)) => self.machine_picture(epoch, sh),
                    None => self.picture_gone(epoch),
                }
                return;
            }
            match m
                .pic
                .as_ref()
                .and_then(|r| crate::machine::get_picture(r, seq, precise))
            {
                Some(sh) => self.machine_picture(epoch, sh),
                None => self.picture_gone(epoch),
            }
        }
    }

    /// Whether the picture about to be copied out of the rings taken `epoch`-th is passed
    /// over for a newer one that waits: with [`InputConfig::skip_late`] always, else once one
    /// was gone from its slot, until the newest is reached. (In their order, each was then the
    /// oldest there, the next to be written over: with copies that take longer than the source
    /// takes from picture to picture every one was lost, and nothing was shown any more.)
    ///
    /// Asked before the copy and never after it: one that is copied is handed over. (Thrown
    /// away for a newer one that came meanwhile, such copies showed nothing either.)
    fn passes_over(&mut self, epoch: u64) -> bool {
        let newer = self.tx.video_waiting.load(Ordering::Relaxed) > 0;
        let skip_late = self.cfg.skip_late;
        let Some(m) = self.session.rings_mut(epoch) else {
            return false;
        };
        if newer && (skip_late || m.behind) {
            self.stat(|s| {
                s.late += 1;
                s.ring.passed += 1;
            });
            return true;
        }
        m.behind &= newer;
        m.copying = Some(Instant::now());
        false
    }

    /// The picture looked for in the rings taken `epoch`-th was gone, or written over as it was
    /// copied, or is only on the source's GPU and not taken there.
    fn picture_gone(&mut self, epoch: u64) {
        if let Some(m) = self.session.rings_mut(epoch) {
            m.behind = true;
        }
        self.copy_over(epoch, false);
        self.count_gone(1);
    }

    /// Counts `n` pictures of the source's rings as gone.
    fn count_gone(&self, n: usize) {
        if n > 0 {
            self.stat(|s| {
                s.dropped += n;
                s.video_dropped += n;
                s.ring.gone += n;
            });
        }
    }

    /// Counts `n` blocks of sound of the source's rings as gone.
    pub(super) fn count_sound_gone(&self, n: usize) {
        if n > 0 {
            self.stat(|s| s.dropped += n);
        }
    }

    /// The copy of a picture out of the rings taken `epoch`-th is over, the picture had
    /// (`whole`) or gone: how long it took.
    fn copy_over(&mut self, epoch: u64, whole: bool) {
        let began = self.session.rings_mut(epoch).and_then(|m| m.copying.take());
        let Some(took) = began.map(|t| t.elapsed()) else {
            return;
        };
        self.stat(|s| {
            s.ring.copy_longest = s.ring.copy_longest.max(took);
            if whole {
                s.ring.copy = if s.ring.copy.is_zero() {
                    took
                } else {
                    (s.ring.copy * 7 + took) / 8
                };
            }
        });
    }

    /// Hands over the ring sound held at the hand-over once the connection's last block is
    /// in, or was waited for long enough (`now`: whatever it waits for).
    pub(super) fn release_ring_sound(&mut self, now: bool) {
        let last = self.session.source.last_audio.as_ref().map(|a| a.timecode);
        let Some(m) = self.session.machine.as_mut() else {
            return;
        };
        let due = |h: &mut HeldSound| now || last == Some(h.after) || Instant::now() >= h.until;
        if let Some(h) = m.held.take_if(due) {
            let epoch = m.epoch;
            for seq in h.blocks {
                self.machine_item(epoch, true, seq);
            }
        }
    }

    /// A block from the source's sound ring: the channels this input asked for (as the
    /// source picks them for the connection, `channels/1`), as float sound.
    pub(super) fn machine_sound(&mut self, snd: crate::machine::Sound) {
        let received = Instant::now();
        let total = snd.channels.len();
        let wanted = self
            .session
            .channels_requested
            .clone()
            .or_else(|| self.cfg.audio_channels.clone());
        let (channels, list_meta) = match wanted.as_deref() {
            Some(list) => {
                let kept: Vec<u16> = list
                    .iter()
                    .copied()
                    .filter(|&c| (c as usize) < total)
                    .collect();
                // Moved out of the block, not copied (a channel asked for twice: copied).
                let mut src = snd.channels;
                let mut picked: Vec<Vec<f32>> = Vec::with_capacity(kept.len());
                for (i, &c) in kept.iter().enumerate() {
                    let v = match kept[..i].iter().position(|&d| d == c) {
                        Some(j) => picked[j].clone(),
                        None => std::mem::take(&mut src[c as usize]),
                    };
                    picked.push(v);
                }
                // (The channels not asked for: their buffers back for the next block.)
                for c in src.into_iter().filter(|c| c.capacity() > 0) {
                    self.sound.pool.give_back(c);
                }
                (picked, Some(crate::ext::channels_metadata(&kept, total)))
            }
            None => (snd.channels, None),
        };
        if channels.is_empty() {
            return;
        }
        let ah = AudioHeader {
            fourcc: crate::media::FOURCC_IDF3,
            samples: channels[0].len() as u32,
            channels: channels.len() as u32,
            sample_rate: snd.sample_rate,
            timecode: snd.timecode,
            timestamp: snd.timestamp,
            metadata: crate::ext::join_metadata(list_meta, snd.metadata.as_deref()),
            account: snd.account,
        };
        if self.session.source.last_video.is_none() {
            self.session.source.last_via = "machine"; // sound only
        }
        self.session.source.last_audio = Some(ah.clone());
        self.stat(|s| s.audio += 1);
        self.queue.via.add("audio", "machine");
        let ts = ah.timestamp;
        let mut block = AudioIn::pooled(ah, channels, "machine", received, &self.sound.pool);
        block.trip = Some(Trip::HERE);
        block.read = self.read_at(received);
        let ev = InputEvent::Audio(block);
        self.present(ev, false, ts, None, 0, received);
    }

    /// A picture from the source's ring (§E.26), of the rings taken `epoch`-th: handed over
    /// as a decoded one is.
    #[cfg_attr(not(feature = "gpu"), allow(unused_variables))]
    pub(super) fn machine_picture(&mut self, epoch: u64, sh: crate::machine::Shared) {
        // Pictures from the connection still decoding on the side are older (the first
        // ring pictures overtook them): handed over first.
        self.collect_ahead(true);
        // On the GPU (§E.27): copied from the source's slot into a buffer of this input's,
        // then its stamp looked at again, as a slot of the CPU ring is.
        // (Not one with its 16-bit planes here: the GPU's is the 8-bit one, or couldn't be
        // copied.)
        #[cfg(feature = "gpu")]
        let precise = self.precise_now();
        #[cfg(feature = "gpu")]
        if sh.gpu.is_some()
            && sh.precise.is_none()
            && let Some((slots, control)) = self.session.rings(epoch).and_then(|m| m.gpu.as_ref())
        {
            match copy_from_gpu_ring(slots, control, &sh, precise) {
                Some(g) => return self.machine_gpu_picture(epoch, sh, g, "machine (GPU)"),
                None if sh.gpu_only => return self.picture_gone(epoch),
                // Written over meanwhile: the samples are here too.
                None => {}
            }
        }
        if sh.gpu_only {
            // On the GPU only, and this input doesn't take it there (it said so; the first
            // pictures after a change of rings).
            return self.picture_gone(epoch);
        }
        self.copy_over(epoch, true);
        let vh = sh.header();
        self.session.source.last_via = "machine";
        self.stat(|s| s.video += 1);
        self.queue.via.add("video", "machine");
        self.show(vh, sh.picture(), "machine", Instant::now());
    }

    /// A picture from the source's rings, those taken `epoch`-th, handed over on the GPU (`g`),
    /// counted under `via`.
    #[cfg(feature = "gpu")]
    pub(super) fn machine_gpu_picture(
        &mut self,
        epoch: u64,
        sh: crate::machine::Shared,
        mut g: crate::gpu::GpuPicture,
        via: &'static str,
    ) {
        self.copy_over(epoch, true);
        self.collect_ahead(true); // as for a picture in memory
        let vh = sh.header();
        self.session.source.last_via = "machine";
        self.stat(|s| s.video += 1);
        self.queue.via.add("video", via);
        let mut picture = sh.picture();
        picture.planes.iter_mut().for_each(|p| p.data.clear());
        // No RGBA from the GPU's picture: its samples aren't here.
        let (color, conv) = self.picture_color(&vh, picture.height, None);
        // (Of 16 bits a sample: how many count, where the source says more than 8.)
        if g.desc.depth == Depth::Sixteen && color.bits > 8 {
            g.desc.bits = color.bits.min(16);
        }
        self.session.source.next_gpu = Some(g);
        self.deliver(vh, picture, None, color, conv, "machine", Instant::now())
    }

    /// The source's GPU ring offered with its rings (§E.27), imported on this input's GPU;
    /// `None` without a GPU given, on another GPU, or when it can't be.
    #[cfg(feature = "gpu")]
    pub(super) fn open_gpu_ring(
        &mut self,
        offer: &crate::control::Element,
        control: &str,
    ) -> Option<(crate::gpu::GpuSlots, crate::machine::Control)> {
        let hand = self.cfg.gpu.clone()?;
        if offer.attr("gpu").is_none() {
            // Said, so that shared memory isn't a mystery: a switcher
            // passing a picture through as it came has none on the GPU. It offers again
            // when it has.
            self.log(
                "<- media: the source has no pictures on the GPU now (gpu/1): through shared memory",
            );
            return None;
        }
        match crate::gpu::GpuSlots::open(&hand, |k| offer.attr(k)).and_then(|s| {
            let ns = offer.attr("ns").and_then(idn_common::shm::Namespace::parse);
            Ok((s, crate::machine::Control::open(control, ns)?))
        }) {
            Ok((Some(slots), c)) => {
                self.log("<- media: pictures GPU to GPU on this machine (gpu/1)");
                Some((slots, c))
            }
            Ok((None, _)) => None,
            Err(err) => {
                self.log(format!(
                    "<- media: the source's GPU pictures: {err}; through shared memory"
                ));
                None
            }
        }
    }
}
