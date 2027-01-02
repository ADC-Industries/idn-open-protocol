//! What the program's sound and the monitor are made of (§S.12, §S.24, §S.26): the inputs
//! heard and their levels, and whether the program takes what is routed to its pair.

use super::*;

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
            last_stage: LastStage::default(),
            mdns_fallback: None,
            net_wait: NET_WAIT,
            net_safety_pct: NET_SAFETY_PCT,
            take_feed,
            triggers: Vec::new(),
            stingers: vec![None; STINGERS],
            cut_done: false,
            mixes: BTreeMap::new(),
            monitor: Monitor::default(),
            chroma: crate::chroma::ChromaPrefs::default(),
            mixing: crate::mixing::MixingPrefs::default(),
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
    /// The program's sender is the one on its left.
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
