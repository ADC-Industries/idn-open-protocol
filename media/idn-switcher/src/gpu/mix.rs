//! The program mixed in linear light ([`Mixing::Linear`]), beside the compositor's own way, which
//! mixes the samples as they are ([`Mixing::Coded`], `compose.wgsl`).
//!
//! Each picture is made light once, when it is new ([`ToWorking`]): from its place among the
//! compositor's pictures, or straight from its own buffer where it is on this GPU, of 16 bits
//! too. One that came with more than its 8 bits ([`Original`]) is made light from that. The
//! layers are mixed there (`mix.wgsl`), and every picture that is wanted is made from
//! that one mix ([`FromWorking`]): the 8-bit program where the coded way puts it, and for an HDR
//! program its 16-bit picture too, of which the 8-bit one is the SDR copy.
//!
//! What only goes through is not changed: a picture alone at its own size is composed the coded
//! way ([`plain`]), and unscaled ones come out of the light as they went in, so nothing moves
//! when a dissolve starts.

use super::upload::{same_device, whole_words};
use super::working::{Chroma, FORMAT, FromWorking, Light, ToWorking, readable};
use super::*;
use crate::frame::{OnGpu, Original, Samples};
use idn_open_protocol::color::linear::{Shoulder, Space};
use idn_open_protocol::color::{AlphaMode, ColorConfig, Matrix, Primaries, Transfer};
use idn_open_protocol::gpu::{
    Bind, Buffers, GpuHandIn, GpuPicture, PlaneAt, compute_pipeline, slot_layout,
};
use idn_open_protocol::picture::{Depth, PictureDesc};
use idn_open_protocol::shq::Fourcc;
use std::sync::Weak;
use wgpu::util::DeviceExt as _;

/// What dissolves, soft edges, transparency and scaling are worked out on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mixing {
    /// The samples as they come, as the CPU compositor does: half of white and black is 126.
    #[default]
    Coded,
    /// Light: half of white and black is half the light, 180. Takes more of the GPU, and
    /// memory there: 8 bytes for each pixel of each picture shown and of the program.
    Linear,
}

/// An HDR program's colours, and those of a source in its transfer.
pub(super) fn hdr_colours(transfer: Transfer) -> ColorConfig {
    ColorConfig {
        matrix: Matrix::Bt2020,
        transfer,
        primaries: Primaries::Bt2020,
        ..Default::default()
    }
}

/// How a picture is made light.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct How {
    /// Its chroma interpolated: it is about to be scaled.
    smooth: bool,
    /// Its alpha counts; else it is opaque, as on a bus.
    alpha: bool,
    /// Not light but its levels: a luma wipe's pattern.
    levels: bool,
}

/// A picture the mix needs.
struct Want {
    pic: Arc<Frame>,
    how: How,
}

/// The pictures the mix of `s` takes, by layer: the program, the preview while any of it shows,
/// a transition's material.
fn wanted(s: &Scene) -> [Option<Want>; LAYERS] {
    let want = |l: &Layer, how: How| Want {
        pic: l.pic.clone(),
        how: How {
            smooth: !how.levels && (how.smooth || !l.exact()),
            alpha: how.alpha && l.pic.a.is_some(),
            ..how
        },
    };
    let bus = How {
        smooth: false,
        alpha: false,
        levels: false,
    };
    let preview = s.transition.as_ref().and_then(|(l, kind, t)| {
        let shows = *t > 0.0 && !matches!(kind, Kind::Cut | Kind::Stinger(_));
        // (A zoom keys it over the program, at another size, until it fills the frame.)
        let zoom = *kind == Kind::Zoom && *t < 1.0;
        let how = How {
            smooth: zoom,
            alpha: zoom,
            ..bus
        };
        shows.then(|| want(l, how))
    });
    let luma = matches!(&s.transition, Some((_, Kind::Luma { .. }, _)));
    let material = if luma {
        let how = How {
            levels: true,
            ..bus
        };
        s.pattern.as_ref().map(|l| want(l, how))
    } else {
        let how = How { alpha: true, ..bus };
        s.stinger.as_ref().map(|l| want(l, how))
    };
    [Some(want(&s.program, bus)), preview, material]
}

