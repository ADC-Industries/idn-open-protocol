//! A shader's set-up, one copy for every program: the list of what it binds in, its
//! bind-group layout and pipeline out (each was written out by hand, 30 to 90 lines a
//! shader, a wrong binding found only on a real GPU).
//!
//! A shader binds one group, numbered from 0 in the order of its list. Compute shaders:
//! [`compute_pipeline`], or [`compute_pipelines`] for one with several entry points or a
//! layout that is there already. Render ones (a triangle over the whole target, no vertex
//! buffers): [`bind_layout`], [`shader`] and [`render_pipeline`].

use std::borrow::Cow;

/// What a shader has at one binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bind {
    /// `var<uniform>`: a buffer of parameters.
    Uniform,
    /// `var<uniform>`, this many bytes of a buffer from an offset given with each dispatch.
    UniformAt(u64),
    /// `var<storage, read>`: a buffer the shader reads.
    Read,
    /// `var<storage, read_write>`: a buffer the shader writes.
    Write,
    /// `texture_2d<f32>` read texel by texel (`textureLoad`).
    Texels,
    /// `texture_2d<u32>` read texel by texel: a texture of whole numbers (`R16Uint`,
    /// `Rg16Uint`).
    TexelsUint,
    /// `texture_2d<f32>` sampled with filtering.
    Sampled,
    /// `sampler`, a filtering one.
    Sampler,
    /// `texture_storage_2d<…, write>` of this format: a texture the shader writes texel by
    /// texel (`textureStore`).
    Store(wgpu::TextureFormat),
}

impl Bind {
    fn ty(self) -> wgpu::BindingType {
        let buffer = |ty| wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let texture_of = |sample_type| wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let texture = |filterable| texture_of(wgpu::TextureSampleType::Float { filterable });
        match self {
            Bind::Uniform => buffer(wgpu::BufferBindingType::Uniform),
            Bind::UniformAt(bytes) => wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(bytes),
            },
            Bind::Read => buffer(wgpu::BufferBindingType::Storage { read_only: true }),
            Bind::Write => buffer(wgpu::BufferBindingType::Storage { read_only: false }),
            Bind::Texels => texture(false),
            Bind::TexelsUint => texture_of(wgpu::TextureSampleType::Uint),
            Bind::Sampled => texture(true),
            Bind::Sampler => wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            Bind::Store(format) => wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
        }
    }
}

/// `binds` as wgpu takes them: numbered from 0, each seen by its stages.
fn entries(
    binds: impl IntoIterator<Item = (Bind, wgpu::ShaderStages)>,
) -> Vec<wgpu::BindGroupLayoutEntry> {
    binds
        .into_iter()
        .zip(0u32..)
        .map(|((bind, visibility), binding)| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty: bind.ty(),
            count: None,
        })
        .collect()
}

/// The bind-group layout of `binds`, numbered from 0, each with the stages that see it.
pub fn bind_layout(
    device: &wgpu::Device,
    label: Option<&str>,
    binds: &[(Bind, wgpu::ShaderStages)],
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label,
        entries: &entries(binds.iter().copied()),
    })
}

/// The bind-group layout of a compute shader's `binds`, numbered from 0.
pub fn compute_layout(device: &wgpu::Device, label: &str, binds: &[Bind]) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &entries(binds.iter().map(|&b| (b, wgpu::ShaderStages::COMPUTE))),
    })
}

/// The WGSL `source` as a module.
pub fn shader<'a>(
    device: &wgpu::Device,
    label: &'a str,
    source: impl Into<Cow<'a, str>>,
) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

/// A shader is being compiled: what the GPU's driver takes for it is given back to the
/// system once no more have come for a moment. (Without its cache on disk a driver took
/// hundreds of MB to compile them; freed, that stayed with the process. Given back at the
/// start alone, it left out the shaders made when first used: a preview, an output's
/// encoder, a decoder.)
fn compiled() {
    idn_common::memory::trim_soon();
}

/// A pipeline's layout: the one group.
fn pipeline_layout(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    })
}

/// The compute shader `source` (its entry point `main`) that binds `binds`: its pipeline,
/// and the layout its bind groups are made with. Everything made has `label`.
pub fn compute_pipeline<'a>(
    device: &wgpu::Device,
    label: &'a str,
    source: impl Into<Cow<'a, str>>,
    binds: &[Bind],
) -> (wgpu::ComputePipeline, wgpu::BindGroupLayout) {
    let layout = compute_layout(device, label, binds);
    let [pipeline] = compute_pipelines(device, label, source, &layout, ["main"]);
    (pipeline, layout)
}

