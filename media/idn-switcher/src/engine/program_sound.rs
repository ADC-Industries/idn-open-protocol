//! The program's sound each frame (§S.12, §S.26): the heard inputs' lanes, the stamp it
//! carries against the picture, the routed feeds, gain and noise suppression, the
//! monitor and the sound-track recordings.

use super::*;

/// What the program's sound keeps from frame to frame.
#[derive(Default)]
pub(super) struct ProgramSound {
    /// The heard inputs' lanes and their latency.
    audio_from: Vec<(u32, u32)>,
    /// The heard input the program's sound is stamped by (§S.12).
    lead: Option<u32>,
    /// Both sides of each pair of routed sound taken (0: the program's, then the mix
    /// slots'), held back to meet the pictures.
    lines: BTreeMap<usize, [HoldLine; 2]>,
    /// The inputs in the monitor and their lanes' latency (§S.24).
    monitor_from: Vec<(u32, u32)>,
    /// The stream sound's noise suppression, both sides, while it is on.
    denoise: Option<[idn_dsp::denoise::RateDenoiser; 2]>,
    /// The last lags between the sound and the shown picture (100 ns), newest last.
    lags: std::collections::VecDeque<i64>,
    /// The gain the last frame ended on (`None` before the first).
    last_gain: Option<f32>,
}

/// One frame's program sound: both channels, how much earlier than the picture it is
/// stamped (100 ns), and the sound of each mix with a feed of its own, with how far from its
/// picture that is stamped.
pub(super) struct Sound {
    pub(super) channels: Vec<Vec<f32>>,
    pub(super) offset: i64,
    pub(super) mix_sound: BTreeMap<u32, (AudioBlock, i64)>,
}

