//! Drawing a picture on a surface: placed as its view says (fitted with its aspect kept by
//! default, black around; turned, filled, stretched, inside an overscan, a video wall's
//! tile; idn-display.md §D.8), a still picture in its place (the fallback's logo or
//! slides), the identify overlay over it, and a thumbnail of it all.

use crate::receive::{Kind, Picture};
use crate::view::{Placement, View};
use idn_common::sync::LockOk as _;
use idn_open_protocol::gpu::{self, Bind, ErrorSlot};

/// The view's part of the turned picture over the viewport (`area`: left, top, width,
/// height of it, 0 to 1) and its turn (`turn.x`: 0, 1, 2 or 3 quarter turns clockwise),
/// shared by both shaders.
const VIEW: &str = r#"
struct Out { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
struct V { area: vec4<f32>, turn: vec4<f32> };

fn turned(a: vec2<f32>, r: f32) -> vec2<f32> {
    if (r < 0.5) { return a; }
    if (r < 1.5) { return vec2<f32>(a.y, 1.0 - a.x); }
    if (r < 2.5) { return vec2<f32>(1.0 - a.x, 1.0 - a.y); }
    return vec2<f32>(1.0 - a.y, a.x);
}

fn place(i: u32, v: V) -> Out {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: Out;
    o.pos = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.uv = turned(v.area.xy + uv * v.area.zw, v.turn.x);
    return o;
}
"#;

/// A fullscreen triangle, sampling the picture over the viewport it is given.
const SHADER: &str = r#"
@group(0) @binding(0) var pic: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
@group(0) @binding(2) var<uniform> vw: V;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    return place(i, vw);
}

@fragment
fn fs(i: Out) -> @location(0) vec4<f32> {
    return vec4<f32>(textureSample(pic, smp, i.uv).rgb, 1.0);
}

// The overlay: its own alpha, blended over.
@fragment
fn fs_over(i: Out) -> @location(0) vec4<f32> {
    return textureSample(pic, smp, i.uv);
}
"#;

/// The 10-bit picture on an 8-bit target (after [`SHADER`] and
/// `idn_open_protocol::color::linear::wgsl`): dithered last, at the target's own pixels, so
/// that placing and scaling it can't undo that. A colour that is an 8-bit one comes out as it.
const SHADER_FINE: &str = r#"
@fragment
fn fs_fine(i: Out) -> @location(0) vec4<f32> {
    let c = clamp(textureSample(pic, smp, i.uv).rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    let t = threshold(u32(i.pos.x), u32(i.pos.y));
    return vec4<f32>(floor(c * 255.0 + vec3<f32>(t)) / 255.0, 1.0);
}
"#;

const SHADER_YUV: &str = r#"
struct K { a: vec4<f32>, b: vec4<f32> };
@group(0) @binding(0) var py: texture_2d<f32>;
@group(0) @binding(1) var pcb: texture_2d<f32>;
@group(0) @binding(2) var pcr: texture_2d<f32>;
@group(0) @binding(3) var smp: sampler;
@group(0) @binding(4) var<uniform> k: K;
@group(0) @binding(5) var<uniform> vw: V;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    return place(i, vw);
}

@fragment
fn fs(i: Out) -> @location(0) vec4<f32> {
    // k.a: Y' scale, Y' offset, Cr→R, Cb→G; k.b: Cr→G, Cb→B.
    let y = (textureSample(py, smp, i.uv).r - k.a.y) * k.a.x;
    let cb = textureSample(pcb, smp, i.uv).r - 128.0 / 255.0;
    let cr = textureSample(pcr, smp, i.uv).r - 128.0 / 255.0;
    let rgb = vec3<f32>(y + k.a.z * cr, y + k.a.w * cb + k.b.x * cr, y + k.b.y * cb);
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

/// The shader's terms for `c` (SDR): Y' scale, Y' offset (of 1), Cr→R, Cb→G, Cr→G, Cb→B.
pub fn terms(c: &idn_open_protocol::color::ColorConfig) -> [f32; 8] {
    let t = c.rgb_terms(255.0);
    [
        t.y as f32,
        (t.black / 255.0) as f32,
        t.cr_r as f32,
        t.cb_g as f32,
        t.cr_g as f32,
        t.cb_b as f32,
        0.0,
        0.0,
    ]
}

/// The view uniform's bytes for a placement: the area and the turn.
fn view_bytes(p: &Placement) -> Vec<u8> {
    let [a0, b0, a1, b1] = p.uv;
    [
        a0,
        b0,
        a1 - a0,
        b1 - b0,
        (p.rotation / 90) as f32,
        0.0,
        0.0,
        0.0,
    ]
    .iter()
    .flat_map(|v| v.to_le_bytes())
    .collect()
}

/// The picture as the GPU holds it.
enum Held {
    Rgba(wgpu::Texture),
    /// Y, Cb, Cr textures and the terms' buffer.
    Yuv([wgpu::Texture; 3], wgpu::Buffer),
}

impl Held {
    /// The pipeline that draws it, as [`Renderer::record`] numbers them.
    fn drawn_by(&self) -> u8 {
        match self {
            Held::Yuv(..) => 1,
            Held::Rgba(t) if t.format() == RGB10 => 3,
            Held::Rgba(_) => 0,
        }
    }
}

/// An RGB picture's texture, of 8 bits a colour or of 10.
const RGBA8: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const RGB10: wgpu::TextureFormat = wgpu::TextureFormat::Rgb10a2Unorm;

/// A picture on the GPU: its textures, their bind group (with its view's buffer), its
/// size and its chroma planes' size.
struct Shown {
    held: Held,
    group: wgpu::BindGroup,
    size: (u32, u32),
    chroma: Option<(u32, u32)>,
    view: wgpu::Buffer,
}

/// What is drawn: the feed's picture, the still one (logo, slide), or black.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Feed,
    Still,
    Black,
}

