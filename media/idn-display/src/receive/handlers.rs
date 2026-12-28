//! The receiving thread's steps: the input's settings, and each event the
//! input gives (a picture, the source's capabilities, the connection's state, sound).

use super::*;

/// What the receiving thread keeps from picture to picture: the GPU's tone map and
/// SpeedHQ reconstruction, and what it said once.
pub(super) struct Pictures {
    pub(super) recon: idn_shq_gpu::OrCpu,
    pub(super) tone: ToneOnGpu,
    /// Read-back buffers, for HDR pictures the GPU can't tone-map.
    pub(super) down: idn_open_protocol::gpu::ReadBuffers,
    pub(super) on_gpu_said: bool,
    pub(super) unshown_said: bool,
}

/// The input's settings for `cfg`'s source, asking for the channels `asked`.
pub(super) fn input_config(cfg: &Config, asked: &Option<Vec<u16>>) -> InputConfig {
    InputConfig {
        receiver_name: cfg.receiver_name.clone(),
        secure: cfg.secure.clone(),
        discovery_server: cfg.discovery_server.clone(),
        // The newest picture only: a late one is dropped, not shown late.
        skip_late: true,
        // For games: none waiting behind the one being shown.
        queue: if cfg.game {
            2
        } else {
            InputConfig::new("").queue
        },
        gpu: cfg.gpu.clone(),
        // SpeedHQ's inverse DCT on the GPU, its pictures left there (§E.27):
        // the CPU only reads the bitstream. `IDN_DISPLAY_GPU_DECODE=0`: decoded
        // on the CPU (to compare).
        coefficients: cfg.gpu.is_some() && idn_common::switches::on("IDN_DISPLAY_GPU_DECODE"),
        // Sound handed over a little before its moment, played there by time or
        // by level ([`lane_ms`]); pictures by time a refresh and a little early.
        sync: cfg.sync.clone().map(|s| {
            let s = s.with_audio_lead(SOUND_LEAD);
            match cfg.lead {
                Some(l) => s.with_lead(l),
                None => s,
            }
        }),
        // The source's requests are shown (below): `identify/1` announced.
        identify: true,
        // Only the channels played: none without a sound card.
        audio_channels: asked.clone(),
        ..InputConfig::new(&cfg.source)
    }
}

/// A picture that came: made ready to draw (reconstructed, tone-mapped as it needs),
/// counted in what was seen and handed to `latest`, the window woken.
#[inline]
pub(super) fn on_video(
    mut v: idn_open_protocol::input::VideoIn,
    cfg: &Config,
    input: &Input,
    pics: &mut Pictures,
    link: &Link,
    latest: &Latest,
    woken: &impl Fn(),
) {
    let (w, h) = (v.picture.width, v.picture.height);
    // On the GPU (§E.27). Read back only for what needs the samples
    // here: HDR the GPU couldn't tone-map, tone-mapped on the CPU.
    let mut on_gpu = v.gpu.take();
    // SpeedHQ as coefficients: reconstructed there, as a picture
    // handed over there; on the CPU what the GPU can't take.
    rebuild(&mut v.picture, &mut on_gpu, pics, input, &cfg.source);
    if v.picture.planes.len() < 3 || w == 0 || h == 0 {
        return;
    }
    // HDR on the GPU: tone-mapped there into RGBA (the CPU's
    // arithmetic), else read back for the CPU's. HDR decoded on the
    // CPU: its planes up and tone-mapped on the GPU (less to upload
    // than its RGBA, none of the work here), else on the CPU.
    let Some((toned, toned_from_memory)) =
        tone_hdr(&mut v, &mut on_gpu, (w, h), &cfg.gpu, pics, link)
    else {
        return;
    };
    let kind = if let Some(rgba) = toned {
        Kind::GpuRgba(rgba)
    } else if let Some(picture) = on_gpu {
        let cb = &v.picture.planes[1];
        Kind::Gpu {
            chroma: (cb.width as u32, cb.height as u32),
            picture,
            rgb: v.rgb,
        }
    } else if v.rgb.transfer == Transfer::Sdr {
        let mut it = v.picture.planes.into_iter();
        let (y, cb, cr) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        Kind::Planes {
            chroma: (cb.width as u32, cb.height as u32),
            y: y.data,
            cb: cb.data,
            cr: cr.data,
            rgb: v.rgb,
        }
    } else {
        // PQ / HLG: tone-mapped to SDR on the CPU, as the library does.
        // Into memory an earlier picture left (every byte of it is written).
        let mut rgba = Plane::buffer(w * h * 4);
        idn_open_protocol::color::planes_to_rgba_into(
            &v.picture.planes,
            w,
            h,
            AlphaMode::Opaque,
            &v.rgb,
            &mut rgba,
        );
        v.picture.recycle();
        Kind::Rgba(rgba)
    };
    {
        let mut s = link.seen.lock_ok();
        s.last_picture = Some(std::time::Instant::now());
        s.pictures += 1;
        s.size = Some((w as u32, h as u32));
        s.frame_rate = (v.header.frame_rate_d > 0)
            .then(|| v.header.frame_rate_n as f64 / v.header.frame_rate_d as f64);
        // (Decoded or handed over there: not a CPU's picture put
        // there to be tone-mapped.)
        s.on_gpu = matches!(kind, Kind::Gpu { .. } | Kind::GpuRgba(_)) && !toned_from_memory;
        s.via = v.via;
    }
    let picture = Picture {
        width: w as u32,
        height: h as u32,
        kind,
    };
    // By time: queued with its moment, shown at its refresh. (The
    // screen is still woken: one due by the next refresh goes at
    // once.)
    match v.present_at.filter(|_| cfg.lead.is_some()) {
        Some(at) => latest.put_timed(at, picture),
        None => latest.put(picture),
    }
    woken();
}

