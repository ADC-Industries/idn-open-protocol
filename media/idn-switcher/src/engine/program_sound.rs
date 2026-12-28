//! The program's sound each frame (§S.12, §S.26): the heard inputs' lanes, the stamp it
//! carries against the picture, the routed feeds, gain and noise suppression, the
//! monitor and the sound-track recordings.

use super::*;

/// What the program's sound keeps from frame to frame.
#[derive(Default)]
pub(super) struct ProgramSound {
    /// What the stream's sound is made of, and the source it is going to.
    on_air: OnAir,
    /// The way in of each input on air or waited for.
    voices: BTreeMap<u32, Voice>,
    /// How long each part has played without running dry, ms.
    settled: BTreeMap<Part, f32>,
    /// The longest wait for a new source, ms (read with the first frame).
    wait_ms: Option<f32>,
    /// The heard input the program's sound is stamped by (§S.12).
    lead: Option<u32>,
    /// Both sides of each pair of routed sound taken (0: the program's, then the mix
    /// slots'), held back to meet the pictures.
    lines: BTreeMap<usize, [HoldLine; 2]>,
    /// The inputs in the monitor and their lanes' latency (§S.24).
    monitor_from: Vec<(u32, u32)>,
    /// The stream sound's noise suppression.
    clean: Clean,
    /// The last lags between the sound and the shown picture.
    lags: Lags,
    /// How the sound was last stamped, kept while nothing on air plays.
    stamp: Stamp,
    /// The time of each input's picture as this frame was begun (0: none).
    pictures: BTreeMap<u32, i64>,
    /// The gain the last frame ended on (`None` before the first).
    last_gain: Option<f32>,
}

/// An input's way into the stream's sound: a lane on a mixer of its own, so that it can be
/// heard, or not yet, apart from the others.
struct Voice {
    mixer: Arc<Mixer>,
    /// Its lane's latency (0: it has none yet).
    latency_ms: u32,
    /// Where that lane is in the input's time.
    place: Place,
}

impl Voice {
    /// For frames of `n` samples.
    fn new(rate: u32, n: usize) -> Voice {
        let mixer = Mixer::new(rate, 2, "switcher");
        // (A frame taken before its lane is there: the lane knows the frames' length from its
        // first block.)
        mixer.fill(&mut vec![0f32; n * 2]);
        Voice {
            mixer,
            latency_ms: 0,
            place: Place::default(),
        }
    }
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
    /// A frame is begun: the pictures it is made of are the inputs' of now.
    pub(super) fn note_pictures(&mut self, inputs: &BTreeMap<u32, Arc<Slot>>) {
        self.pictures.clear();
        self.pictures.extend(
            inputs
                .iter()
                .map(|(&id, slot)| (id, slot.sound.picture_ts.load(Ordering::Relaxed))),
        );
    }