/// For games (`--game`): pictures shown as soon as they're drawn (R.25 stage 2).
pub static GAME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Immediate, else mailbox, for games; else the screen's refresh (FIFO).
fn present_mode(game: bool, modes: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    [wgpu::PresentMode::Immediate, wgpu::PresentMode::Mailbox]
        .into_iter()
        .find(|m| game && modes.contains(m))
        .unwrap_or(wgpu::PresentMode::Fifo)
}

/// The pipelines for one target format: the RGBA picture, the one of 10 bits a colour, the
/// Y'CbCr one, the overlay.
struct Pipes {
    fine: wgpu::RenderPipeline,
    rgba: wgpu::RenderPipeline,
    yuv: wgpu::RenderPipeline,
    over: wgpu::RenderPipeline,
}

impl Pipes {
    fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        layout: &wgpu::BindGroupLayout,
        layout_yuv: &wgpu::BindGroupLayout,
    ) -> Pipes {
        let module = gpu::shader(device, "display", format!("{VIEW}{SHADER}"));
        let module_yuv = gpu::shader(device, "display yuv", format!("{VIEW}{SHADER_YUV}"));
        let pipe = |module: &wgpu::ShaderModule,
                    layout: &wgpu::BindGroupLayout,
                    fs: &str,
                    blend: Option<wgpu::BlendState>| {
            let target = wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            };
            gpu::render_pipeline(device, "display", module, layout, fs, target)
        };
        // (A target of more than 8 bits takes the picture as it is.)
        use wgpu::TextureFormat as F;
        let fine = if matches!(format, F::Rgba8Unorm | F::Bgra8Unorm) {
            let sums = idn_open_protocol::color::linear::wgsl();
            let source = format!("{sums}{VIEW}{SHADER}{SHADER_FINE}");
            let module = gpu::shader(device, "display 10 bits", source);
            pipe(&module, layout, "fs_fine", None)
        } else {
            pipe(&module, layout, "fs", None)
        };
        Pipes {
            fine,
            rgba: pipe(&module, layout, "fs", None),
            yuv: pipe(&module_yuv, layout_yuv, "fs", None),
            over: pipe(
                &module,
                layout,
                "fs_over",
                Some(wgpu::BlendState::ALPHA_BLENDING),
            ),
        }
    }
}

pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    pipes: Pipes,
    /// For thumbnails (RGBA), made the first time one is asked for.
    thumb_pipes: Option<Pipes>,
    layout: wgpu::BindGroupLayout,
    layout_yuv: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// The overlay's: its pixels stay sharp.
    nearest: wgpu::Sampler,
    /// The feed's picture, the still one, the overlay.
    picture: Option<Shown>,
    still: Option<Shown>,
    overlay: Option<Shown>,
    /// What is drawn, and how the feed's picture is placed.
    pub mode: Mode,
    pub view: View,
    /// The GPU's name, for the log.
    pub adapter: String,
    /// It is a software one (llvmpipe, WARP: wgpu's `DeviceType::Cpu`), drawing on the
    /// CPU's cores.
    pub software: bool,
    /// The device's errors (out of memory, lost) as the drawing and as the receiver see
    /// them: each takes its own.
    errors: ErrorSlot,
    errors_in: ErrorSlot,
}

/// `device`'s uncaptured errors kept, the first until taken, once for the drawing and once
/// for the receiver, whose work is on the same device. (wgpu's own handler panics: in the
/// receiver's thread that left the last picture standing, said to be playing.)
fn keep_errors(device: &wgpu::Device) -> (ErrorSlot, ErrorSlot) {
    let slots = (ErrorSlot::default(), ErrorSlot::default());
    let (draw, input) = slots.clone();
    device.on_uncaptured_error(std::sync::Arc::new(move |e: wgpu::Error| {
        for s in [&draw, &input] {
            s.lock_ok().get_or_insert_with(|| e.to_string());
        }
    }));
    slots
}

/// Why a draw didn't reach the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotDrawn {
    pub why: String,
    /// The window can't be seen now (covered, minimised, the screen asleep): the GPU is not
    /// at fault, and a new process would draw no more.
    pub unseen: bool,
}

impl NotDrawn {
    fn failed(why: String) -> NotDrawn {
        NotDrawn { why, unseen: false }
    }
}

