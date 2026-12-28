//! Playing a mix through the system's sound card with cpal (feature `play`): Linux (ALSA), Windows (WASAPI), macOS (Core Audio). A phone app
//! uses its own low-latency output (AAudio/Oboe, AVAudioEngine) and
//! [`Receiver::render`](crate::receiver::Receiver::render) instead.

use crate::receiver::Receiver;
use cpal::traits::{DeviceTrait, StreamTrait};
use idn_audio::name_of;
use idn_voice_audio::Resampler;

/// The mix playing on a sound card until dropped.
pub struct Player {
    _stream: cpal::Stream,
    /// The device's rate and channels.
    pub rate: u32,
    pub channels: u16,
    pub device: String,
}

/// The mix at 48 kHz made the device's rate: two converters and what they gave.
struct Out {
    rx: Receiver,
    conv: Option<(Resampler, Resampler)>,
    l: Vec<f32>,
    r: Vec<f32>,
    pos: usize,
    block: Vec<f32>,
    mono_l: Vec<f32>,
    mono_r: Vec<f32>,
}

/// The converter's delay, ms: half its 32 taps, at the mix's rate.
const CONVERTER_MS: f32 = 16.0 * 1000.0 / crate::RATE as f32;

/// How long what is made next waits behind the `waiting` frames made and not played yet, at
/// the device's `rate`, ms; through the converter if `converted`. A device that takes
/// anything but whole 5 ms frames leaves a part of one each time.
fn held_ms(waiting: usize, rate: u32, converted: bool) -> f32 {
    let conversion = if converted { CONVERTER_MS } else { 0.0 };
    waiting as f32 * 1000.0 / rate.max(1) as f32 + conversion
}

impl Out {
    /// [`held_ms`] now, for a device at `rate`.
    fn held_ms(&self, rate: u32) -> f32 {
        held_ms(
            self.l.len().saturating_sub(self.pos),
            rate,
            self.conv.is_some(),
        )
    }

    /// The next `frames` frames as (left, right).
    fn fill(&mut self, frames: usize, mut put: impl FnMut(usize, f32, f32)) {
        for k in 0..frames {
            while self.pos >= self.l.len() {
                self.l.clear();
                self.r.clear();
                self.pos = 0;
                self.block.resize(2 * crate::FRAME_SAMPLES, 0.0);
                self.rx.render(&mut self.block);
                match &mut self.conv {
                    None => {
                        for [l, r] in self.block.as_chunks::<2>().0 {
                            self.l.push(*l);
                            self.r.push(*r);
                        }
                    }
                    Some((a, b)) => {
                        self.mono_l.clear();
                        self.mono_r.clear();
                        for [l, r] in self.block.as_chunks::<2>().0 {
                            self.mono_l.push(*l);
                            self.mono_r.push(*r);
                        }
                        a.process(&self.mono_l, &mut self.l);
                        b.process(&self.mono_r, &mut self.r);
                        let n = self.l.len().min(self.r.len());
                        self.l.truncate(n);
                        self.r.truncate(n);
                    }
                }
            }
            put(k, self.l[self.pos], self.r[self.pos]);
            self.pos += 1;
        }
    }
}

fn build_out<T: cpal::SizedSample + cpal::FromSample<f32> + Send + 'static>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut out: Out,
) -> Result<cpal::Stream, cpal::Error> {
    let ch = usize::from(config.channels.max(1));
    let rate = config.sample_rate;
    let (rx, lost) = (out.rx.clone(), out.rx.clone());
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
            // (Until heard, the block itself, and what waits before the next frame made.)
            let d = ts.playback.duration_since(ts.callback);
            let buffered = data.len() / ch;
            rx.set_output_latency_ms(
                d.as_secs_f32() * 1000.0
                    + buffered as f32 * 1000.0 / rate as f32
                    + out.held_ms(rate),
            );
            let frames = data.len() / ch;
            out.fill(frames, |k, l, r| {
                let f = &mut data[k * ch..(k + 1) * ch];
                if ch == 1 {
                    f[0] = T::from_sample(0.5 * (l + r));
                } else {
                    f[0] = T::from_sample(l);
                    f[1] = T::from_sample(r);
                    for x in &mut f[2..] {
                        *x = T::from_sample(0.0);
                    }
                }
            });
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
        let mut last = String::new();
        for (rate, buffer_size) in tries {
            let config = cpal::StreamConfig {
                channels,
                sample_rate: rate,
                buffer_size,
            };
            let out = Out {
                rx: rx.clone(),
                conv: (rate != crate::RATE).then(|| {
                    (
                        Resampler::new(crate::RATE, rate),
                        Resampler::new(crate::RATE, rate),
                    )
                }),
                l: Vec::new(),
                r: Vec::new(),
                pos: 0,
                block: Vec::new(),
                mono_l: Vec::new(),
                mono_r: Vec::new(),
            };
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What waits between the mix and the device counts: the rest of a frame, and the
    /// converter's 16 samples at 48 kHz.
    #[test]
    fn what_waits_before_the_device_counts() {
        let near = |a: f32, b: f32| assert!((a - b).abs() < 0.01, "{a}, not {b}");
        // A callback of whole frames leaves nothing.
        near(held_ms(0, 48_000, false), 0.0);
        // 512 samples taken of three frames of 240: 208 left.
        near(held_ms(3 * 240 - 512, 48_000, false), 4.33);
        // Converted, with nothing left, and with half a frame at 44.1 kHz.
        near(held_ms(0, 44_100, true), 0.33);
        near(held_ms(110, 44_100, true), 2.83);
    }

    /// The converter's delay is the figure counted: an impulse comes out that much later.
    #[test]
    fn the_converter_is_as_late_as_counted() {
        let mut conv = Resampler::new(crate::RATE, 96_000);
        let mut x = vec![0.0f32; 480];
        x[100] = 1.0;
        // (What it gives out by the time each sample went in.)
        let mut out = Vec::new();
        let mut given = 0;
        for (i, v) in x.iter().enumerate() {
            conv.process(std::slice::from_ref(v), &mut out);
            if let Some(at) = out[given..].iter().position(|v| *v > 0.5) {
                assert!(at < 4);
                let ms = (i - 100) as f32 * 1000.0 / crate::RATE as f32;
                assert!((ms - CONVERTER_MS).abs() < 0.05, "{ms} ms");
                return;
            }
            given = out.len();
        }
        panic!("the impulse never came out");
    }
}
