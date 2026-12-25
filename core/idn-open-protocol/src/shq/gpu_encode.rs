//! SpeedHQ encoding on the application's GPU (new format, §3.3–§3.10), for pictures that
//! are already there (§E.27): the same bitstream as [`super::encode::encode`] in compact
//! mode, without the picture coming to this memory and without the CPU's cores.
//!
//! Two passes. *Blocks*, one workgroup per 8×8 block, an invocation per sample:
//! gathered (edges repeated, as the CPU does), transformed (the exact separable DCT),
//! quantised (the same tables and rounding), DC chosen by the same rules (flat blocks,
//! short DC, DC-only rounding), the AC levels kept in zigzag order with their code
//! length. *Rows*, one workgroup per macroblock row (rows are independent, §3.3.2), an
//! invocation per macroblock: each one's kind (skipped, REPEAT / DCONLY / FULL and the
//! cheaper mode) and size, prefix sums for the skip runs and the bit offsets, then every
//! macroblock's variable-length codes written LSB-first at its offset in the row's
//! region. The CPU reads back the rows' lengths, then only the bits, and frames them as
//! the CPU encoder does.
//!
//! 4:2:0 and 4:2:2 (SHQ0, SHQ2), 8-bit; anything else, or a row past its region (noise
//! at very high quality), is `None`: the CPU encodes it.

use super::Fourcc;
use super::encode::EncodeOptions;
use super::layout::{TRAILER, chunk_len, mb_counts, new_header, push_chunk};
use super::vlc::{DC_CHROMA_VLC, DC_LUMA_VLC, INTRA_QUANT, ZIGZAG, ac_words};
use crate::gpu::{GpuHandIn, GpuPicture};

/// Words of a block's record: flags, DC, AC code bits, 32 words of 63 levels (i16 pairs).
const RECORD: u32 = 35;

const SHADER: &str = include_str!("gpu_encode.wgsl");

/// Buffers sized for one picture size and layout.
struct Sized {
    key: (usize, usize, Fourcc),
    blk: wgpu::Buffer,
    rows_out: wgpu::Buffer,
    mbs: wgpu::Buffer,
    lens: wgpu::Buffer,
    lens_read: wgpu::Buffer,
    out_read: wgpu::Buffer,
    cap_words: u32,
}

/// The encoder on one device; not shared between threads (callers hold it under a lock).
pub struct GpuShqEncoder {
    hand: GpuHandIn,
    layout: wgpu::BindGroupLayout,
    blocks: wgpu::ComputePipeline,
    rows: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    tf: wgpu::Buffer,
    tu: wgpu::Buffer,
    quality: Option<u8>,
    /// Buffers for the sizes encoded lately, the newest last: a picture and its proxy
    /// each frame would else have made them anew twice a frame.
    sized: Vec<Sized>,
}

// SAFETY: wgpu's types are Send and Sync (checked in crate::gpu).
unsafe impl Send for GpuShqEncoder {}

fn wait(hand: &GpuHandIn, sub: Option<wgpu::SubmissionIndex>) -> Option<()> {
    hand.device
        .poll(wgpu::PollType::Wait {
            submission_index: sub,
            timeout: Some(std::time::Duration::from_secs(2)),
        })
        .ok()
        .map(|_| ())
}

fn map_read(hand: &GpuHandIn, b: &wgpu::Buffer, len: u64) -> Option<Vec<u8>> {
    let slice = b.slice(..len);
    crate::gpu::map_read(&hand.device, slice, None).ok()?;
    let v = slice.get_mapped_range().ok().map(|r| r.to_vec());
    b.unmap();
    v
}

impl GpuShqEncoder {
    /// The encoder on `hand`'s device, or why the device can't run it (e.g. Windows' FXC
    /// couldn't compile its shader, 2026-11-05): its errors caught here, so the device's
    /// other users (a switcher's compositor) go on and SpeedHQ is encoded on the CPU.
    pub fn new(hand: &GpuHandIn) -> Result<GpuShqEncoder, String> {
        let validation = hand.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let internal = hand.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let e = Self::make(hand);
        let errors = [
            crate::gpu::block_on(internal.pop()),
            crate::gpu::block_on(validation.pop()),
        ];
        match errors.into_iter().flatten().next() {
            Some(err) => Err(err.to_string()),
            None => Ok(e),
        }
    }