impl ProgramSound {
    /// This frame's `n` samples, for the picture stamped `stamps` (timecode, timestamp).
    pub(super) fn frame(
        &mut self,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        n: usize,
        stamps: (i64, i64),
    ) -> Sound {
        let ProgramSound {
            audio_from,
            lead,
            lines,
            monitor_from,
            denoise,
            lags,
            last_gain,
        } = self;
        // The sound: the chosen input's lane, this frame's share of samples.
        let want = match &s.audio {
            _ if s.take_feed && routes_hold_program(sh) => None,
            AudioSource::None | AudioSource::Routed | AudioSource::Card { .. } => None,
            AudioSource::Input(id) => Some(*id),
            AudioSource::FollowProgram => s.program,
        };
        // Which mix slots have a feed of their own on the receiver (§S.26).
        let routes = sh
            .routing
            .receiver
            .lock_ok()
            .as_ref()
            .map(|rx| rx.routes())
            .unwrap_or_default();
        let fed = |slot: usize| routes.iter().any(|r| (r.ch as usize) / 2 == slot + 1);
        let program_routed = program_takes_routed(s, &routes);
        let routed = program_routed || s.mixes.values().any(|m| fed(m.slot));
        if sh.routing.routed_on.swap(routed, Ordering::Relaxed) && !routed {
            sh.routing.routed.lock_ok().clear();
        }
        // Each pair taken, held back by the delay of the sound that comes without pictures
        // less what its desk's processing already has it late: each its own, as one desk
        // may send a mix with noise suppression and one without.
        let lined: BTreeMap<usize, LinedUp> = {
            let said = sh.routing.desk_late.lock_ok();
            program_routed
                .then_some(0)
                .into_iter()
                .chain(s.mixes.values().filter(|m| fed(m.slot)).map(|m| m.slot + 1))
                .map(|p| (p, LinedUp::of(s.delay_ms, pair_late(&routes, &said, p))))
                .collect()
        };
        lines.retain(|p, _| lined.contains_key(p));
        // What the stream hears: the input's sound — a virtual shot's or preset's, its
        // camera's — or a scene's inputs', each at its items' level (§S.12). Each heard
        // input's lane at what its own delays hold its sound back by (§S.28; the delay
        // of the sound that comes without pictures is not in it); lanes of inputs heard
        // before and still are kept.
        let heard = want.map_or_else(Vec::new, |id| sound_of(id, scene_defs, inputs));
        let lanes: Vec<(u32, u32)> = heard
            .iter()
            .map(|&(id, _)| (id, sound_latency_ms(&inputs[&id])))
            .collect();
        if lanes != *audio_from {
            for old in audio_from.iter().filter(|o| !lanes.contains(o)) {
                if let Some(sl) = inputs.get(&old.0) {
                    *sl.sound.lane.lock_ok() = None;
                }
            }
            for &(id, latency_ms) in lanes.iter().filter(|l| !audio_from.contains(l)) {
                *inputs[&id].sound.lane.lock_ok() = Some(sh.sound.mixer.lane(&LaneConfig {
                    latency_ms,
                    max_correction_ppm: 1000.0,
                    // (Its level is in the program's stamps: never stepped once ~7 s
                    // after a cut.)
                    keep_start_level: true,
                    ..Default::default()
                }));
            }
            *audio_from = lanes;
        }
        for &(id, g) in &heard {
            inputs[&id].sound.gain.store(g.to_bits(), Ordering::Relaxed);
        }
        // The input the sound is stamped by: kept while it is heard, at any level (a level
        // change that made another the loudest moved the stamps: a 36 ms hole in a
        // recording).
        if !lead.is_some_and(|l| heard.iter().any(|h| h.0 == l)) {
            *lead = heard.first().map(|h| h.0);
            lags.clear();
        }
        *sh.sound.heard.lock_ok() = heard;
        // The next sample's time in the source (the end of the last block pushed, less
        // what the lane holds) against the picture's: the program's sound is stamped that
        // much earlier than its picture, so receivers that line them up by timestamps hear
        // it with the picture it came with (the sound lagged by its buffer, 30–40 ms).
        // (In a scene, by its lead input's.)
        let lag = lead.and_then(|i| inputs.get(&i)).and_then(|slot| {
            let lane = slot.sound.lane.lock_ok();
            let tail = (*slot.sound.audio_tail.lock_ok())?;
            // (What its delays hold the sound back by is meant: it counts as that
            // much later in the source, or receivers and recordings that go by the
            // timestamps put it back where it was. Pictures held back carry their time
            // moved likewise, `store`.)
            let meant = audio_from
                .iter()
                .find(|l| Some(l.0) == *lead)
                .map_or(0, |l| {
                    i64::from(l.1.saturating_sub(SOUND_BUFFER_MS)) * 10_000
                });
            let front = tail - (lane.as_ref()?.queued().as_nanos() / 100) as i64 + meant;
            // The picture this frame shows from it, else (not shown) its newest.
            let pic = match slot.sound.shown_ts.swap(0, Ordering::Relaxed) {
                0 => slot.sound.picture_ts.load(Ordering::Relaxed),
                t => t,
            };
            // Half a second apart or more: not one clock (or no pictures).
            (pic != 0)
                .then_some(front - pic)
                .filter(|d| d.abs() < 5_000_000)
        });
        // Their median over half a second: where pictures arrive close to the frame clock's
        // tick, some frames show a picture one newer than the rest, and a smoothed mean
        // put the sound a few ms off for every frame (+4 ms); the median
        // follows what most frames show, and a real change within 8 frames.
        match lag {
            Some(d) => {
                lags.push_back(d);
                if lags.len() > 15 {
                    lags.pop_front();
                }
            }
            None => lags.clear(),
        }
        let offset = {
            let mut l: Vec<i64> = lags.iter().copied().collect();
            l.sort_unstable();
            l.get(l.len() / 2).copied().unwrap_or(0)
        };
        // A desk's sound later than its delay could take in is stamped that much earlier, so
        // receivers that go by the timestamps have it with its picture all the same.
        let offset = offset
            - if program_routed {
                lined.get(&0).map_or(0, LinedUp::stamp)
            } else {
                lead.and_then(|i| inputs.get(&i))
                    .map_or(0, |slot| input_lined_up(slot).stamp())
            };
        // The routed sound, once a frame while anything takes it: the program's pair, then
        // the mix slots'.
        let mut rbuf = Vec::new();
        if routed {
            rbuf = vec![0f32; n * FEED_CHANNELS];
            sh.routing.routed_mixer.fill(&mut rbuf);
            for (&p, l) in &lined {
                for (c, line) in lines.entry(p).or_default().iter_mut().enumerate() {
                    let side = rbuf.iter_mut().skip(2 * p + c).step_by(FEED_CHANNELS);
                    line.run(side, l.held_ms, sh.rate());
                }
            }
        }
        let side = |c: usize| -> Vec<f32> {
            rbuf.iter()
                .skip(c)
                .step_by(FEED_CHANNELS)
                .copied()
                .collect()
        };
        let mut mix = vec![0f32; n * 2];
        if program_routed {
            for (i, v) in mix.iter_mut().enumerate() {
                *v = rbuf[(i / 2) * FEED_CHANNELS + i % 2];
            }
        } else {
            sh.sound.mixer.fill(&mut mix);
        }
        // Each mix with a feed of its own sends that instead of the stream's sound.
        let mix_sound: BTreeMap<u32, (AudioBlock, i64)> = s
            .mixes
            .iter()
            .filter(|(_, m)| fed(m.slot))
            .map(|(&id, m)| {
                let c = 2 + 2 * m.slot;
                let block = AudioBlock::new(sh.rate(), vec![side(c), side(c + 1)]);
                let early = lined.get(&(m.slot + 1)).map_or(0, LinedUp::stamp);
                (id, (block, -early))
            })
            .collect();
        let gain = 10f32.powf(s.gain_db / 20.0) * (1.0 - s.ftb_level);
        let mut channels: Vec<Vec<f32>> = (0..2)
            .map(|c| mix.iter().skip(c).step_by(2).copied().collect())
            .collect();
        // Noise suppression makes the sound 20 ms older: stamped that much
        // earlier too, so it stays with its picture.
        let offset = if s.audio_denoise {
            let d = denoise.get_or_insert_with(|| {
                [
                    idn_dsp::denoise::RateDenoiser::new(sh.rate()),
                    idn_dsp::denoise::RateDenoiser::new(sh.rate()),
                ]
            });
            for (ch, dn) in channels.iter_mut().zip(d.iter_mut()) {
                dn.run(ch);
            }
            offset - idn_dsp::denoise::latency(sh.rate()) as i64 * 10_000_000 / sh.rate() as i64
        } else {
            *denoise = None;
            offset
        };
        // From the last frame's gain to this one's across the frame: one step a frame
        // was heard as zipper noise in a fade to black, a click on a gain change (a bug
        // round).
        let from = last_gain.unwrap_or(gain);
        *last_gain = Some(gain);
        for ch in &mut channels {
            let len = ch.len().max(1) as f32;
            for (i, v) in ch.iter_mut().enumerate() {
                *v *= from + (gain - from) * (i + 1) as f32 / len;
            }
        }
        monitor_frame(sh, s, inputs, scene_defs, &channels, n, monitor_from);
        // Sound-track recordings: the program sound as streamed, then each chosen input's
        // own sound (its lane at the latency it would have as the stream's), stamped as the
        // program's sound.
        {
            let mut regs = sh.sound.tracks.lock_ok();
            if !regs.is_empty() {
                for slot in inputs.values() {
                    let want = sound_latency_ms(slot);
                    for (_, lane, lat) in slot.sound.track_lanes.lock_ok().iter_mut() {
                        if *lat != want {
                            lane.set_latency(want);
                            *lat = want;
                        }
                    }
                }
                for reg in regs.iter_mut() {
                    let mut tracks = channels.clone();
                    for m in &reg.mixers {
                        let mut buf = vec![0f32; n * 2];
                        m.fill(&mut buf);
                        tracks.push(buf.iter().step_by(2).copied().collect());
                        tracks.push(buf.iter().skip(1).step_by(2).copied().collect());
                    }
                    reg.send(
                        tracks,
                        sh.rate(),
                        sh.cfg.fps,
                        (stamps.0 + offset, stamps.1 + offset),
                    );
                }
            }
        }
        Sound {
            channels,
            offset,
            mix_sound,
        }
    }
}