/// A texture of `size` and `format` to draw from.
fn texture(
    device: &wgpu::Device,
    (w, h): (u32, u32),
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("picture"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

/// Writes `data` (rows of `w * bpp` bytes) into `tex`.
fn write(queue: &wgpu::Queue, tex: &wgpu::Texture, data: &[u8], (w, h): (u32, u32), bpp: u32) {
    queue.write_texture(
        tex.as_image_copy(),
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(w * bpp),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    )
}

/// A frame drawn and not handed to the screen yet ([`Renderer::prepare`]).
pub struct Ready(wgpu::SurfaceTexture);

/// A thumbnail read back: its width, height and pixels.
pub type ThumbPixels = (u32, u32, Vec<u8>);

impl Renderer {
    /// On `surface` (made from `instance`), `width × height` pixels. A real GPU first,
    /// else a software one (a machine without a GPU still shows something).
    pub fn new(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Renderer, String> {
        let adapter = idn_open_protocol::gpu::adapter(&idn_open_protocol::gpu::AdapterOpts {
            instance: Some(instance),
            surface: Some(&surface),
            software: idn_open_protocol::gpu::Software::Fallback,
            ..Default::default()
        })
        .map_err(|e| format!("for the display: {e}"))?;
        let info = adapter.get_info();
        let (name, software) = (info.name, info.device_type == wgpu::DeviceType::Cpu);
        let idn_open_protocol::gpu::GpuHandIn { device, queue } = idn_open_protocol::gpu::open_on(
            &adapter,
            &wgpu::DeviceDescriptor {
                label: Some("idn-display"),
                ..Default::default()
            },
        )?;
        let (errors, errors_in) = keep_errors(&device);
        let caps = surface.get_capabilities(&adapter);
        // Not an sRGB format: the picture's samples are already gamma-coded, and go to the
        // screen as they are.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.has_srgb_suffix())
            .or_else(|| caps.formats.first().copied())
            .ok_or("the surface takes no format")?;
        // For games (`--game`, R.25 stage 2): each picture on the screen at once, a tear
        // rather than a wait for the screen's next refresh (else the next one free).
        let game = GAME.load(std::sync::atomic::Ordering::Relaxed);
        let present_mode = present_mode(game, &caps.present_modes);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            desired_maximum_frame_latency: if game { 1 } else { 2 },
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);
        use wgpu::ShaderStages as S;
        let layout = gpu::bind_layout(
            &device,
            None,
            &[
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampler, S::FRAGMENT),
                (Bind::Uniform, S::VERTEX),
            ],
        );
        let layout_yuv = gpu::bind_layout(
            &device,
            None,
            &[
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampler, S::FRAGMENT),
                (Bind::Uniform, S::FRAGMENT),
                (Bind::Uniform, S::VERTEX),
            ],
        );
        let pipes = Pipes::new(&device, format, &layout, &layout_yuv);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let nearest = device.create_sampler(&wgpu::SamplerDescriptor::default());
        // (Set up on a GPU that already fails: not a screen.)
        if let Some(e) = errors.lock_ok().take() {
            return Err(format!("the GPU: {e}"));
        }
        Ok(Renderer {
            device,
            queue,
            surface,
            config,
            pipes,
            thumb_pipes: None,
            layout,
            layout_yuv,
            sampler,
            nearest,
            picture: None,
            still: None,
            overlay: None,
            mode: Mode::Feed,
            view: View::default(),
            adapter: name,
            software,
            errors,
            errors_in,
        })
    }

    /// The GPU's errors for the receiver working on it ([`Renderer::hand_in`]).
    pub fn errors_in(&self) -> ErrorSlot {
        self.errors_in.clone()
    }

    /// This renderer's GPU, for pictures handed over GPU to GPU (§E.27).
    pub fn hand_in(&self) -> idn_open_protocol::gpu::GpuHandIn {
        idn_open_protocol::gpu::GpuHandIn {
            device: self.device.clone(),
            queue: self.queue.clone(),
        }
    }

    /// The surface's size.
    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// The surface's new size.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 && (width, height) != (self.config.width, self.config.height) {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
        }
    }

    /// An RGB picture's slot (`slot` kept when it is one of this size and format), sampled
    /// with `sampler`.
    fn rgba_slot(
        &self,
        slot: Option<Shown>,
        size: (u32, u32),
        format: wgpu::TextureFormat,
        nearest: bool,
    ) -> Shown {
        if let Some(s) = slot
            && matches!(&s.held, Held::Rgba(t) if t.format() == format)
            && s.size == size
        {
            return s;
        }
        let tex = texture(&self.device, size, format);
        let view = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("view"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tv = tex.create_view(&Default::default());
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&tv),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(if nearest {
                        &self.nearest
                    } else {
                        &self.sampler
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: view.as_entire_binding(),
                },
            ],
        });
        Shown {
            held: Held::Rgba(tex),
            group,
            size,
            chroma: None,
            view,
        }
    }

    /// The picture to show from now on.
    pub fn upload(&mut self, p: &Picture) {
        let size = (p.width, p.height);
        match &p.kind {
            Kind::Rgba(rgba) => {
                let old = self.picture.take();
                let slot = self.rgba_slot(old, size, RGBA8, false);
                if let Held::Rgba(tex) = &slot.held {
                    write(&self.queue, tex, rgba, size, 4);
                }
                self.picture = Some(slot);
            }
            // HDR tone-mapped on this GPU, or made RGB there from more than 8 bits: copied
            // into the texture there.
            Kind::GpuRgba(g) | Kind::GpuRgb10(g) => {
                let ten = matches!(p.kind, Kind::GpuRgb10(_));
                let old = self.picture.take();
                let slot = self.rgba_slot(old, size, if ten { RGB10 } else { RGBA8 }, false);
                if let (Held::Rgba(tex), Some(at)) = (&slot.held, g.planes.first())
                    && at.width >= size.0 * 4
                    && at.height >= size.1
                {
                    let mut enc = self.device.create_command_encoder(&Default::default());
                    enc.copy_buffer_to_texture(
                        wgpu::TexelCopyBufferInfo {
                            buffer: &g.buffer,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: at.offset,
                                bytes_per_row: Some(at.row_bytes),
                                rows_per_image: Some(at.height),
                            },
                        },
                        tex.as_image_copy(),
                        wgpu::Extent3d {
                            width: size.0,
                            height: size.1,
                            depth_or_array_layers: 1,
                        },
                    );
                    self.queue.submit([enc.finish()]);
                }
                self.picture = Some(slot);
            }
            Kind::Planes { chroma, rgb, .. } | Kind::Gpu { chroma, rgb, .. } => {
                let fresh = !matches!(&self.picture, Some(s) if matches!(s.held, Held::Yuv(..)) && s.size == size && s.chroma == Some(*chroma));
                if fresh {
                    let r8 = wgpu::TextureFormat::R8Unorm;
                    let t = [
                        texture(&self.device, size, r8),
                        texture(&self.device, *chroma, r8),
                        texture(&self.device, *chroma, r8),
                    ];
                    let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("terms"),
                        size: 32,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    let view = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("view"),
                        size: 32,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    let views: Vec<wgpu::TextureView> = t
                        .iter()
                        .map(|t| t.create_view(&Default::default()))
                        .collect();
                    let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: None,
                        layout: &self.layout_yuv,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&views[0]),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(&views[1]),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(&views[2]),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: wgpu::BindingResource::Sampler(&self.sampler),
                            },
                            wgpu::BindGroupEntry {
                                binding: 4,
                                resource: buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 5,
                                resource: view.as_entire_binding(),
                            },
                        ],
                    });
                    self.picture = Some(Shown {
                        held: Held::Yuv(t, buf),
                        group,
                        size,
                        chroma: Some(*chroma),
                        view,
                    });
                }
                if let Some(Shown {
                    held: Held::Yuv(t, buf),
                    ..
                }) = &self.picture
                {
                    match &p.kind {
                        Kind::Planes { y, cb, cr, .. } => {
                            write(&self.queue, &t[0], y, size, 1);
                            write(&self.queue, &t[1], cb, *chroma, 1);
                            write(&self.queue, &t[2], cr, *chroma, 1);
                        }
                        // On this GPU already (§E.27): copied into the textures there.
                        Kind::Gpu { picture, .. } => {
                            let mut enc = self.device.create_command_encoder(&Default::default());
                            for (k, tex) in t.iter().enumerate() {
                                picture.copy_plane(&mut enc, k, tex);
                            }
                            self.queue.submit([enc.finish()]);
                        }
                        Kind::Rgba(_) | Kind::GpuRgba(_) | Kind::GpuRgb10(_) => {}
                    }
                    let k = terms(rgb);
                    let bytes: Vec<u8> = k.iter().flat_map(|v| v.to_le_bytes()).collect();
                    self.queue.write_buffer(buf, 0, &bytes);
                }
            }
        }
    }

    /// The still picture (an RGBA logo or slide), or none.
    pub fn set_still(&mut self, p: Option<&Picture>) {
        match p {
            Some(Picture {
                width,
                height,
                kind: Kind::Rgba(rgba),
                ..
            }) => {
                let old = self.still.take();
                let slot = self.rgba_slot(old, (*width, *height), RGBA8, false);
                if let Held::Rgba(tex) = &slot.held {
                    write(&self.queue, tex, rgba, (*width, *height), 4);
                }
                self.still = Some(slot);
            }
            _ => self.still = None,
        }
    }

    /// The overlay (straight RGBA drawn over the whole surface, sharp), or none.
    pub fn set_overlay(&mut self, o: Option<(u32, u32, &[u8])>) {
        match o {
            Some((w, h, rgba)) if w > 0 && h > 0 => {
                let old = self.overlay.take();
                let slot = self.rgba_slot(old, (w, h), RGBA8, true);
                if let Held::Rgba(tex) = &slot.held {
                    write(&self.queue, tex, rgba, (w, h), 4);
                }
                self.overlay = Some(slot);
            }
            _ => self.overlay = None,
        }
    }

    /// The feed's picture let go (no feed: nothing to hold for the next one).
    pub fn clear_picture(&mut self) {
        self.picture = None;
    }

    /// The feed's picture size, once there is one.
    pub fn picture_size(&self) -> Option<(u32, u32)> {
        self.picture.as_ref().map(|s| s.size)
    }

    /// Where the picture is drawn on the surface now (x, y, width, height in pixels), once
    /// there is one: for placing a pointer on it (remote control, R.25).
    pub fn picture_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let s = self.picture.as_ref()?;
        let [x, y, w, h] =
            crate::view::place((self.config.width, self.config.height), s.size, &self.view)?
                .viewport;
        Some((x, y, w, h))
    }

    /// Where the picture goes on the surface: as large as fits, its aspect kept, centred.
    #[cfg(test)]
    pub fn fit(surface: (u32, u32), picture: (u32, u32)) -> (f32, f32, f32, f32) {
        let [x, y, w, h] = crate::view::place(surface, picture, &View::default())
            .expect("a picture fits")
            .viewport;
        (x, y, w, h)
    }

    /// The draws for a target of `size`: (slot, pipeline kind, placement), back to front.
    fn layers(&self, size: (u32, u32)) -> Vec<(&Shown, u8, Placement)> {
        let mut out = Vec::new();
        match self.mode {
            Mode::Feed => {
                if let Some(s) = &self.picture
                    && let Some(p) = crate::view::place(size, s.size, &self.view)
                {
                    out.push((s, s.held.drawn_by(), p));
                }
            }
            Mode::Still => {
                // The logo or slide on this screen alone: turned and inside the overscan as
                // the feed, fitted, never cut to a wall's tile.
                let v = View {
                    rotation: self.view.rotation,
                    overscan: self.view.overscan,
                    ..Default::default()
                };
                if let Some(s) = &self.still
                    && let Some(p) = crate::view::place(size, s.size, &v)
                {
                    out.push((s, 0, p));
                }
            }
            Mode::Black => {}
        }
        if let Some(s) = &self.overlay {
            out.push((
                s,
                2,
                Placement {
                    viewport: [0.0, 0.0, size.0 as f32, size.1 as f32],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    rotation: 0,
                },
            ));
        }
        out
    }

    /// Records the drawing into `target` of `size` with `pipes`: black, then the layers.
    fn record(
        &self,
        pipes: &Pipes,
        target: &wgpu::TextureView,
        size: (u32, u32),
    ) -> wgpu::CommandBuffer {
        let layers = self.layers(size);
        for (s, _, p) in &layers {
            self.queue.write_buffer(&s.view, 0, &view_bytes(p));
        }
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            for (s, kind, p) in &layers {
                let [x, y, w, h] = p.viewport;
                // Inside the target, at least a pixel (a viewport past its edge is refused).
                let (x, y) = (x.clamp(0.0, size.0 as f32), y.clamp(0.0, size.1 as f32));
                let (w, h) = (w.min(size.0 as f32 - x), h.min(size.1 as f32 - y));
                if w < 0.5 || h < 0.5 {
                    continue;
                }
                pass.set_viewport(x, y, w, h, 0.0, 1.0);
                pass.set_pipeline(match kind {
                    0 => &pipes.rgba,
                    1 => &pipes.yuv,
                    3 => &pipes.fine,
                    _ => &pipes.over,
                });
                pass.set_bind_group(0, &s.group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        enc.finish()
    }

    /// Draws: black, the picture (if there is one yet) placed on it, the overlay. An error
    /// the GPU reported since the last draw (the upload before this one, too) fails it.
    pub fn draw(&mut self) -> Result<(), NotDrawn> {
        let drawn = self.draw_frame();
        match self.errors.lock_ok().take() {
            Some(e) if drawn.is_ok() => Err(NotDrawn::failed(format!("the GPU: {e}"))),
            _ => drawn,
        }
    }

    fn draw_frame(&mut self) -> Result<(), NotDrawn> {
        let ready = self.prepare_frame()?;
        self.show(ready);
        Ok(())
    }

    /// As [`draw`](Self::draw), but the frame isn't handed to the screen yet:
    /// [`show`](Self::show) does that, at the moment it is wanted.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn prepare(&mut self) -> Result<Ready, NotDrawn> {
        let ready = self.prepare_frame();
        match self.errors.lock_ok().take() {
            Some(e) if ready.is_ok() => Err(NotDrawn::failed(format!("the GPU: {e}"))),
            _ => ready,
        }
    }

    /// Hands a frame drawn before to the screen.
    pub fn show(&self, ready: Ready) {
        self.queue.present(ready.0);
    }

    fn prepare_frame(&mut self) -> Result<Ready, NotDrawn> {
        // Outdated or lost: configured again and drawn on that at once, not left undrawn
        // (a still, the logo or the test pattern asks for no other draw,
        // and the screen stayed black).
        let mut again = true;
        let frame = loop {
            match self.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(f)
                | wgpu::CurrentSurfaceTexture::Suboptimal(f) => break f,
                lost @ (wgpu::CurrentSurfaceTexture::Outdated
                | wgpu::CurrentSurfaceTexture::Lost) => {
                    self.surface.configure(&self.device, &self.config);
                    // (Twice in a row counted as drawn, and nobody tried again.)
                    if !again {
                        return Err(NotDrawn::failed(format!("the screen: {lost:?}")));
                    }
                    again = false;
                }
                unseen @ (wgpu::CurrentSurfaceTexture::Timeout
                | wgpu::CurrentSurfaceTexture::Occluded) => {
                    return Err(NotDrawn {
                        why: format!("the screen: {unseen:?}"),
                        unseen: true,
                    });
                }
                other => return Err(NotDrawn::failed(format!("the screen: {other:?}"))),
            }
        };
        let view = frame.texture.create_view(&Default::default());
        let cmd = self.record(&self.pipes, &view, (self.config.width, self.config.height));
        self.queue.submit([cmd]);
        Ok(Ready(frame))
    }

    /// What the screen shows, drawn again `width` pixels wide (the screen's shape kept,
    /// 16 to 1920), for thumbnail `id`: on its way back from the GPU, read with
    /// [`Renderer::thumbnail_read`] (the event loop isn't held up while the GPU is busy;
    /// it waited here up to 2 s, live video not drawn meanwhile).
    pub fn thumbnail(&mut self, id: u64, width: u32) -> Result<ThumbRead, String> {
        let (sw, sh) = (self.config.width.max(1), self.config.height.max(1));
        let w = width.clamp(16, 1920).min(sw.max(16));
        let h = ((w as u64 * sh as u64 / sw as u64) as u32).max(1);
        let format = wgpu::TextureFormat::Rgba8Unorm;
        if self.thumb_pipes.is_none() {
            self.thumb_pipes = Some(Pipes::new(
                &self.device,
                format,
                &self.layout,
                &self.layout_yuv,
            ));
        }
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("thumbnail"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let tv = tex.create_view(&Default::default());
        let pipes = self.thumb_pipes.as_ref().expect("made above");
        let draw = self.record(pipes, &tv, (w, h));
        let row = (w * 4).div_ceil(256) * 256;
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("thumbnail"),
            size: row as u64 * h as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([draw, enc.finish()]);
        let (tx, done) = std::sync::mpsc::channel();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r.is_ok());
        });
        Ok(ThumbRead {
            id,
            size: (w, h),
            row,
            buf,
            done,
            until: std::time::Instant::now() + THUMB_WAIT,
        })
    }

    /// Thumbnail `t` ([`Renderer::thumbnail`]) if it is back from the GPU (its RGBA and
    /// size), or why not; `None` while it is still on its way. Doesn't wait.
    pub fn thumbnail_read(&self, t: &ThumbRead) -> Option<Result<ThumbPixels, String>> {
        let _ = self.device.poll(wgpu::PollType::Poll);
        match t.done.try_recv() {
            Ok(true) => {}
            Ok(false) => return Some(Err("the thumbnail couldn't be read from the GPU".into())),
            Err(_) if std::time::Instant::now() >= t.until => {
                t.buf.unmap();
                return Some(Err("the thumbnail wasn't read from the GPU in time".into()));
            }
            Err(_) => return None,
        }
        let ((w, h), row) = (t.size, t.row as usize);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        {
            let slice = t.buf.slice(..);
            let data = match slice.get_mapped_range() {
                Ok(d) => d,
                Err(e) => return Some(Err(format!("the thumbnail: {e:?}"))),
            };
            for y in 0..h as usize {
                rgba.extend_from_slice(&data[y * row..y * row + w as usize * 4]);
            }
        }
        t.buf.unmap();
        Some(Ok((w, h, rgba)))
    }
}

