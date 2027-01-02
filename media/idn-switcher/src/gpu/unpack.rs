//! An HDR program mixed on its coded samples, as a picture of its own on the GPU. Its pass writes
//! P216 or P016 into a buffer that the next frame writes again; what takes the program there
//! gets the planes apart, each frame's its own for as long as it is held, as from the linear mix.

use super::mix::{SIXTEENS, pass};
use idn_open_protocol::gpu::{Bind, Buffers, GpuPicture, compute_pipeline, slot_layout};
use idn_open_protocol::picture::PictureDesc;
use wgpu::util::DeviceExt as _;

/// The pass, and the pictures it writes.
pub(super) struct Unpack {
    pass: (wgpu::ComputePipeline, wgpu::BindGroupLayout),
    pictures: Buffers,
}

impl Unpack {
    pub fn new(device: &wgpu::Device) -> Unpack {
        Unpack {
            pass: compute_pipeline(
                device,
                "unpack 16 bits",
                include_str!("../unpack.wgsl"),
                &[Bind::Uniform, Bind::Read, Bind::Write],
            ),
            pictures: Unpack::none_yet(),
        }
    }

    fn none_yet() -> Buffers {
        Buffers::new(
            "program, 16 bits, apart",
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            SIXTEENS,
        )
    }

    /// The pictures' memory given back (those held stay): nothing takes the program there.
    pub fn let_go(&mut self) {
        self.pictures = Unpack::none_yet();
    }

    /// Records `packed` (P216, or P016 where `desc` is 4:2:0) written into a picture no one else
    /// holds, as `desc` says.
    pub fn record(
        &mut self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        packed: &wgpu::Buffer,
        desc: PictureDesc,
    ) -> Result<GpuPicture, String> {
        let (planes, bytes) = slot_layout(&desc.plane_sizes(), desc.depth);
        let [y, cb, cr] = planes[..] else {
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
        let job = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("unpack 16 bits"),
            contents: &job,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let picture = GpuPicture::new(self.pictures.get(device, bytes), planes, desc);
        let resources = [
            job.as_entire_binding(),
            packed.as_entire_binding(),
            picture.buffer.as_entire_binding(),
        ];
        let groups = (y.width.div_ceil(16), y.height.div_ceil(8));
        pass(device, enc, "unpack 16 bits", &self.pass, resources, groups);
        Ok(picture)
    }
}