impl TracksReg {
    /// This frame's tracks to the recording's writer, stamped `at` (timecode, timestamp).
    /// A writer that is behind (a disk's hiccup) misses no sound: what it couldn't take
    /// goes with the next frame, stamped from its own start, up to 2 s; beyond that the
    /// oldest is dropped, counted and said (a frame's sound was dropped silently: a gap in
    /// every track).
    pub(super) fn send(
        &mut self,
        tracks: Vec<Vec<f32>>,
        rate: u32,
        fps: (u32, u32),
        at: (i64, i64),
    ) {
        use std::sync::mpsc::TrySendError;
        let (mut tracks, at) = match self.carry.take() {
            Some((mut held, from)) => {
                for (h, t) in held.iter_mut().zip(&tracks) {
                    h.extend_from_slice(t);
                }
                (held, from)
            }
            None => (tracks, at),
        };
        let most = rate as usize * 2;
        let over = tracks.first().map_or(0, |c| c.len().saturating_sub(most));
        let at = if over > 0 {
            for c in &mut tracks {
                c.drain(..over.min(c.len()));
            }
            self.dropped += over as u64;
            self.said.log(
                &format!(
                    "switcher: a sound-track recording's writer is over 2 s behind: {over} samples of each track dropped ({} so far)",
                    self.dropped
                ),
                "drops",
            );
            let d = over as i64 * 10_000_000 / rate.max(1) as i64;
            (at.0 + d, at.1 + d)
        } else {
            at
        };
        let tf = idn_open_protocol::api::TappedFrame::sound(tracks, rate, fps, at.0, at.1);
        if let Err(TrySendError::Full(tf)) = self.tx.try_send(tf) {
            // (Its own again without a copy: nothing else holds it.)
            self.carry = Some((idn_open_protocol::api::Samples::into_vecs(tf.audio), at));
        }
    }
}

