//! The monitor's share of each frame (§S.24): the stream's sound, the soloed inputs' or
//! the preview's, to its sound card, its network output and those listening.

use super::*;
use idn_open_protocol::api::AudioOptions;

/// The monitor's share of a frame (§S.24): `stream` is the stream's sound as it goes out
/// (`n` frames); `from` the inputs whose lanes feed the monitor now.
#[allow(clippy::too_many_arguments)]
pub(in crate::engine) fn monitor_frame(
    sh: &Shared,
    s: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    stream: &[Vec<f32>],
    n: usize,
    from: &mut Vec<(u32, u32)>,
) {
    let m = &s.monitor;
    let mut out = sh.monitor.monitor_out.lock_ok();
    out.stream.add(stream);
    #[cfg(feature = "card")]
    let card = sh.monitor.monitor_card.lock_ok().as_ref().map(|c| c.lane());
    #[cfg(not(feature = "card"))]
    let card: Option<Arc<Lane>> = None;
    let listening = out.listened.is_some_and(|t| t.elapsed() < LISTEN_KEEP);
    let received = sh.monitor.monitor_net.receivers() > 0;
    let active = card.is_some()
        || listening
        || received
        || out.metered.is_some_and(|t| t.elapsed() < LISTEN_KEEP);
    // The inputs heard instead of the stream (nobody listening or looking: none, no lanes).
    let want: Vec<(u32, u32)> = if !active {
        Vec::new()
    } else if !m.solo.is_empty() {
        soloed(&m.solo, scenes, inputs)
    } else if m.preview {
        // The inputs the preview's scene carries the sound of (§S.12).
        s.preview
            .map(|p| {
                sound_of(p, scenes, inputs)
                    .into_iter()
                    .map(|h| h.0)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    }
    .into_iter()
    .filter_map(|id| {
        let slot = inputs.get(&id)?;
        Some((id, sound_latency_ms(slot)))
    })
    .collect();
    follow(
        &sh.monitor.monitor_mixer,
        inputs,
        |sl| &sl.sound.monitor_lane,
        want,
        from,
    );
    if !active {
        out.monitor.add::<Vec<f32>>(&[]);
        return;
    }
    let solo_or_preview = !m.solo.is_empty() || m.preview;
    let mut ch: Vec<Vec<f32>> = if solo_or_preview {
        let mut buf = vec![0f32; n * 2];
        sh.monitor.monitor_mixer.fill(&mut buf);
        (0..2)
            .map(|c| buf.iter().skip(c).step_by(2).copied().collect())
            .collect()
    } else {
        stream.to_vec()
    };
    let g = if m.mute {
        0.0
    } else {
        10f32.powf(m.volume_db / 20.0)
    };
    for c in &mut ch {
        for v in c.iter_mut() {
            *v *= g;
        }
    }
    // (Shared from here: the monitor's network send copies nothing.)
    let ch = idn_open_protocol::api::Samples::share(ch);
    out.monitor.add(&ch);
    if let Some(lane) = card {
        lane.push(sh.rate(), &ch, &[(0, 0), (1, 1)]);
    }
    if received {
        // Stamped with the frame's due moment, as the program's sound is (at the send's
        // own moment its stamps stepped unevenly: 0.1 to 3.7 ms).
        let _ = sh.monitor.monitor_net.send_audio(
            AudioBlock::shared(sh.rate(), ch.clone()),
            AudioOptions {
                timestamp: idn_open_protocol::audio::block_due_said()
                    .map(idn_open_protocol::api::timestamp_at),
                ..AudioOptions::default()
            },
        );
    }
    if listening {
        for i in 0..n {
            for c in &ch {
                out.ring.push_back((c[i].clamp(-1.0, 1.0) * 32767.0) as i16);
            }
        }
        let extra = out.ring.len().saturating_sub(listen_ring(sh.rate()) * 2);
        out.ring.drain(..extra);
        out.end += n as u64;
        sh.monitor.monitor_ready.notify_all();
    }
}