/// How long a thumbnail is waited for from the GPU.
const THUMB_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A thumbnail on its way back from the GPU ([`Renderer::thumbnail`]).
pub struct ThumbRead {
    /// The thumbnail's id (the service's), its size and its rows' length in the buffer.
    pub id: u64,
    size: (u32, u32),
    row: u32,
    buf: wgpu::Buffer,
    /// Its mapping done: whether it worked.
    done: std::sync::mpsc::Receiver<bool>,
    until: std::time::Instant,
}

/// How often draws that fail are logged, at most.
const DRAW_LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a screen's draws may all fail before its program ends (whoever runs it then
/// starts it again); one that fails now and then is only tried again.
pub const DRAW_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(10);
/// Failures further apart than this aren't one stretch of them (no draw was asked for
/// between, or the window couldn't be seen).
const DRAW_GAP: std::time::Duration = std::time::Duration::from_secs(3);

/// A screen's draws that fail: the first logged at once, then one line a minute with how
/// many more (a lost GPU fails every picture's), and how long none has worked.
pub struct DrawErrors {
    log: idn_open_protocol::log::Throttle,
    since: Option<std::time::Instant>,
    /// The GPU's own failures (not [`NotDrawn::unseen`]) with no draw that worked between:
    /// the first and the last.
    failing: Option<(std::time::Instant, std::time::Instant)>,
}