/// Whether the stream's sound is what is routed to the program's own pair (channels 1–2)
/// of the switcher's receiver, `routes` its routes (§S.26): while its sound is "routed",
/// or, with `take_feed` on, while anything is routed there. Otherwise a route there is
/// taken by nothing (the program's sound stays its own source).
pub(super) fn program_takes_routed(
    s: &State,
    routes: &[idn_open_protocol::node::routing::Route],
) -> bool {
    s.audio == AudioSource::Routed || (s.take_feed && routes.iter().any(|r| r.ch < 2))
}

/// The sender routed to the program's own pair (its left first), when there is one.
pub(super) fn program_sender(routes: &[idn_open_protocol::node::routing::Route]) -> Option<&str> {
    routes
        .iter()
        .filter(|r| r.ch < 2)
        .min_by_key(|r| r.ch)
        .map(|r| r.tx.as_str())
}

/// Whether a route is on the program's own pair (channels 1–2) of the switcher's receiver.
fn routes_hold_program(sh: &Shared) -> bool {
    sh.routing
        .receiver
        .lock_ok()
        .as_ref()
        .is_some_and(|rx| rx.routes().iter().any(|r| r.ch < 2))
}

/// The inputs whose sound `id` carries, each at its level, loudest first (§S.12): itself;
/// a virtual shot's or preset's camera; a scene's inputs (nested scenes' too), each at its
/// item's volume (none while muted or hidden), times the scene's own level inside
/// another. An input in a scene more than once is heard once, at its loudest.
pub(super) fn sound_of(
    id: u32,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    inputs: &BTreeMap<u32, Arc<Slot>>,
) -> Vec<(u32, f32)> {
    fn walk(
        id: u32,
        gain: f32,
        depth: usize,
        scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        out: &mut BTreeMap<u32, f32>,
    ) {
        if depth > crate::scene::MAX_DEPTH + 2 {
            return;
        }
        if let Some(items) = scenes.get(&id) {
            for it in items {
                if let crate::scene::ItemSource::Input(src) = it.source
                    && src != id
                {
                    walk(src, gain * it.sound_gain(), depth + 1, scenes, inputs, out);
                }
            }
            return;
        }
        match inputs.get(&id).map(|s| s.source()) {
            Some(Source::Ptz { camera, .. }) | Some(Source::Virtual { input: camera, .. }) => {
                walk(*camera, gain, depth + 1, scenes, inputs, out)
            }
            Some(_) => {
                let e = out.entry(id).or_insert(0.0);
                *e = e.max(gain);
            }
            None => {}
        }
    }
    let mut out = BTreeMap::new();
    walk(id, 1.0, 0, scenes, inputs, &mut out);
    let mut v: Vec<(u32, f32)> = out.into_iter().collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1));
    v
}