    /// This frame's samples (`span`), for the picture stamped `stamps` (timecode, timestamp).
    pub(super) fn frame(
        &mut self,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        span: &Span,
        stamps: (i64, i64),
    ) -> Sound {
        let n = span.n;
        let ProgramSound {
            on_air,
            voices,
            settled,
            wait_ms,
            lead,
            lines,
            monitor_from,
            clean,
            lags,
            stamp,
            pictures,
            last_gain,
        } = self;
        // First, how long each input's sound is held back for its frame synchroniser.
        let ms_of = |n: usize| n as f32 * 1000.0 / sh.rate().max(1) as f32;
        let frame_ms = ms_of(span.own());
        hold_sound_with_pictures(inputs, frame_ms);
        // Which mix slots have a feed of their own on the receiver (§S.26).
        let routes = sh
            .routing
            .receiver
            .lock_ok()
            .as_ref()
            .map(|rx| rx.routes())
            .unwrap_or_default();
        let fed = |slot: usize| routes.iter().any(|r| (r.ch as usize) / 2 == slot + 1);
        // The program's pair is taken while it is the stream's sound, and still while that goes
        // to another source.
        let program_routed = program_takes_routed(s, &routes);
        let takes_routed = program_routed || on_air.has(Part::Routed);
        let routed = takes_routed || s.mixes.values().any(|m| fed(m.slot));
        if sh.routing.routed_on.swap(routed, Ordering::Relaxed) && !routed {
            sh.routing.routed.lock_ok().clear();
        }
        // Each pair taken, held back by the delay of the sound that comes without pictures
        // less what its desk's processing already has it late: each its own, as one desk
        // may send a mix with noise suppression and one without.
        let lined: BTreeMap<usize, LinedUp> = {
            let said = sh.routing.desk_late.lock_ok();
            takes_routed
                .then_some(0)
                .into_iter()
                .chain(s.mixes.values().filter(|m| fed(m.slot)).map(|m| m.slot + 1))
                .map(|p| (p, LinedUp::of(s.delay_ms, pair_late(&routes, &said, p))))
                .collect()
        };
        lines.retain(|p, _| lined.contains_key(p));
        // What the stream is to hear: the input's sound — a virtual shot's or preset's, its
        // camera's — or a scene's inputs', each at its items' level (§S.12). Each heard
        // input's lane at what its own delays hold its sound back by (§S.28; the delay
        // of the sound that comes without pictures is not in it); lanes of inputs heard
        // before and still are kept.
        let input = match &s.audio {
            _ if program_routed => None,
            AudioSource::None | AudioSource::Routed | AudioSource::Card { .. } => None,
            AudioSource::Input(id) => Some(*id),
            AudioSource::FollowProgram => s.program,
        };
        let heard = input.map_or_else(Vec::new, |id| sound_of(id, scene_defs, inputs));
        let want: Vec<Part> = match &s.audio {
            _ if program_routed => vec![Part::Routed],
            AudioSource::Card { .. } => vec![Part::Card],
            _ => heard.iter().map(|h| Part::Input(h.0)).collect(),
        };
        for &(id, _) in &heard {
            let latency_ms = sound_latency_ms(&inputs[&id]);
            let voice = voices
                .entry(id)
                .or_insert_with(|| Voice::new(sh.rate(), span.own()));
            if voice.latency_ms != latency_ms {
                // (Its delay changed: the lane before fades out as this one fills.)
                voice.latency_ms = latency_ms;
                voice.place = Place::default();
                *inputs[&id].sound.lane.lock_ok() = Some(voice.mixer.lane(&LaneConfig {
                    latency_ms,
                    max_correction_ppm: 1000.0,
                    // (Its level is in the program's stamps: never stepped once ~7 s
                    // after a cut.)
                    keep_start_level: true,
                    // (It takes a frame at once, more than the buffer set: what that needs
                    // is held from the start, not learnt by running dry on air.)
                    cover_start: true,
                    ..Default::default()
                }));
            }
        }
        // A new source is taken once it has played for a moment and what it is held back by has
        // passed (silence until then); one that brings no sound isn't waited for.
        let held_ms = |p: Part| match p {
            Part::Input(id) => voices
                .get(&id)
                .map_or(0.0, |v| v.latency_ms.saturating_sub(SOUND_BUFFER_MS) as f32),
            Part::Routed => lined.get(&0).map_or(0.0, |l| l.held_ms),
            Part::Card => s.delay_ms as f32,
        };
        let comes = |p: Part| match p {
            Part::Input(id) => inputs.get(&id).is_some_and(|slot| brings_sound(slot)),
            Part::Routed => program_sender(&routes).is_some(),
            Part::Card => true,
        };
        let played_ms = |p: Part| settled.get(&p).copied().unwrap_or(0.0);
        let most_ms = match *wait_ms.get_or_insert_with(sound_wait_ms) {
            0.0 => 0.0,
            ms => ms + want.iter().map(|&p| held_ms(p)).fold(0.0, f32::max),
        };
        let sounding = on_air.parts().iter().any(|&p| played_ms(p) > 0.0);
        let was = on_air
            .step(&want, (frame_ms, most_ms), sounding, |p| {
                !comes(p) || played_ms(p) >= SETTLED_MS.max(2.0 * frame_ms - 1.0) + held_ms(p)
            })
            .unwrap_or_else(|| on_air.parts().to_vec());
        for &(id, g) in &heard {
            // (While the sound goes to another source, what plays keeps its level.)
            if !on_air.waits() || !on_air.has(Part::Input(id)) {
                inputs[&id].sound.gain.store(g.to_bits(), Ordering::Relaxed);
            }
        }
        // The input the sound is stamped by: kept while it is on air, at any level (a level
        // change that made another the loudest moved the stamps: a 36 ms hole in a
        // recording).
        // One that is muted never leads beside one that is heard: it led by what the scene
        // was before (set up with its own sound, muted later), and the first cut away and back
        // made the heard one the lead: the stamps moved by the difference of their lags.
        let led = lead_of(*lead, &heard, |id| on_air.has(Part::Input(id)));
        if led != *lead {
            *lead = led;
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
            let latency_ms = lead
                .and_then(|l| voices.get(&l))
                .map_or(0, |v| v.latency_ms);
            // The picture this frame shows from it, else (not shown) its newest.
            let picture = match slot.sound.shown_ts.swap(0, Ordering::Relaxed) {
                0 => slot.sound.picture_ts.load(Ordering::Relaxed),
                t => t,
            };
            pictures.insert(slot.id, picture);
            let lag = lag_of(lane_front(lane.as_ref()?, tail), latency_ms, picture);
            Some((picture, lag))
        });
        // (Not after a stall: what is taken now is as much older than its picture.)
        if span.extra == 0 {
            let (picture, lag) = lag.unwrap_or_default();
            lags.add(picture, lag);
        }
        let lag = lags.middle().unwrap_or(0);
        // A desk's sound later than its delay could take in is stamped that much earlier, so
        // receivers that go by the timestamps have it with its picture all the same.
        let offset = lag
            - if on_air.has(Part::Routed) {
                lined.get(&0).map_or(0, LinedUp::stamp)
            } else {
                lead.and_then(|i| inputs.get(&i))
                    .map_or(0, |slot| input_lined_up(slot).stamp())
            };
        // A scene without sound (or a source whose lane hasn't filled yet) says nothing of
        // where the sound belongs: the silence goes on as the sound before it.
        let plays = on_air.parts().iter().any(|p| match p {
            Part::Input(id) => inputs.get(id).is_some_and(|slot| input_plays(slot)),
            Part::Routed | Part::Card => true,
        });
        let Stamped { lag, offset } = stamp.step(Stamped { lag, offset }, plays);
        // The routed sound, once a frame while anything takes it: the program's pair, then
        // the mix slots'.
        let mut rbuf = Vec::new();
        if routed {
            rbuf = vec![0f32; n * FEED_CHANNELS];
            let mixer = &sh.routing.routed_mixer;
            take_span(mixer, &mut rbuf, FEED_CHANNELS, span, span.plain());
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
        // Each part's frame, taken from it whether it is heard yet or not: what comes and what
        // goes crossfade from this frame's first sample.
        let mut mix = vec![0f32; n * 2];
        let mut parts = want;
        // (The card's lane runs at the frames' pace from its start.)
        for p in was.iter().chain(on_air.parts()).chain(&[Part::Card]) {
            if !parts.contains(p) {
                parts.push(*p);
            }
        }
        let fade = (sh.rate() / FADE_PART) as usize;
        let mut part = vec![0f32; n * 2];
        for &p in &parts {
            part.fill(0.0);
            let plays = match p {
                Part::Input(id) => {
                    if let Some(v) = voices.get_mut(&id) {
                        let front = inputs.get(&id).and_then(|slot| {
                            let lane = slot.sound.lane.lock_ok();
                            let tail = (*slot.sound.audio_tail.lock_ok())?;
                            Some(lane_front(lane.as_ref()?, tail))
                        });
                        let skip = v.place.step(front, span);
                        take_span(&v.mixer, &mut part, 2, span, skip);
                    }
                    inputs.get(&id).is_some_and(|slot| input_plays(slot))
                }
                Part::Routed => {
                    for (to, from) in part.chunks_mut(2).zip(rbuf.chunks(FEED_CHANNELS)) {
                        to.copy_from_slice(&from[..2]);
                    }
                    program_sender(&routes).is_some_and(|tx| {
                        let lanes = sh.routing.routed.lock_ok();
                        lanes.get(tx).is_some_and(Lane::is_playing)
                    })
                }
                Part::Card => {
                    take_span(&sh.sound.mixer, &mut part, 2, span, span.plain());
                    card_plays(sh)
                }
            };
            let ms = settled.entry(p).or_default();
            *ms = if plays { *ms + ms_of(n) } else { 0.0 };
            add_part(&mut mix, &part, (was.contains(&p), on_air.has(p)), fade);
        }
        // What went, and what was waited for and is no longer wanted, let go.
        let kept = |p: Part| on_air.has(p) || (on_air.waits() && parts.contains(&p));
        settled.retain(|&p, _| p == Part::Card || kept(p));
        voices.retain(|&id, _| {
            let keep = kept(Part::Input(id));
            if !keep && let Some(slot) = inputs.get(&id) {
                *slot.sound.lane.lock_ok() = None;
            }
            keep
        });
        #[cfg(feature = "card")]
        sh.sound
            .card_on_air
            .store(on_air.has(Part::Card), Ordering::Relaxed);
        // Each mix with a feed of its own sends that instead of the stream's sound.
        let mix_sound: BTreeMap<u32, (AudioBlock, i64)> = s
            .mixes
            .iter()
            .filter(|(_, m)| fed(m.slot))
            .map(|(&id, m)| {
                let c = 2 + 2 * m.slot;
                let block = AudioBlock::new(sh.rate(), vec![side(c), side(c + 1)]);
                let early = lined.get(&(m.slot + 1)).map_or(0, LinedUp::stamp);
                (id, (block, -early - span.early()))
            })
            .collect();
        let gain = 10f32.powf(s.gain_db / 20.0) * (1.0 - s.ftb_level);
        let mut channels: Vec<Vec<f32>> = (0..2)
            .map(|c| mix.iter().skip(c).step_by(2).copied().collect())
            .collect();
        // Noise suppression makes the sound 20 ms older: stamped that much
        // earlier too, so it stays with its picture.
        let late = clean.run(&mut channels, s.audio_denoise, sh.rate());
        let own = offset - span.time(late);
        // After a stall the first sample is that of the first frame passed over.
        let offset = own - span.early();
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
        monitor_frame(sh, s, inputs, scene_defs, &channels, span, monitor_from);
        // Sound-track recordings: the program sound as streamed, then each chosen input's
        // own sound (its lane at the latency it would have as the stream's), each by its own
        // age.
        {
            let mut regs = sh.sound.tracks.lock_ok();
            if !regs.is_empty() {
                for slot in inputs.values() {
                    let want = sound_latency_ms(slot);
                    for (_, lane, lat, _) in slot.sound.track_lanes.lock_ok().iter_mut() {
                        if *lat != want {
                            lane.set_latency(want);
                            *lat = want;
                        }
                    }
                }
                let program = ProgramTrack {
                    channels: &channels,
                    own,
                    lag,
                };
                for reg in regs.iter_mut() {
                    reg.frame(&program, inputs, pictures, span, sh.cfg.fps, stamps);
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

/// Whether an input's lane into the stream's sound plays now.
fn input_plays(slot: &Slot) -> bool {
    let lane = slot.sound.lane.lock_ok();
    lane.as_ref().is_some_and(Lane::is_playing)
}

/// Whether the program's sound card plays now.
#[cfg(feature = "card")]
fn card_plays(sh: &Shared) -> bool {
    let card = sh.sound.card.lock_ok();
    card.as_ref().is_some_and(|c| c.lane.is_playing())
}

/// Built without sound cards.
#[cfg(not(feature = "card"))]
fn card_plays(_: &Shared) -> bool {
    false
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