impl Default for DrawErrors {
    fn default() -> Self {
        DrawErrors {
            log: idn_open_protocol::log::Throttle::new(DRAW_LOG_EVERY),
            since: None,
            failing: None,
        }
    }
}

impl DrawErrors {
    /// A draw at `now` and what came of it: `None` when it worked, else how long none has.
    pub fn drawn(
        &mut self,
        r: &Result<(), NotDrawn>,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        let Err(e) = r else {
            self.since = None;
            self.failing = None;
            return None;
        };
        self.say(&e.why);
        if !e.unseen {
            let first = self
                .failing
                .filter(|(_, last)| now.saturating_duration_since(*last) <= DRAW_GAP)
                .map_or(now, |(first, _)| first);
            self.failing = Some((first, now));
        }
        Some(now.saturating_duration_since(*self.since.get_or_insert(now)))
    }

    /// The last draw didn't work: to be tried again.
    pub fn owed(&self) -> bool {
        self.since.is_some()
    }

    /// The GPU has drawn nothing for [`DRAW_GIVE_UP`], asked again and again: a new process
    /// is needed (a lost device doesn't come back to this one).
    pub fn give_up(&self) -> bool {
        self.failing
            .is_some_and(|(first, last)| last.saturating_duration_since(first) >= DRAW_GIVE_UP)
    }