/// Whether an SDR program is just a picture at its own size in the program's own colours, with
/// nothing mixed: the coded way then gives its samples as they are, at less cost.
pub(super) fn plain(s: &Scene) -> bool {
    let still = s
        .transition
        .as_ref()
        .is_none_or(|(_, kind, t)| *t <= 0.0 || matches!(kind, Kind::Cut | Kind::Stinger(_)));
    let usual = |p: &Frame| {
        let (c, d) = (p.color, ColorConfig::default());
        p.original.is_none()
            && p.gpu
                .as_ref()
                .is_none_or(|g| g.picture.desc.depth == Depth::Eight)
            && (c.matrix, c.limited, c.transfer, c.primaries)
                == (d.matrix, d.limited, d.transfer, d.primaries)
    };
    still && s.stinger.is_none() && s.ftb <= 0.0 && s.program.exact() && usual(&s.program.pic)
}

/// Where each of `want` goes among the places holding `held`, and whether it must be made there:
/// one already held stays, a new one takes a place nothing in `want` needs.
fn places<K: Copy + PartialEq>(
    held: [Option<K>; LAYERS],
    want: [Option<K>; LAYERS],
) -> [Option<(usize, bool)>; LAYERS] {
    let mut keep = held.map(|h| h.is_some() && want.contains(&h));
    let mut now = held;
    want.map(|w| {
        w?;
        if let Some(r) = (0..LAYERS).find(|&r| keep[r] && now[r] == w) {
            return Some((r, false));
        }
        let r = (0..LAYERS)
            .find(|&r| !keep[r])
            .expect("a place for each layer");
        (keep[r], now[r]) = (true, w);
        Some((r, true))
    })
}

/// A picture made light and kept while it is shown.
#[derive(Default)]
struct Kept {
    light: Option<Light>,
    /// Which picture it is of. (Held weakly: its own memory goes back as soon as nothing shows
    /// it. While it is, no other has its address.)
    of: Option<(Weak<Frame>, How)>,
    /// Where its 16-bit samples go up, for one that came with them in memory.
    wide: Option<wgpu::Buffer>,
}

/// A picture to be made light this frame.
struct Make {
    place: usize,
    want: Want,
    /// Where it lies already; else it goes up among the compositor's pictures, its planes at
    /// `offs`.
    there: Option<GpuPicture>,
    offs: [u32; 4],
}

/// One frame's pictures for the mix.
pub(super) struct Lit {
    /// Each layer's place.
    at: [Option<usize>; LAYERS],
    makes: Vec<Make>,
}

/// The passes of the linear mix and what they keep on the GPU.
pub(super) struct LinearMix {
    hand: GpuHandIn,
    to: ToWorking,
    from: FromWorking,
    mix: (wgpu::ComputePipeline, wgpu::BindGroupLayout),
    pack: (wgpu::ComputePipeline, wgpu::BindGroupLayout),
    kept: [Kept; LAYERS],
    space: Space,
    /// How light above the SDR white is brought under it, on the way in and out.
    shoulder: Shoulder,
    /// Bound for a layer that isn't there.
    nothing: Option<Light>,
    mixed: Option<Light>,
    /// An HDR program's 16-bit pictures, planes apart: each its own for as long as it is held
    /// (by the frame under way, then by what takes it on the GPU).
    sixteen: Buffers,
}

/// The 16-bit programs kept to be written again: two under way, one going out, and two held by
/// what takes them.
pub(super) const SIXTEENS: usize = 5;