/// A pipeline for each of the compute shader `source`'s entry points `mains`, on a layout
/// there already ([`compute_layout`], another shader's).
pub fn compute_pipelines<'a, const N: usize>(
    device: &wgpu::Device,
    label: &'a str,
    source: impl Into<Cow<'a, str>>,
    layout: &wgpu::BindGroupLayout,
    mains: [&str; N],
) -> [wgpu::ComputePipeline; N] {
    let module = shader(device, label, source);
    let layout = pipeline_layout(device, label, layout);
    compiled();
    mains.map(|main| {
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: Some(&layout),
            module: &module,
            entry_point: Some(main),
            compilation_options: Default::default(),
            cache: None,
        })
    })
}

/// A pipeline drawing `module`'s triangle (its vertex entry point `vs`, no vertex buffers)
/// with its fragment entry point `fs` into one `target`.
pub fn render_pipeline(
    device: &wgpu::Device,
    label: &str,
    module: &wgpu::ShaderModule,
    layout: &wgpu::BindGroupLayout,
    fs: &str,
    target: wgpu::ColorTargetState,
) -> wgpu::RenderPipeline {
    let layout = pipeline_layout(device, label, layout);
    compiled();
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fs),
            compilation_options: Default::default(),
            targets: &[Some(target)],
        }),
        multiview_mask: None,
        cache: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{GpuPicture, PlaneAt, open_device};
    use wgpu::ShaderStages as S;

    /// Numbered in the list's order, each kind as wgpu has it.
    #[test]
    fn a_list_of_bindings_is_a_layout() {
        let e = entries([
            (Bind::Uniform, S::VERTEX),
            (Bind::Read, S::COMPUTE),
            (Bind::Write, S::COMPUTE),
            (Bind::UniformAt(48), S::COMPUTE),
            (Bind::Texels, S::COMPUTE),
            (Bind::Sampled, S::FRAGMENT),
            (Bind::Sampler, S::FRAGMENT),
            (Bind::Store(wgpu::TextureFormat::Rgba16Float), S::COMPUTE),
            (Bind::TexelsUint, S::COMPUTE),
        ]);
        assert!(e.iter().zip(0u32..).all(|(e, k)| e.binding == k));
        assert!(e.iter().all(|e| e.count.is_none()));
        assert_eq!(e[0].visibility, S::VERTEX);
        assert_eq!(e[6].visibility, S::FRAGMENT);
        let buffer = |ty, dynamic, min| wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: dynamic,
            min_binding_size: wgpu::BufferSize::new(min),
        };
        use wgpu::BufferBindingType as T;
        assert_eq!(e[0].ty, buffer(T::Uniform, false, 0));
        assert_eq!(e[1].ty, buffer(T::Storage { read_only: true }, false, 0));
        assert_eq!(e[2].ty, buffer(T::Storage { read_only: false }, false, 0));
        assert_eq!(e[3].ty, buffer(T::Uniform, true, 48));
        let texture = |filterable| wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        assert_eq!(e[4].ty, texture(false));
        assert_eq!(e[5].ty, texture(true));
        assert_eq!(
            e[6].ty,
            wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
        );
        assert_eq!(
            e[7].ty,
            wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba16Float,
                view_dimension: wgpu::TextureViewDimension::D2,
            }
        );
        assert_eq!(
            e[8].ty,
            wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            }
        );
    }

    /// A shader set up from its list runs: a buffer read, another written, a uniform.
    #[test]
    fn a_compute_shader_runs_on_its_list() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let d = &hand.device;
        let (pipeline, layout) = compute_pipeline(
            d,
            "test",
            "@group(0) @binding(0) var<storage, read> src: array<u32>;
             @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
             @group(0) @binding(2) var<uniform> add: vec4<u32>;
             @compute @workgroup_size(4)
             fn main(@builtin(global_invocation_id) g: vec3<u32>) {
                 dst[g.x] = src[g.x] + add.x;
             }",
            &[Bind::Read, Bind::Write, Bind::Uniform],
        );
        use wgpu::BufferUsages as U;
        let buffer = |usage| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: 16,
                usage,
                mapped_at_creation: false,
            })
        };
        let src = buffer(U::STORAGE | U::COPY_DST);
        let dst = buffer(U::STORAGE | U::COPY_SRC);
        let add = buffer(U::UNIFORM | U::COPY_DST);
        let from: Vec<u8> = (0..16).collect();
        hand.queue.write_buffer(&src, 0, &from);
        hand.queue.write_buffer(&add, 0, &[1; 16]);
        let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("test"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: src.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: dst.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: add.as_entire_binding(),
                },
            ],
        });
        let mut enc = d.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
        hand.queue.submit([enc.finish()]);
        let one = PlaneAt {
            offset: 0,
            row_bytes: 16,
            width: 16,
            height: 1,
        };
        let got = GpuPicture::eight(std::sync::Arc::new(dst), vec![one])
            .read_planes(&hand)
            .expect("read back");
        let want: Vec<u8> = (1..17).collect();
        assert_eq!(got[0], want);
    }
}