/// The inputs heard while `solo` are soloed (§S.24): each one's own sound, or that of the
/// inputs it shows (a scene's but its muted and hidden layers', a virtual shot's or
/// preset's camera), each once.
pub(super) fn soloed(
    solo: &[u32],
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    inputs: &BTreeMap<u32, Arc<Slot>>,
) -> Vec<u32> {
    let mut heard: Vec<u32> = Vec::new();
    for &id in solo {
        for (input, gain) in sound_of(id, scenes, inputs) {
            if gain > 0.0 && !heard.contains(&input) {
                heard.push(input);
            }
        }
    }
    heard
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::node::routing::Route;

    fn state(audio: AudioSource, take_feed: bool) -> State {
        State {
            version: 1,
            program: None,
            preview: None,
            kind: Kind::Mix,
            duration: 1.0,
            position: 0.0,
            running: false,
            ftb: false,
            ftb_level: 0.0,
            audio,
            gain_db: 0.0,
            delay_ms: 0,
            audio_denoise: false,
            take_feed,
            triggers: Vec::new(),
            stingers: vec![None; STINGERS],
            cut_done: false,
            mixes: BTreeMap::new(),
            monitor: Monitor::default(),
            chroma: crate::chroma::ChromaPrefs::default(),
        }
    }

    fn route(ch: u16, tx: &str) -> Route {
        Route {
            ch,
            tx: tx.into(),
            tx_ch: ch,
        }
    }

    /// A desk's mix routed to the program's pair is the stream's sound only while the
    /// sound is "routed", or `take_feed` is on (§S.26); a route alone with the sound
    /// following the program is taken by nothing (a lab check: silence, the route `ok`).
    /// The state's lane is the sender's on the program's left.
    #[test]
    fn a_route_to_the_program_s_pair_is_taken_only_when_chosen() {
        let program = [
            route(1, "A (Desk)"),
            route(0, "A (Desk)"),
            route(2, "B (Desk)"),
        ];
        let mix_only = [route(2, "B (Desk)"), route(3, "B (Desk)")];
        assert!(!program_takes_routed(
            &state(AudioSource::FollowProgram, false),
            &program
        ));
        assert!(!program_takes_routed(
            &state(AudioSource::Input(3), false),
            &program
        ));
        assert!(program_takes_routed(
            &state(AudioSource::Routed, false),
            &program
        ));
        assert!(program_takes_routed(
            &state(AudioSource::Routed, false),
            &[]
        ));
        assert!(program_takes_routed(
            &state(AudioSource::FollowProgram, true),
            &program
        ));
        assert!(!program_takes_routed(
            &state(AudioSource::FollowProgram, true),
            &mix_only
        ));
        assert_eq!(program_sender(&program), Some("A (Desk)"));
        assert_eq!(program_sender(&[route(1, "C (Desk)")]), Some("C (Desk)"));
        assert_eq!(program_sender(&mix_only), None);
    }
}
