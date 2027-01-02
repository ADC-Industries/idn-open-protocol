//! A picture on the GPU as the frames that go through memory have it: its planes' sizes
//! (the samples staying there), or its samples read back.

use idn_open_protocol::gpu::{GpuHandIn, GpuPicture, ReadBuffers};
use idn_open_protocol::shq::Plane;
use std::io;

/// The sizes of `pic`'s planes, with no samples.
pub(crate) fn plane_sizes(pic: &GpuPicture) -> Vec<Plane> {
    pic.planes
        .iter()
        .map(|p| Plane {
            width: p.width as usize,
            height: p.height as usize,
            data: Vec::new(),
        })
        .collect()
}

/// `sizes` (a frame's planes without samples) with the samples of `pic`, its picture on
/// `hand`'s GPU, read back through `kept`.
pub(crate) fn read_back(
    sizes: &[Plane],
    pic: &GpuPicture,
    hand: &GpuHandIn,
    kept: &ReadBuffers,
) -> io::Result<Vec<Plane>> {
    let data = pic.read_planes_kept(hand, kept)?;
    Ok(sizes
        .iter()
        .zip(data)
        .map(|(p, data)| Plane {
            width: p.width,
            height: p.height,
            data,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::gpu::{open_device, slot_layout};
    use std::sync::Arc;

    /// Rows packed, each plane its own samples, whatever the picture's rows are padded to.
    #[test]
    fn a_picture_read_back_has_its_sizes_and_samples() {
        let Some(hand) = open_device("read back test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let (planes, bytes) = slot_layout(
            &[(37, 9), (19, 5), (19, 5)],
            idn_open_protocol::picture::Depth::Eight,
        );
        let mut data = vec![0u8; bytes as usize];
        for (k, p) in planes.iter().enumerate() {
            for y in 0..p.height as usize {
                let at = p.offset as usize + y * p.row_bytes as usize;
                data[at..at + p.width as usize].fill((10 * k + y + 1) as u8);
            }
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        let pic = GpuPicture::eight(Arc::new(buffer), planes);
        let sizes = plane_sizes(&pic);
        assert!(sizes.iter().all(|p| p.data.is_empty()));
        let got = read_back(&sizes, &pic, &hand, &ReadBuffers::default()).unwrap();
        assert_eq!(got.len(), 3);
        for (k, (p, (w, h))) in got.iter().zip([(37, 9), (19, 5), (19, 5)]).enumerate() {
            assert_eq!((p.width, p.height), (w, h));
            let want: Vec<u8> = (0..h)
                .flat_map(|y| std::iter::repeat_n((10 * k + y + 1) as u8, w))
                .collect();
            assert!(p.data == want, "plane {k}");
        }
    }
}