impl LinearMix {
    fn new(hand: GpuHandIn) -> LinearMix {
        let d = &hand.device;
        LinearMix {
            to: ToWorking::new(d),
            from: FromWorking::new(d),
            mix: compute_pipeline(
                d,
                "mix",
                idn_open_protocol::scale::TAPS_WGSL.to_owned() + include_str!("../mix.wgsl"),
                &[
                    Bind::Uniform,
                    Bind::Uniform,
                    Bind::Texels,
                    Bind::Texels,
                    Bind::Texels,
                    Bind::Store(FORMAT),
                ],
            ),
            pack: compute_pipeline(
                d,
                "pack 16 bits",
                include_str!("../pack.wgsl"),
                &[Bind::Uniform, Bind::Read, Bind::Write],
            ),
            hand,
            kept: Default::default(),
            space: Space::of(&ColorConfig::default()),
            shoulder: Shoulder::default(),
            nothing: None,
            mixed: None,
            sixteen: LinearMix::sixteens(),
        }
    }

    fn sixteens() -> Buffers {
        Buffers::new(
            "program, 16 bits",
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            SIXTEENS,
        )
    }

    /// Its pictures' memory given back; the passes stay.
    pub fn let_go(&mut self) {
        self.kept = Default::default();
        self.mixed = None;
        self.sixteen = LinearMix::sixteens();
    }

    /// `size` of light in `slot`: what is there, or new.
    fn room(
        slot: &mut Option<Light>,
        device: &wgpu::Device,
        (w, h): (usize, usize),
    ) -> Result<(), String> {
        let (w, h) = (w as u32, h as u32);
        if slot.as_ref().is_none_or(|l| (l.width, l.height) != (w, h)) {
            // (The old one's memory first.)
            *slot = None;
            let light = Light::new(device, w, h).map_err(|e| format!("{}{e}", crate::TOO_LARGE))?;
            *slot = Some(light);
        }
        Ok(())
    }

    /// Places for the pictures of a program of `size` in `space`, with room for each and for
    /// the mix, light above the SDR white brought under it by `shoulder`. `Err` where the GPU has
    /// no room; nothing is held of a new picture until [`done`](Self::done).
    fn choose(
        &mut self,
        want: [Option<Want>; LAYERS],
        size: (usize, usize),
        (space, shoulder): (Space, Shoulder),
    ) -> Result<Lit, String> {
        if (space, shoulder) != (self.space, self.shoulder) {
            (self.space, self.shoulder) = (space, shoulder);
            self.kept.iter_mut().for_each(|k| k.of = None);
        }
        let device = self.hand.device.clone();
        Self::room(&mut self.nothing, &device, (1, 1))?;
        Self::room(&mut self.mixed, &device, size)?;
        let held = [0, 1, 2].map(|r| self.kept[r].of.as_ref().map(|(p, how)| (p.as_ptr(), *how)));
        let asked = [0, 1, 2].map(|k| want[k].as_ref().map(|w| (Arc::as_ptr(&w.pic), w.how)));
        let at = places(held, asked);
        let mut makes = Vec::new();
        for (w, at) in want.into_iter().zip(at) {
            let (Some(want), Some((place, true))) = (w, at) else {
                continue;
            };
            let p = &want.pic;
            let k = &mut self.kept[place];
            k.of = None;
            Self::room(&mut k.light, &device, (p.width, p.height))?;
            let there = self.whole(place, &want).or_else(|| {
                let g = p.gpu.as_ref()?;
                on_this_gpu(&device, g, p.color, p, want.how)
            });
            makes.push(Make {
                place,
                want,
                there,
                offs: [0; 4],
            });
        }
        Ok(Lit {
            at: at.map(|a| a.map(|(place, _)| place)),
            makes,
        })
    }