    fn make(hand: &GpuHandIn) -> GpuShqEncoder {
        let d = &hand.device;
        // The picture, blocks, parameters, quantiser and codes; then rows, lengths and
        // macroblocks out.
        use crate::gpu::Bind::{Read, Write};
        let label = "SpeedHQ encode";
        let binds = [Read, Write, Read, Read, Read, Write, Write, Write];
        let layout = crate::gpu::compute_layout(d, label, &binds);
        let mains = ["blocks", "rows"];
        let [blocks, rows] = crate::gpu::compute_pipelines(d, label, SHADER, &layout, mains);
        let storage = |size: u64, label| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        // The code tables (they don't change).
        let mut tu = vec![0u32; 64 + 64 * 41 + 24];
        for (i, &z) in ZIGZAG.iter().enumerate() {
            tu[i] = u32::from(z);
        }
        let (ac, dc) = (64, 64 + 64 * 41);
        tu[ac..dc].copy_from_slice(ac_words().as_flattened());
        for (i, c) in DC_LUMA_VLC.iter().chain(&DC_CHROMA_VLC).enumerate() {
            tu[dc + i] = c.word();
        }
        let tu_buf = storage((tu.len() * 4) as u64, "SpeedHQ codes");
        hand.queue.write_buffer(
            &tu_buf,
            0,
            &tu.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>(),
        );
        GpuShqEncoder {
            hand: hand.clone(),
            blocks,
            rows,
            layout,
            params: storage(64 * 4, "SpeedHQ params"),
            tf: storage(192 * 4, "SpeedHQ quantiser"),
            tu: tu_buf,
            quality: None,
            sized: Vec::new(),
        }
    }