/// A picture's SpeedHQ coefficients, if it came as them, reconstructed: on the GPU into
/// `on_gpu` (the planes kept for their sizes), else on the CPU into `picture`.
#[inline]
fn rebuild(
    picture: &mut idn_open_protocol::shq::Picture,
    on_gpu: &mut Option<idn_open_protocol::gpu::GpuPicture>,
    pics: &mut Pictures,
    input: &Input,
    source: &str,
) {
    let Pictures {
        recon, on_gpu_said, ..
    } = pics;
    if let Some(c) = picture.coefficients.take() {
        let rebuilt = recon.reconstruct_gpu_or_cpu(&c);
        if let Some(n) = recon.take_note() {
            eprintln!("idn-display: {}: {}", source, n.line());
            // The input's own decoder from now on (all the cores).
            if n.gpu_gone() {
                input.set_coefficients(false);
            }
        }
        match rebuilt {
            idn_shq_gpu::Rebuilt::Gpu(g) => {
                if !*on_gpu_said {
                    eprintln!("idn-display: SpeedHQ reconstructed on the GPU");
                    *on_gpu_said = true;
                }
                picture.planes = c
                    .planes
                    .iter()
                    .map(|p| idn_open_protocol::shq::Plane {
                        width: p.width,
                        height: p.height,
                        data: Vec::new(),
                    })
                    .collect();
                *on_gpu = Some(g);
            }
            idn_shq_gpu::Rebuilt::Cpu(p) => *picture = p,
        }
    }
}

/// An HDR picture tone-mapped on the GPU where it can be (one there read back for the
/// CPU where not): what was tone-mapped, and whether from a picture in memory. `None`:
/// it can't be shown.
#[inline]
fn tone_hdr(
    v: &mut idn_open_protocol::input::VideoIn,
    on_gpu: &mut Option<idn_open_protocol::gpu::GpuPicture>,
    (w, h): (usize, usize),
    gpu: &Option<idn_open_protocol::gpu::GpuHandIn>,
    pics: &mut Pictures,
    link: &Link,
) -> Option<(Option<idn_open_protocol::gpu::GpuPicture>, bool)> {
    let Pictures {
        tone,
        down,
        unshown_said,
        ..
    } = pics;
    let mut toned = None;
    let mut toned_from_memory = false;
    if let Some(g) = &*on_gpu
        && v.rgb.transfer != Transfer::Sdr
    {
        let Some(hand) = gpu else { return None };
        toned = tone.map(hand, g, (w as u32, h as u32), &v.rgb);
        if toned.is_none() {
            match g.read_planes_kept(hand, down) {
                Ok(data) => {
                    for (pl, d) in v.picture.planes.iter_mut().zip(data) {
                        pl.data = d;
                    }
                    *on_gpu = None;
                }
                // Not shown: said once (the screen stayed black
                // with nothing in the log), and counted.
                Err(e) => {
                    if !*unshown_said {
                        eprintln!(
                            "idn-display: HDR pictures on the GPU can't be tone-mapped there nor read back ({e}): not shown"
                        );
                        *unshown_said = true;
                    }
                    link.seen.lock_ok().unshown += 1;
                    return None;
                }
            }
        }
    } else if v.rgb.transfer != Transfer::Sdr
        && let Some(hand) = gpu
    {
        toned = tone.map_planes(hand, &v.picture.planes, (w as u32, h as u32), &v.rgb);
        toned_from_memory = toned.is_some();
    }
    Some((toned, toned_from_memory))
}

/// The source's capabilities: whether it takes keyboard and mouse, over a session
/// trusted for it.
pub(super) fn on_capabilities(xml: &str, input: &Input, link: &Link) {
    let (k, v) = idn_open_protocol::remote::CAPABILITY;
    let takes = xml.contains(&format!("{k}=\"{v}\""));
    let st = input.stats();
    let trusted = st.encrypted
        && (st.site_trust || st.linked)
        && link
            .peer
            .as_deref()
            .is_none_or(|p| st.peer_fp.as_deref() == Some(p));
    if takes && !trusted {
        eprintln!(
            "idn-display: the source takes keyboard and mouse, but not over a session with {}: not sent",
            if link.peer.is_some() {
                "the computer chosen"
            } else {
                "a site member or a linked computer"
            }
        );
    }
    link.controllable.store(takes && trusted, Ordering::Relaxed);
}