    /// `want`'s picture as its source sent it, on this GPU. `None` for one that is no more than
    /// its 8 bits, or can't be used here; or with alpha that counts, which an original doesn't
    /// have; or whose levels are asked for, which are those of the 8 bits.
    fn whole(&mut self, place: usize, want: &Want) -> Option<GpuPicture> {
        let p = &want.pic;
        let plain = !want.how.alpha && !want.how.levels;
        let Original { color, samples } = p.original.as_deref().filter(|_| plain)?;
        match samples {
            Samples::OnGpu(g) => on_this_gpu(&self.hand.device, g, *color, p, want.how),
            Samples::Here(planes) => {
                let from = std::time::Instant::now();
                let up = self.sent_up(place, want, *color, planes);
                p.went_up(from.elapsed());
                up
            }
        }
    }

    /// The 16-bit planes `samples` (4:2:2, in the colours `color`) of `want`'s picture, written
    /// into a buffer of `place`'s: the picture there. `None` where they can't be.
    fn sent_up(
        &mut self,
        place: usize,
        want: &Want,
        color: ColorConfig,
        samples: &[Vec<u16>; 3],
    ) -> Option<GpuPicture> {
        let p = &want.pic;
        let desc = PictureDesc::sixteen(Fourcc::Shq2, p.width as u32, p.height as u32, 16)
            .with_color(looked_at(color, want.how));
        let mut end = 0;
        let mut planes = Vec::with_capacity(3);
        for (&(width, height), s) in desc.plane_sizes().iter().zip(samples) {
            if s.len() != width as usize * height as usize {
                return None;
            }
            planes.push(PlaneAt {
                offset: end,
                row_bytes: width * 2,
                width,
                height,
            });
            end += round4(s.len() * 2) as u64;
        }
        let d = &self.hand.device;
        let lim = d.limits();
        if end == 0 || end > lim.max_buffer_size.min(lim.max_storage_buffer_binding_size) {
            return None;
        }
        let wide = &mut self.kept[place].wide;
        if wide.as_ref().is_none_or(|b| b.size() != end) {
            *wide = Some(d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("a picture's 16 bits"),
                size: end,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        let buffer = wide.as_ref()?.clone();
        let picture = GpuPicture::new(Arc::new(buffer), planes, desc);
        if !readable(d, &picture) {
            return None;
        }
        // (After what the frame before reads of it: the queue keeps the order.)
        for (at, s) in picture.planes.iter().zip(samples) {
            let (whole, tail) = whole_words(bytemuck::cast_slice(s));
            if !whole.is_empty() {
                self.hand
                    .queue
                    .write_buffer(&picture.buffer, at.offset, whole);
            }
            if let Some(tail) = tail {
                let at = at.offset + whole.len() as u64;
                self.hand.queue.write_buffer(&picture.buffer, at, &tail);
            }
        }
        Some(picture)
    }

    /// Records the frame's mix: its new pictures (those that went up are in `pics`) made light,
    /// the layers mixed as the tables `globals` and `layers` say, and the 8-bit program made
    /// of it in `eight`.
    pub fn record(
        &self,
        enc: &mut wgpu::CommandEncoder,
        lit: &Lit,
        pics: &wgpu::Buffer,
        (globals, layers): (&wgpu::Buffer, &wgpu::Buffer),
        eight: &GpuPicture,
    ) -> Result<(), String> {
        let d = &self.hand.device;
        let gone = || "GPU: a picture's light is missing".to_owned();
        for m in &lit.makes {
            let light = self.kept[m.place].light.as_ref().ok_or_else(gone)?;
            let up;
            let picture = match &m.there {
                Some(p) => p,
                None => {
                    up = among(pics, &m.want, m.offs);
                    &up
                }
            };
            let made = if m.want.how.levels {
                self.to.record_levels(d, enc, picture, light)
            } else {
                let chroma = match m.want.how.smooth {
                    true => Chroma::Smooth,
                    false => Chroma::Repeated,
                };
                self.to
                    .record(d, enc, picture, chroma, self.space, self.shoulder, light)
            };
            made.map_err(|e| format!("GPU: {e}"))?;
        }
        let mixed = self.mixed.as_ref().ok_or_else(gone)?;
        let nothing = self.nothing.as_ref().ok_or_else(gone)?;
        let layer = |k: usize| {
            let light = lit.at[k].and_then(|place| self.kept[place].light.as_ref());
            wgpu::BindingResource::TextureView(&light.unwrap_or(nothing).view)
        };
        let resources = [
            globals.as_entire_binding(),
            layers.as_entire_binding(),
            layer(0),
            layer(1),
            layer(2),
            wgpu::BindingResource::TextureView(&mixed.view),
        ];
        let groups = (mixed.width.div_ceil(8), mixed.height.div_ceil(8));
        pass(d, enc, "mix", &self.mix, resources, groups);
        self.from
            .record(d, enc, mixed, self.space, self.shoulder, eight)
            .map_err(|e| format!("GPU: {e}"))
    }

    /// Records the 16-bit program made from the frame's mix ([`record`](Self::record)d
    /// before): the picture `desc` says, its planes apart in a buffer no one else holds.
    pub fn record_sixteen(
        &mut self,
        enc: &mut wgpu::CommandEncoder,
        desc: PictureDesc,
    ) -> Result<GpuPicture, String> {
        let d = &self.hand.device;
        let Some(mixed) = &self.mixed else {
            return Err("GPU: a mix is missing".into());
        };
        let (planes, bytes) = slot_layout(&desc.plane_sizes(), desc.depth);
        let picture = GpuPicture::new(self.sixteen.get(d, bytes), planes, desc);
        self.from
            .record(d, enc, mixed, self.space, self.shoulder, &picture)
            .map_err(|e| format!("GPU: {e}"))?;
        Ok(picture)
    }

    /// Records `picture` ([`record_sixteen`](Self::record_sixteen)'s) packed as P216 (4:2:2) or
    /// P016 (4:2:0) into `out`, to be read back.
    pub fn pack(
        &self,
        enc: &mut wgpu::CommandEncoder,
        picture: &GpuPicture,
        out: &wgpu::Buffer,
    ) -> Result<(), String> {
        let d = &self.hand.device;
        let [y, cb, cr] = picture.planes[..] else {
            return Err("GPU: a program that isn't three planes".into());
        };
        let job: Vec<u8> = [
            [y.offset as u32, cb.offset as u32, cr.offset as u32, 0],
            [y.row_bytes, cb.row_bytes, cr.row_bytes, 0],
            [y.width, y.height, cb.width, cb.height],
        ]
        .concat()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        let job = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("pack 16 bits"),
            contents: &job,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let resources = [
            job.as_entire_binding(),
            picture.buffer.as_entire_binding(),
            out.as_entire_binding(),
        ];
        // (A word of luma, or a pair of chroma, to an invocation.)
        let groups = (cb.width.div_ceil(8), y.height.div_ceil(8));
        pass(d, enc, "pack 16 bits", &self.pack, resources, groups);
        Ok(())
    }

    /// The frame is on its way: its new pictures are held from now on.
    pub fn done(&mut self, lit: Lit) {
        for m in lit.makes {
            self.kept[m.place].of = Some((Arc::downgrade(&m.want.pic), m.want.how));
        }
    }
}

/// The passes of a linear mix, made (their shaders compiled) by one compositor for another on
/// the same device.
pub(crate) struct MixPasses(LinearMix);

/// `color` with the alpha counting or not, as `how` says.
fn looked_at(color: ColorConfig, how: How) -> ColorConfig {
    ColorConfig {
        wire_alpha: match how.alpha {
            true => color.wire_alpha,
            false => AlphaMode::Opaque,
        },
        ..color
    }
}

/// `g`, `p`'s samples or its original's in the colours `color`, where it lies on `device`, when
/// it can be read there.
fn on_this_gpu(
    device: &wgpu::Device,
    g: &OnGpu,
    color: ColorConfig,
    p: &Frame,
    how: How,
) -> Option<GpuPicture> {
    let mut picture = g.picture.clone();
    picture.desc.color = looked_at(color, how);
    let size = (picture.desc.width as usize, picture.desc.height as usize);
    (size == (p.width, p.height)
        && same_device(&g.hand.device, device)
        && readable(device, &picture))
    .then_some(picture)
}

/// `want`'s picture as it went up among the compositor's, its planes at `offs` in `pics`
/// ([`layout_of`], 4:2:0 ones kept so).
fn among(pics: &wgpu::Buffer, want: &Want, offs: [u32; 4]) -> GpuPicture {
    let p = &want.pic;
    let layout = if kept_420(p, true) {
        Fourcc::Shq0
    } else if p.a.is_some() {
        Fourcc::Shq7
    } else {
        Fourcc::Shq2
    };
    let desc = PictureDesc::eight(layout, p.width as u32, p.height as u32)
        .with_color(looked_at(p.color, want.how));
    let planes = desc
        .plane_sizes()
        .iter()
        .zip(offs)
        .map(|(&(width, height), offset)| PlaneAt {
            offset: offset.into(),
            row_bytes: width,
            width,
            height,
        })
        .collect();
    GpuPicture::new(Arc::new(pics.clone()), planes, desc)
}

/// Records one pass of `shader` over `groups` workgroups, `resources` bound in order.
pub(super) fn pass<const N: usize>(
    device: &wgpu::Device,
    enc: &mut wgpu::CommandEncoder,
    label: &str,
    (pipeline, layout): &(wgpu::ComputePipeline, wgpu::BindGroupLayout),
    resources: [wgpu::BindingResource<'_>; N],
    groups: (u32, u32),
) {
    let entries: Vec<wgpu::BindGroupEntry<'_>> = resources
        .into_iter()
        .zip(0u32..)
        .map(|(resource, binding)| wgpu::BindGroupEntry { binding, resource })
        .collect();
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &entries,
    });
    let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &bind, &[]);
    pass.dispatch_workgroups(groups.0, groups.1, 1);
}