    /// The basis and the quantiser for quality `q`.
    fn tables(&mut self, q: u8) {
        if self.quality == Some(q) {
            return;
        }
        let mut tf = vec![0f32; 192];
        for u in 0..8 {
            for x in 0..8 {
                let c = if u == 0 {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    1.0
                };
                tf[8 * u + x] = (c / 2.0
                    * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0).cos())
                    as f32;
            }
        }
        let s_q = 100 - i32::from(q);
        for k in 1..64 {
            let m = i32::from(INTRA_QUANT[k]) * s_q;
            tf[64 + k] = 16.0 / m as f32;
            tf[128 + k] = (32767 / m).min(2047) as f32;
        }
        let bytes: Vec<u8> = tf.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.hand.queue.write_buffer(&self.tf, 0, &bytes);
        self.quality = Some(q);
    }

    /// `pic` (planes Y, Cb, Cr laid out as [`GpuPicture`] says) encoded as `fourcc` at
    /// `width` × `height` with `opt` (new format, compact): the same bytes the CPU
    /// encoder's layout has. `None` where this can't (another format, a row past its
    /// region, a GPU error): encode on the CPU.
    pub fn encode(
        &mut self,
        pic: &GpuPicture,
        fourcc: Fourcc,
        width: usize,
        height: usize,
        opt: &EncodeOptions,
    ) -> Option<Vec<u8>> {
        if !opt.new_format || !opt.compact || opt.high_precision || pic.planes.len() < 3 {
            return None;
        }
        if !matches!(fourcc, Fourcc::Shq0 | Fourcc::Shq2) {
            return None;
        }
        let (order, _) = fourcc.blocks();
        let nb = order.len() as u32;
        let (cmw, cmh) = fourcc.mb_size(1);
        let q = opt.quality.clamp(1, 99);
        let short = opt.short_dc && q <= 86;
        self.tables(q);
        let (cols, rows) = mb_counts(width, height);
        let (cols, rows) = (cols as u32, rows as u32);
        let key = (width, height, fourcc);
        if let Some(k) = self.sized.iter().position(|s| s.key == key) {
            let s = self.sized.remove(k);
            self.sized.push(s);
        } else {
            if self.sized.len() >= 3 {
                self.sized.remove(0);
            }
            let d = &self.hand.device;
            let blocks = u64::from(cols * rows * nb);
            // A row's region: its raw samples and a quarter more, and some to spare.
            let cap_words =
                ((16 * width * if fourcc == Fourcc::Shq0 { 3 } else { 4 } / 2) * 5 / 4 / 4 + 1024)
                    as u32;
            let buf = |size: u64, usage, label| {
                d.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage,
                    mapped_at_creation: false,
                })
            };
            use wgpu::BufferUsages as U;
            self.sized.push(Sized {
                key: (width, height, fourcc),
                blk: buf(blocks * u64::from(RECORD) * 4, U::STORAGE, "SpeedHQ blocks"),
                rows_out: buf(
                    u64::from(rows) * u64::from(cap_words) * 4,
                    U::STORAGE | U::COPY_SRC,
                    "SpeedHQ rows",
                ),
                mbs: buf(
                    u64::from(cols * rows) * 16,
                    U::STORAGE,
                    "SpeedHQ macroblocks",
                ),
                lens: buf(
                    u64::from(rows).max(1) * 4,
                    U::STORAGE | U::COPY_SRC,
                    "SpeedHQ lengths",
                ),
                lens_read: buf(
                    u64::from(rows).max(1) * 4,
                    U::MAP_READ | U::COPY_DST,
                    "SpeedHQ lengths read",
                ),
                out_read: buf(
                    u64::from(rows) * u64::from(cap_words) * 4,
                    U::MAP_READ | U::COPY_DST,
                    "SpeedHQ out read",
                ),
                cap_words,
            });
        }
        let s = self.sized.last().expect("made above");
        let mut pr = [0u32; 64];
        pr[..7].copy_from_slice(&[
            cols,
            rows,
            nb,
            cmw as u32,
            cmh as u32,
            u32::from(short),
            s.cap_words,
        ]);
        for (k, p) in pic.planes.iter().take(3).enumerate() {
            pr[8 + 4 * k..12 + 4 * k].copy_from_slice(&[
                p.offset as u32,
                p.row_bytes,
                p.width,
                p.height,
            ]);
        }
        for (b, &(pl, dx, dy)) in order.iter().enumerate() {
            pr[20 + 3 * b..23 + 3 * b].copy_from_slice(&[pl as u32, dx as u32, dy as u32]);
        }
        let q_ = &self.hand.queue;
        q_.write_buffer(
            &self.params,
            0,
            &pr.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>(),
        );
        fn entry(binding: u32, b: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: b.as_entire_binding(),
            }
        }
        let group = self
            .hand
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    entry(0, &pic.buffer),
                    entry(1, &s.blk),
                    entry(2, &self.params),
                    entry(3, &self.tf),
                    entry(4, &self.tu),
                    entry(5, &s.rows_out),
                    entry(6, &s.lens),
                    entry(7, &s.mbs),
                ],
            });
        let n_blocks = cols * rows * nb;
        let mut enc = self.hand.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_bind_group(0, &group, &[]);
            pass.set_pipeline(&self.blocks);
            pass.dispatch_workgroups(n_blocks.min(65535), n_blocks.div_ceil(65535), 1);
        }
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_bind_group(0, &group, &[]);
            pass.set_pipeline(&self.rows);
            pass.dispatch_workgroups(rows, 1, 1);
        }
        enc.copy_buffer_to_buffer(&s.lens, 0, &s.lens_read, 0, u64::from(rows) * 4);
        wait(&self.hand, q_.submit([enc.finish()]))?;
        let lens: Vec<u32> = map_read(&self.hand, &s.lens_read, u64::from(rows) * 4)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        if lens.iter().any(|l| l >> 31 != 0) {
            return None;
        }
        // Each row's used words, one after another.
        let mut enc = self.hand.device.create_command_encoder(&Default::default());
        let mut at = 0u64;
        let mut where_ = Vec::with_capacity(lens.len());
        for (r, &l) in lens.iter().enumerate() {
            let words = u64::from(l.div_ceil(4));
            if words > 0 {
                enc.copy_buffer_to_buffer(
                    &s.rows_out,
                    r as u64 * u64::from(s.cap_words) * 4,
                    &s.out_read,
                    at,
                    words * 4,
                );
            }
            where_.push(at);
            at += words * 4;
        }
        wait(&self.hand, q_.submit([enc.finish()]))?;
        let data = if at > 0 {
            map_read(&self.hand, &s.out_read, at)?
        } else {
            Vec::new()
        };
        let mut out = new_header(fourcc, width, height, q, false, short).to_vec();
        out.reserve(data.len() + chunk_len(0) * lens.len() + TRAILER.len());
        for (&l, &w) in lens.iter().zip(&where_) {
            push_chunk(&mut out, &data[w as usize..w as usize + l as usize]);
        }
        out.extend_from_slice(&TRAILER);
        Some(out)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::gpu::block_on;
    use crate::gpu::slot_layout;
    use crate::shq::encode::{EncodeInput, encode};
    use crate::shq::{Limits, Plane, VideoParams, decode, golden};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn hand() -> Option<GpuHandIn> {
        hand_and_name().map(|(hand, _)| hand)
    }

    /// The GPU, and its name with its driver's: what its rounding depends on.
    fn hand_and_name() -> Option<(GpuHandIn, String)> {
        let mut d = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        d.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(d);
        let adapter = block_on(instance.request_adapter(&Default::default())).ok()?;
        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu {
            return None;
        }
        let (device, queue) = block_on(adapter.request_device(&Default::default())).ok()?;
        let name = format!("{} {} {}", info.name, info.driver, info.driver_info);
        Some((GpuHandIn { device, queue }, name.replace(['\t', '\n'], " ")))
    }

    /// A picture with flat areas, gradients, edges and noise.
    fn picture(w: usize, h: usize, cw: usize, ch: usize) -> Vec<Plane> {
        let mut seed = 12345u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) as u8
        };
        let mut plane = |pw: usize, ph: usize, k: usize| {
            let mut d = vec![0u8; pw * ph];
            for y in 0..ph {
                for x in 0..pw {
                    d[y * pw + x] = match (x * 4 / pw, y * 3 / ph) {
                        (0, _) => 16 + 60 * k as u8,          // flat
                        (1, _) => (16 + (x + y) % 200) as u8, // gradient
                        (2, 0) => {
                            if (x / 7 + y / 5) % 2 == 0 {
                                30
                            } else {
                                220
                            }
                        } // edges
                        _ => 16 + noise() % 220,              // noise
                    };
                }
            }
            Plane {
                width: pw,
                height: ph,
                data: d,
            }
        };
        vec![plane(w, h, 0), plane(cw, ch, 1), plane(cw, ch, 2)]
    }

    fn psnr(a: &[u8], b: &[u8]) -> f64 {
        let mse = a
            .iter()
            .zip(b)
            .map(|(&x, &y)| (x as f64 - y as f64).powi(2))
            .sum::<f64>()
            / a.len() as f64;
        if mse == 0.0 {
            99.0
        } else {
            10.0 * (255.0f64 * 255.0 / mse).log10()
        }
    }

    /// `planes` in a GPU buffer, laid out as the IDN programs lay out theirs.
    fn upload(hand: &GpuHandIn, planes: &[Plane]) -> GpuPicture {
        let sizes: Vec<(u32, u32)> = planes
            .iter()
            .map(|p| (p.width as u32, p.height as u32))
            .collect();
        let (at, bytes) = slot_layout(&sizes);
        let mut data = vec![0u8; bytes as usize];
        for (p, a) in planes.iter().zip(&at) {
            for y in 0..p.height {
                let o = a.offset as usize + y * a.row_bytes as usize;
                data[o..o + p.width].copy_from_slice(&p.data[y * p.width..(y + 1) * p.width]);
            }
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        GpuPicture {
            buffer: Arc::new(buffer),
            planes: at,
        }
    }

    /// The GPU's bitstream decodes as the CPU's does: 4:2:2 and 4:2:0, short DC on and
    /// off, three qualities, odd sizes (partial blocks and MBs, blocks outside the
    /// picture), rows of more MBs than the rows pass has invocations, and flat pictures
    /// (skip runs). Skipped without a GPU.
    #[test]
    fn the_gpu_encodes_as_the_cpu_does() {
        let Some(hand) = hand() else {
            idn_common::testing::skip("gpu", "no Vulkan GPU here");
            return;
        };
        let mut gpu = GpuShqEncoder::new(&hand).unwrap();
        // (Also rows wider than the rows pass's 256 invocations, tiny pictures, and a flat
        // one with a few boxes: long skip runs, REPEAT and DCONLY.)
        for (fourcc, (w, h), flat) in [
            (Fourcc::Shq2, (1920usize, 1080usize), false),
            (Fourcc::Shq0, (1918, 1078), false),
            (Fourcc::Shq2, (1278, 718), false),
            (Fourcc::Shq2, (7678, 40), false),
            (Fourcc::Shq0, (40, 24), false),
            (Fourcc::Shq2, (9, 7), false),
            (Fourcc::Shq2, (1920, 1080), true),
            (Fourcc::Shq0, (7680, 64), true),
        ] {
            let (cw, ch) = fourcc.plane_sizes(w, h)[1];
            let mut planes = picture(w, h, cw, ch);
            if flat {
                for (k, p) in planes.iter_mut().enumerate() {
                    for y in 0..p.height {
                        for x in 0..p.width {
                            p.data[y * p.width + x] = if (x / 24) % 37 == 3 && y < 20 {
                                200
                            } else if (x / 8) % 53 == 7 {
                                90 + (y % 4) as u8
                            } else {
                                100 + k as u8
                            };
                        }
                    }
                }
            }
            let pic = upload(&hand, &planes);
            for (q, short) in [(92u8, false), (80, true), (60, false)] {
                let opt = EncodeOptions {
                    quality: q,
                    short_dc: short,
                    ..Default::default()
                };
                let g = gpu
                    .encode(&pic, fourcc, w, h, &opt)
                    .expect("encoded on the GPU");
                let c = encode(
                    &EncodeInput {
                        fourcc,
                        width: w,
                        height: h,
                        planes: &planes,
                        precise: None,
                    },
                    &opt,
                );
                let vp = VideoParams {
                    fourcc: fourcc.bytes(),
                    width: w as u32,
                    height: h as u32,
                    field_id: 0,
                };
                let dg = decode(&vp, &g, &Limits::default()).expect("the GPU's decodes");
                let dc = decode(&vp, &c, &Limits::default()).expect("the CPU's decodes");
                let same = g.iter().zip(&c).filter(|(a, b)| a == b).count();
                #[allow(clippy::needless_range_loop)]
                for k in 0..3 {
                    let pg = psnr(&dg.planes[k].data, &planes[k].data);
                    let pc = psnr(&dc.planes[k].data, &planes[k].data);
                    eprintln!(
                        "{fourcc:?} {w}x{h} flat {flat} q{q} short {short} plane {k}: GPU {pg:.2} dB, CPU {pc:.2} dB ({} / {} bytes, {:.1}% the same)",
                        g.len(),
                        c.len(),
                        100.0 * same as f64 / c.len().max(1) as f64
                    );
                    assert!(
                        pg > pc - 0.3,
                        "{fourcc:?} q{q} plane {k}: {pg} against {pc}"
                    );
                }
            }
        }
    }

    /// The GPU encoder's recorded outputs, each GPU's under its name.
    const GPU: &str = "shq-golden-gpu.txt";

    /// The options tried on the GPU: usual, short DC, and coarse.
    fn options() -> [(&'static str, EncodeOptions); 3] {
        [(98u8, false), (80, true), (60, false)].map(|(quality, short_dc)| {
            let name = match quality {
                98 => "q98",
                80 => "q80 short",
                _ => "q60",
            };
            let opt = EncodeOptions {
                quality,
                short_dc,
                ..Default::default()
            };
            (name, opt)
        })
    }

    /// Every recorded case encoded on this GPU, and the GPU's name before each.
    fn gpu_outputs() -> Option<(String, BTreeMap<String, String>)> {
        let (hand, name) = hand_and_name()?;
        let mut gpu = GpuShqEncoder::new(&hand).unwrap();
        let mut out = BTreeMap::new();
        for fourcc in [Fourcc::Shq0, Fourcc::Shq2] {
            for (w, h, flat) in golden::SIZES {
                let pic = upload(&hand, &golden::picture(fourcc, w, h, flat));
                let vp = golden::params(fourcc, w, h);
                for (what, opt) in options() {
                    let payload = gpu
                        .encode(&pic, fourcc, w, h, &opt)
                        .expect("encoded on the GPU");
                    out.insert(
                        format!("{name}: {fourcc:?} {w}x{h} {what}"),
                        golden::line(&vp, &payload),
                    );
                }
            }
        }
        Some((name, out))
    }

    /// The GPU's bytes are the ones recorded on this GPU with this driver (another's
    /// arithmetic may round a level the other way). Skipped where none were.
    #[test]
    fn the_gpu_encodes_as_recorded() {
        let Some((name, got)) = gpu_outputs() else {
            idn_common::testing::skip("gpu", "no Vulkan GPU here");
            return;
        };
        let want = golden::recorded(GPU);
        let prefix = format!("{name}: ");
        if !want.keys().any(|case| case.starts_with(&prefix)) {
            idn_common::testing::skip("gpu", format!("nothing recorded for {name}"));
            return;
        }
        for (case, out) in &got {
            assert_eq!(want.get(case), Some(out), "{case}");
        }
    }

    #[test]
    #[ignore = "records the outputs the_gpu_encodes_as_recorded checks"]
    fn record_gpu_outputs() {
        let (_, got) = gpu_outputs().expect("a Vulkan GPU");
        let mut all = golden::recorded(GPU);
        all.extend(got);
        golden::record(GPU, &all);
    }

    /// Where every block is flat no arithmetic can round: the GPU's bytes are the CPU's,
    /// whatever the GPU (headers, chunks, block order, DC codes, skip runs and modes).
    #[test]
    fn flat_blocks_are_the_cpus_bytes() {
        let Some(hand) = hand() else {
            idn_common::testing::skip("gpu", "no Vulkan GPU here");
            return;
        };
        let mut gpu = GpuShqEncoder::new(&hand).unwrap();
        for fourcc in [Fourcc::Shq0, Fourcc::Shq2] {
            for (w, h, _) in golden::SIZES {
                let planes: Vec<Plane> = fourcc
                    .plane_sizes(w, h)
                    .into_iter()
                    .enumerate()
                    .map(|(pl, (width, height))| Plane {
                        width,
                        height,
                        data: (0..width * height)
                            .map(|i| {
                                let (bx, by) = (i % width / 8, i / width / 8);
                                // Steps of every size, and stretches with none.
                                match bx / 6 % 3 {
                                    0 => (bx * 37 + by * 91 + 50 * pl) as u8,
                                    1 => 128 + (bx % 2) as u8,
                                    _ => 128,
                                }
                            })
                            .collect(),
                    })
                    .collect();
                let pic = upload(&hand, &planes);
                for (what, opt) in options() {
                    let cpu = encode(
                        &EncodeInput {
                            fourcc,
                            width: w,
                            height: h,
                            planes: &planes,
                            precise: None,
                        },
                        &opt,
                    );
                    let gpu = gpu.encode(&pic, fourcc, w, h, &opt);
                    assert!(gpu == Some(cpu), "{fourcc:?} {w}x{h} {what}");
                }
            }
        }
    }
}