/// The connection's state, in what was seen.
pub(super) fn on_state(st: idn_open_protocol::input::ConnectionState, link: &Link) {
    // A new session (or none): control waits for its capabilities.
    link.controllable.store(false, Ordering::Relaxed);
    use idn_open_protocol::input::ConnectionState as C;
    let mut s = link.seen.lock_ok();
    match st {
        C::Connected(_) => s.connected = true,
        C::Routed { name, .. } => {
            s.connected = true;
            s.routed_to = Some(name);
        }
        C::Connecting => s.connected = false,
        C::Lost(why) => {
            s.connected = false;
            s.reason = why;
            // (Said again when a routing source sends it on again.)
            s.routed_to = None;
        }
    }
}

/// The channels chosen of a sound block, at their level: buffers kept from block to block.
#[derive(Default)]
pub(super) struct Picked {
    channels: Vec<Vec<f32>>,
    /// Each one's place here and the output it goes to.
    map: Vec<(usize, u16)>,
}

impl Picked {
    /// Holds the channels `found` (its index in `from`, its output) at `gain`, and nothing
    /// of the block before.
    fn take(&mut self, from: &[Vec<f32>], found: &[(usize, u16)], gain: f32) {
        self.channels.resize_with(found.len(), Vec::new);
        self.map.clear();
        for (k, (own, &(i, o))) in self.channels.iter_mut().zip(found).enumerate() {
            own.clear();
            own.extend(from[i].iter().map(|x| x * gain));
            self.map.push((k, o));
        }
    }
}

/// A sound block played on the card's lane (when there is one): the channels chosen at
/// their level, by time or by level; once a second the lane's figures in what was seen, and
/// what it needs of a synced input's delay.
#[inline]
pub(super) fn on_audio(
    a: idn_open_protocol::input::AudioIn,
    lane: Option<&idn_audio::Lane>,
    input: &Input,
    link: &Link,
    picked: &mut Picked,
    sound_last: &mut Option<std::time::Instant>,
    sound_said: &mut Option<std::time::Instant>,
) {
    if let Some(lane) = lane {
        // Its site time when it is on our grandmaster: played by time,
        // at the latency `lane_ms` gives (by level without one).
        let at =
            idn_open_protocol::audio::site_time(a.header.timestamp, a.header.metadata.as_deref());
        lane.follow_delay(lane_ms(
            lane.latency_ms(),
            at.is_some(),
            a.present_site_us,
            a.header.timestamp,
        ));
        let sound = link.sound.lock_ok().clone();
        match sound {
            // Left and right on the card's first two outputs.
            None => {
                let map: &[(usize, u16)] = &[(0, 0), (1, 1)][..a.channels.len().min(2)];
                lane.push_timed(a.header.sample_rate, &a.channels, Some(map), at);
            }
            // The channels chosen, in order, at their level (§D.8).
            Some((chosen, gain)) => {
                let have = a.source_channels();
                let found = picks(&chosen, have.as_deref(), a.channels.len());
                picked.take(&a.channels, &found, gain);
                lane.push_timed(
                    a.header.sample_rate,
                    &picked.channels,
                    Some(&picked.map[..]),
                    at,
                );
            }
        }
        *sound_last = Some(std::time::Instant::now());
        if sound_said.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            *sound_said = Some(std::time::Instant::now());
            link.seen.lock_ok().sound = Some(lane.stats());
            // What it needs of its group's delay, as its card is now, and the lane's margin
            // by how far the delay holds that.
            let card = lane
                .card_need()
                .filter(|_| at.is_some() && a.present_at.is_some());
            let hold = *link.hold.lock_ok();
            let sync = input.stats().sync;
            let (sound, short) = sound_and_delay(card, hold, sync.as_ref());
            input.set_sync_sound(sound);
            lane.cover_margin(short);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_picked_hold_nothing_of_the_block_before() {
        let block = |n: usize, v: f32| vec![vec![v; n], vec![v + 1.0; n], vec![v + 2.0; n]];
        let mut p = Picked::default();
        p.take(&block(480, 10.0), &[(2, 0), (0, 1), (1, 2)], 1.0);
        assert_eq!(p.channels[0], vec![12.0; 480]);
        assert_eq!(p.map, [(0, 0), (1, 1), (2, 2)]);
        // Fewer channels, a shorter block, another level.
        p.take(&block(96, 1.0), &[(1, 3)], 0.5);
        assert_eq!(p.channels, [vec![1.0; 96]]);
        assert_eq!(p.map, [(0, 3)]);
        // More again.
        p.take(&block(120, 4.0), &[(0, 0), (0, 1)], 2.0);
        assert_eq!(p.channels, [vec![8.0; 120], vec![8.0; 120]]);
        assert_eq!(p.map, [(0, 0), (1, 1)]);
    }
}