impl Gpu {
    /// Its linear mix's passes, for another compositor on this device; `None`: never made.
    pub(crate) fn into_mix(self) -> Option<MixPasses> {
        let mut linear = self.linear?;
        linear.let_go();
        Some(MixPasses(linear))
    }

    /// Takes `passes`, unless it has its own or they are another device's.
    pub(crate) fn give_mix(&mut self, passes: MixPasses) {
        if self.linear.is_none() && same_device(&passes.0.hand.device, &self.device) {
            self.linear = Some(passes.0);
        }
    }

    /// The linear mix's part of a frame before its commands: places for the pictures of `s`,
    /// and those that are new and not on this GPU written for upload.
    pub(super) fn light_up(&mut self, s: &Scene) -> Result<Lit, String> {
        let hand = self.hand_in();
        let program = self
            .hdr
            .as_ref()
            .map_or_else(ColorConfig::default, |h| hdr_colours(h.transfer));
        let linear = self.linear.get_or_insert_with(|| LinearMix::new(hand));
        let light = (Space::of(&program), self.shoulder);
        let mut lit = linear.choose(wanted(s), (s.width, s.height), light)?;
        // The coded HDR program's pictures aren't needed beside these.
        if let Some(h) = self.hdr.as_mut() {
            h.let_go_pictures();
        }
        let up: Vec<&Arc<Frame>> = lit
            .makes
            .iter()
            .filter(|m| m.there.is_none())
            .map(|m| &m.want.pic)
            .collect();
        // (4:2:0 pictures with their own chroma rows, whatever the program is written in.)
        let offs = self.upload(&up, true, false)?;
        let up = lit.makes.iter_mut().filter(|m| m.there.is_none());
        for (m, offs) in up.zip(offs) {
            m.offs = offs;
        }
        Ok(lit)
    }
}

#[cfg(test)]
mod tests;