    /// Whether the line was logged, not held back.
    fn say(&mut self, e: &str) -> bool {
        self.log
            .log(&format!("idn-display: {e}"), "draws that failed")
    }
}

#[cfg(test)]
mod tests {
    use super::{DRAW_GIVE_UP, DrawErrors, NotDrawn, Renderer};

    #[test]
    fn failed_draws_are_logged_once_and_timed() {
        use std::time::{Duration, Instant};
        let (mut d, t) = (DrawErrors::default(), Instant::now());
        let bad = Err(NotDrawn {
            why: "the screen: Timeout".into(),
            unseen: true,
        });
        assert_eq!(d.drawn(&bad, t), Some(Duration::ZERO));
        for k in 1..=60 {
            let at = Duration::from_millis(16) * k;
            assert_eq!(d.drawn(&bad, t + at), Some(at));
        }
        assert!(!d.say("the screen: Timeout"), "held back");
        // One that works: the next failure is timed from itself.
        assert_eq!(d.drawn(&Ok(()), t + Duration::from_secs(2)), None);
        assert_eq!(
            d.drawn(&bad, t + Duration::from_secs(3)),
            Some(Duration::ZERO)
        );
        assert!(DrawErrors::default().say("the first"));
    }

    /// A GPU that draws nothing for 10 s ends the screen's process; a window nobody sees, or
    /// failures far apart, don't.
    #[test]
    fn only_a_gpu_that_keeps_failing_is_given_up() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let lost = || Err(NotDrawn::failed("the screen: Lost".into()));
        let unseen = Err(NotDrawn {
            why: "the screen: Occluded".into(),
            unseen: true,
        });
        let give_up = DRAW_GIVE_UP.as_millis() as u64;
        let mut d = DrawErrors::default();
        for ms in (0..give_up).step_by(250) {
            d.drawn(&lost(), at(ms));
            assert!(d.owed() && !d.give_up(), "{ms} ms");
        }
        d.drawn(&lost(), at(give_up));
        assert!(d.give_up());
        // One that works: from the start again.
        d.drawn(&Ok(()), at(give_up + 1));
        assert!(!d.owed() && !d.give_up());
        // Covered for a minute, a failure at each end.
        let mut d = DrawErrors::default();
        d.drawn(&lost(), t);
        for s in 1..60 {
            d.drawn(&unseen, at(s * 1000));
        }
        d.drawn(&lost(), at(60_000));
        assert!(d.owed() && !d.give_up());
    }

    /// The shader's sums, done here, against the library's conversion (to RGBA on the
    /// CPU): the same to within a step, for both matrices and both ranges.
    #[test]
    fn the_shader_converts_as_the_library_does() {
        use idn_open_protocol::color::{AlphaMode, ColorConfig, Matrix, planes_to_rgba_into};
        use idn_open_protocol::shq::Plane;
        let samples: Vec<(u8, u8, u8)> = (0..=255u32)
            .step_by(15)
            .flat_map(|y| [(y, 128, 128), (y, 40, 210), (y, 230, 60), (y, 90, 90)])
            .map(|(y, b, r)| (y as u8, b as u8, r as u8))
            .collect();
        let n = samples.len();
        for matrix in [Matrix::Bt709, Matrix::Bt601] {
            for limited in [true, false] {
                let c = ColorConfig {
                    matrix,
                    limited,
                    ..Default::default()
                };
                // One row; 4:4:4 so each pixel has its own chroma.
                let planes = vec![
                    Plane {
                        width: n,
                        height: 1,
                        data: samples.iter().map(|s| s.0).collect(),
                    },
                    Plane {
                        width: n,
                        height: 1,
                        data: samples.iter().map(|s| s.1).collect(),
                    },
                    Plane {
                        width: n,
                        height: 1,
                        data: samples.iter().map(|s| s.2).collect(),
                    },
                ];
                let mut rgba = Vec::new();
                planes_to_rgba_into(&planes, n, 1, AlphaMode::Opaque, &c, &mut rgba);
                let k = super::terms(&c);
                for (i, &(y, cb, cr)) in samples.iter().enumerate() {
                    let yv = (y as f32 / 255.0 - k[1]) * k[0];
                    let (b, r) = (
                        cb as f32 / 255.0 - 128.0 / 255.0,
                        cr as f32 / 255.0 - 128.0 / 255.0,
                    );
                    let rgb = [yv + k[2] * r, yv + k[3] * b + k[4] * r, yv + k[5] * b];
                    for ch in 0..3 {
                        let shader = (rgb[ch].clamp(0.0, 1.0) * 255.0).round() as i32;
                        let lib = rgba[i * 4 + ch] as i32;
                        assert!(
                            (shader - lib).abs() <= 1,
                            "{matrix:?} limited {limited}: {y},{cb},{cr} channel {ch}: shader {shader}, library {lib}"
                        );
                    }
                }
            }
        }
    }

    /// The shader's terms: the standards' own numbers.
    #[test]
    fn the_shaders_terms_are_the_standards() {
        use idn_open_protocol::color::{ColorConfig, Matrix};
        for (matrix, limited, want) in [
            (
                Matrix::Bt709,
                true,
                [
                    1.164384, 0.0627451, 1.792741, -0.213249, -0.532909, 2.112402,
                ],
            ),
            (
                Matrix::Bt709,
                false,
                [1.0, 0.0, 1.5748, -0.187324, -0.468124, 1.8556],
            ),
            (
                Matrix::Bt601,
                false,
                [1.0, 0.0, 1.402, -0.344136, -0.714136, 1.772],
            ),
        ] {
            let got = super::terms(&ColorConfig {
                matrix,
                limited,
                ..Default::default()
            });
            for (g, w) in got.into_iter().zip(want.into_iter().chain([0.0, 0.0])) {
                assert!((g - w).abs() < 2e-6, "{matrix:?} {limited}: {got:?}");
            }
        }
    }

    /// A 10-bit picture drawn on an 8-bit target: an 8-bit colour comes out flat and the same,
    /// one between two of them as some of both, its mean where it should be; on the 8-bit
    /// pipeline a picture is drawn as it always was.
    #[test]
    fn ten_bits_are_dithered_as_they_are_drawn() {
        use super::{Bind, Pipes, RGB10, RGBA8, texture, write};
        use idn_open_protocol::gpu::{self, GpuPicture, PlaneAt};
        use wgpu::ShaderStages as S;
        let Some(hand) = gpu::open_device("display test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let d = &hand.device;
        let layout = gpu::bind_layout(
            d,
            None,
            &[
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampler, S::FRAGMENT),
                (Bind::Uniform, S::VERTEX),
            ],
        );
        let layout_yuv = gpu::bind_layout(
            d,
            None,
            &[
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampled, S::FRAGMENT),
                (Bind::Sampler, S::FRAGMENT),
                (Bind::Uniform, S::FRAGMENT),
                (Bind::Uniform, S::VERTEX),
            ],
        );
        let pipes = Pipes::new(d, RGBA8, &layout, &layout_yuv);
        let sampler = d.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        // (64 pixels: rows of 256 bytes, as a copy into a buffer wants them.)
        let size = (64u32, 8u32);
        let whole = wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        };
        let view = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("view"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let place = crate::view::place(size, size, &Default::default()).expect("it fits");
        hand.queue
            .write_buffer(&view, 0, &super::view_bytes(&place));
        // One flat picture of `word` pixels, drawn at its own size.
        let drawn = |format: wgpu::TextureFormat, word: u32, pipe: &wgpu::RenderPipeline| {
            let tex = texture(d, size, format);
            let data = word.to_le_bytes().repeat((size.0 * size.1) as usize);
            write(&hand.queue, &tex, &data, size, 4);
            let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &tex.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: view.as_entire_binding(),
                    },
                ],
            });
            let target = d.create_texture(&wgpu::TextureDescriptor {
                label: Some("target"),
                size: whole,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: RGBA8,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let buffer = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("target"),
                size: u64::from(size.0 * size.1 * 4),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let mut enc = d.create_command_encoder(&Default::default());
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target.create_view(&Default::default()),
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(pipe);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            enc.copy_texture_to_buffer(
                target.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(size.0 * 4),
                        rows_per_image: Some(size.1),
                    },
                },
                whole,
            );
            hand.queue.submit([enc.finish()]);
            let rows = PlaneAt {
                offset: 0,
                row_bytes: size.0 * 4,
                width: size.0 * 4,
                height: size.1,
            };
            let made = GpuPicture::eight(std::sync::Arc::new(buffer), vec![rows]);
            let bytes = made.read_planes(&hand).expect("read back").remove(0);
            bytes.as_chunks::<4>().0.to_vec()
        };
        let grey = |v: u32| v | (v << 10) | (v << 20) | 0xC000_0000;
        for level in [0u32, 1, 16, 100, 128, 235, 254, 255] {
            let ten = (f64::from(level) * 1023.0 / 255.0).round() as u32;
            let got = drawn(RGB10, grey(ten), &pipes.fine);
            let l = level as u8;
            assert!(
                got.iter().all(|p| *p == [l, l, l, 255]),
                "{level}: {:?}",
                got[0]
            );
            let eight = u32::from_le_bytes([l, l, l, 255]);
            let got = drawn(RGBA8, eight, &pipes.rgba);
            assert!(
                got.iter().all(|p| *p == [l, l, l, 255]),
                "{level}: {:?}",
                got[0]
            );
        }
        // Half way between two 8-bit steps (516 of 1023 is 128.62).
        let got = drawn(RGB10, grey(516), &pipes.fine);
        assert!(got.iter().all(|p| p[0] == p[1] && p[1] == p[2]), "grey");
        assert!(got.iter().any(|p| p[0] == 128) && got.iter().any(|p| p[0] == 129));
        let mean = got.iter().map(|p| f64::from(p[0])).sum::<f64>() / got.len() as f64;
        assert!((mean - 128.62).abs() < 0.2, "{mean}");
    }

    #[test]
    fn pictures_fit_with_their_aspect() {
        // 16:9 on 16:9: the whole screen.
        assert_eq!(
            Renderer::fit((1920, 1080), (1280, 720)),
            (0.0, 0.0, 1920.0, 1080.0)
        );
        // 16:9 on 4:3: bars above and below.
        assert_eq!(
            Renderer::fit((1024, 768), (1920, 1080)),
            (0.0, 96.0, 1024.0, 576.0)
        );
        // A vertical mix on a landscape screen: bars at the sides.
        assert_eq!(
            Renderer::fit((1920, 1080), (1080, 1920)),
            (656.25, 0.0, 607.5, 1080.0)
        );
    }
}
