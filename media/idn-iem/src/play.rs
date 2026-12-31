//! Playing a mix through the system's sound card with cpal (feature `play`): Linux (ALSA),
//! Windows (WASAPI), macOS (Core Audio). A phone app uses its own low-latency output
//! (AAudio/Oboe, AVAudioEngine) and [`Receiver::render_timed`] instead.

use crate::receiver::Receiver;
use cpal::traits::{DeviceTrait, StreamTrait};
use idn_audio::name_of;

/// The mix playing on a sound card until dropped.
pub struct Player {
    _stream: cpal::Stream,
    /// The device's rate and channels.
    pub rate: u32,
    pub channels: u16,
    pub device: String,
}

/// Frames of a device's block there is room for from the start.
const ROOM: usize = 8_192;

/// The site's time now, while this machine follows the site clock (as the Node says).
fn site_time() -> Option<i128> {
    match idn_audio::timed::now() {
        (at, idn_sound::time::Clock::Site(_)) => Some(at),
        _ => None,
    }
}

fn build_out<T: cpal::SizedSample + cpal::FromSample<f32> + Send + 'static>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    rx: Receiver,
) -> Result<cpal::Stream, cpal::Error> {
    let ch = usize::from(config.channels.max(1));
    let lost = rx.clone();
    let mut block: Vec<f32> = Vec::with_capacity(2 * ROOM);
    let mut asked = false;
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            // The device's own thread made real-time at its first callback, as the desk's
            // cards' are: late by a few ms, the card's buffer runs empty.
            if !asked {
                asked = true;
                idn_common::rt::flush_denormals();
                if idn_common::switches::on("IDN_CARD_REALTIME") {
                    idn_common::rt::audio_this_thread_from_callback();
                }
            }
            let ts = info.timestamp();
            let heard_in = ts.playback.duration_since(ts.callback);
            // (Longer than the room only on a device's odd first call.)
            block.resize(2 * (data.len() / ch), 0.0);
            rx.render_timed(&mut block, heard_in.as_nanos() as i64);
            for (f, &[l, r]) in data.chunks_exact_mut(ch).zip(block.as_chunks::<2>().0) {
                if ch == 1 {
                    f[0] = T::from_sample(0.5 * (l + r));
                } else {
                    f[0] = T::from_sample(l);
                    f[1] = T::from_sample(r);
                    for x in &mut f[2..] {
                        *x = T::from_sample(0.0);
                    }
                }
            }
        },
        move |e: cpal::Error| {
            // (Each counted: a glitch left no trace.)
            lost.note_output_error();
            match e.kind() {
                // (It plays on: a glitch, moved to the new default output, no real-time
                // priority.)
                cpal::ErrorKind::Xrun
                | cpal::ErrorKind::DeviceChanged
                | cpal::ErrorKind::RealtimeDenied => {}
                _ => lost.set_output_error(Some(e.to_string())),
            }
        },
        None,
    )
}

impl Player {
    /// Plays `rx`'s mix on `device` (its name or identifier, or a part of it, as every
    /// IDN program takes a sound card: [`idn_audio::find_device`]; `None`: the default
    /// output), at 48 kHz where the device takes it, else converted to its rate. An output
    /// lost while it plays is `rx`'s to say ([`Receiver::set_output_error`]).
    pub fn start(rx: &Receiver, device: Option<&str>) -> Result<Player, String> {
        let dev = idn_audio::find_device(device, false).map_err(|e| e.to_string())?;
        let def = dev.default_output_config().map_err(|e| e.to_string())?;
        let channels = def.channels().max(1);
        // About 5 ms a callback (the system may give more).
        let mut tries = vec![(48_000u32, cpal::BufferSize::Fixed(240))];
        tries.push((48_000, cpal::BufferSize::Default));
        if def.sample_rate() != 48_000 {
            tries.push((def.sample_rate(), cpal::BufferSize::Default));
        }
        rx.set_site_clock(Some(std::sync::Arc::new(site_time)));
        let mut last = String::new();
        for (rate, buffer_size) in tries {
            let config = cpal::StreamConfig {
                channels,
                sample_rate: rate,
                buffer_size,
            };
            if let Err(e) = rx.prepare_output(rate) {
                last = e.to_string();
                continue;
            }
            let out = rx.clone();
            let s = match def.sample_format() {
                cpal::SampleFormat::I16 => build_out::<i16>(&dev, config, out),
                cpal::SampleFormat::I32 => build_out::<i32>(&dev, config, out),
                cpal::SampleFormat::U16 => build_out::<u16>(&dev, config, out),
                _ => build_out::<f32>(&dev, config, out),
            };
            match s {
                Ok(s) => {
                    s.play().map_err(|e| e.to_string())?;
                    rx.set_output_error(None);
                    return Ok(Player {
                        _stream: s,
                        rate,
                        channels,
                        device: name_of(&dev),
                    });
                }
                Err(e) => last = e.to_string(),
            }
        }
        Err(format!("sound output {}: {last}", name_of(&dev)))
    }
}
