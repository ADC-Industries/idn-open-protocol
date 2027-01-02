//! One picture as every encode of a gateway takes it: what is made from it (its samples read
//! back from the GPU, tone-mapped to SDR, scaled) is made once for all the encodes that ask
//! for the same.

use idn_common::sync::LockOk as _;
use idn_open_protocol::api::TappedFrame;
use idn_open_protocol::color::Transfer;
#[cfg(feature = "gpu")]
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture, PlaneNarrow, device_key};
#[cfg(feature = "gpu")]
use idn_open_protocol::picture::Depth;
use idn_open_protocol::shq::{Plane, Plane16};
use std::io;
use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};

/// What the gateway's encodes made from one picture.
#[derive(Default)]
pub(super) struct Made {
    /// 8 bits.
    pub(super) eight: Kept<(Step, Option<(usize, usize)>), Plane>,
    /// 16 bits: by size.
    pub(super) sixteen: Kept<(usize, usize), Plane16>,
    /// Its picture of 16 bits on the GPU rounded to 8 there ([`Rounder`]); `None`: it couldn't
    /// be.
    #[cfg(feature = "gpu")]
    pub(super) rounded: OnceLock<Option<GpuPicture>>,
}

/// Rounds pictures of 16 bits on the GPU to 8 there, for encoders of 8 bits, kept from picture
/// to picture with its device's key.
#[cfg(feature = "gpu")]
#[derive(Default)]
pub(super) struct Rounder(Option<(Option<u64>, PlaneNarrow)>);

#[cfg(feature = "gpu")]
impl Rounder {
    /// `pic`, on `hand`'s GPU, in 8 bits a sample: as it is where it has no more, else rounded
    /// once for all who ask `made` for it. `None`: it can't be (its samples are read back).
    pub(super) fn eight(
        &mut self,
        made: &Made,
        pic: &GpuPicture,
        hand: &GpuHandIn,
    ) -> Option<GpuPicture> {
        if pic.desc.depth == Depth::Eight {
            return Some(pic.clone());
        }
        let round = || {
            let key = device_key(&hand.device);
            // (Another device than the last picture's, or one that can't be told.)
            self.0.take_if(|(k, _)| key.is_none() || *k != key);
            let (_, narrow) = self
                .0
                .get_or_insert_with(|| (key, PlaneNarrow::new(&hand.device)));
            narrow.run(hand, pic).ok()
        };
        made.rounded.get_or_init(round).clone()
    }
}

/// What was done to a picture's 8-bit samples (then scaled, when a size stands beside it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// The frame's own samples (read back when they were on the GPU only).
    Own,
    /// Tone-mapped from this transfer to SDR.
    Sdr(Transfer),
}

/// A frame, shared by the gateway's encodes, with what they made from its picture. That goes
/// with the frame, once the last encode is done with it.
pub(super) struct Picture {
    pub(super) f: TappedFrame,
    pub(super) made: Arc<Made>,
}

impl Deref for Picture {
    type Target = TappedFrame;

    fn deref(&self) -> &TappedFrame {
        &self.f
    }
}

impl From<TappedFrame> for Picture {
    fn from(f: TappedFrame) -> Self {
        Picture {
            f,
            made: Arc::default(),
        }
    }
}

/// Planes made, or why not.
type Outcome<P> = Result<Arc<Vec<P>>, String>;

/// Set once, by the encode that asked first.
type Cell<P> = Arc<OnceLock<Outcome<P>>>;

/// Planes made from one picture, by what they are.
pub(super) struct Kept<K, P>(Mutex<Vec<(K, Cell<P>)>>);

impl<K, P> Default for Kept<K, P> {
    fn default() -> Self {
        Kept(Mutex::new(Vec::new()))
    }
}

impl<K: PartialEq, P> Kept<K, P> {
    /// The planes `key` names: `make`'s, for the first who asks; whoever asks meanwhile waits
    /// for them, and later ones have them at once. What failed is not tried again for this
    /// picture. (Only those who ask for the same wait for each other.)
    pub(super) fn get(&self, key: K, make: impl FnOnce() -> io::Result<Vec<P>>) -> Outcome<P> {
        let cell = {
            let mut all = self.0.lock_ok();
            match all.iter().find(|(k, _)| *k == key) {
                Some((_, c)) => c.clone(),
                None => {
                    let c = Arc::new(OnceLock::new());
                    all.push((key, c.clone()));
                    c
                }
            }
        };
        cell.get_or_init(|| make().map(Arc::new).map_err(|e| e.to_string()))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn planes(v: u8) -> Vec<Plane> {
        vec![Plane {
            width: 1,
            height: 1,
            data: vec![v],
        }]
    }

    /// Two encodes that ask for one size at the same time: made once, and both have the same
    /// planes; another size, and the same size tone-mapped, are their own.
    #[test]
    fn what_two_encodes_ask_for_is_made_once() {
        let made = Made::default();
        let times = AtomicUsize::new(0);
        let small = (Step::Own, Some((640, 360)));
        let ask = |key, v: u8| {
            made.eight
                .get(key, || {
                    times.fetch_add(1, Ordering::Relaxed);
                    Ok(planes(v))
                })
                .unwrap()
        };
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(|| ask(small, 1));
            let b = s.spawn(|| ask(small, 1));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(times.load(Ordering::Relaxed), 1);
        assert_eq!(ask((Step::Own, Some((320, 180))), 2)[0].data, [2]);
        assert_eq!(ask((Step::Own, None), 3)[0].data, [3]);
        let sdr = (Step::Sdr(Transfer::Pq), Some((640, 360)));
        assert_eq!(ask(sdr, 4)[0].data, [4]);
        assert_eq!(times.load(Ordering::Relaxed), 4);
    }

    /// A picture of 16 bits on the GPU is rounded there once for every encode of 8 bits, as the
    /// CPU rounds it; one of 8 goes as it is.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_picture_on_the_gpu_is_rounded_once_for_encoders_of_8_bits() {
        use idn_open_protocol::gpu::{open_device, slot_layout};
        let Some(hand) = open_device("rounding test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let picture = |depth, v: u16| {
            let (planes, bytes) = slot_layout(&[(64, 36), (32, 18), (32, 18)], depth);
            let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: bytes,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let data = v.to_le_bytes().repeat(bytes as usize / 2);
            hand.queue.write_buffer(&buffer, 0, &data);
            let mut p = GpuPicture::eight(Arc::new(buffer), planes);
            if depth == Depth::Sixteen {
                (p.desc.depth, p.desc.bits) = (depth, 16);
            }
            p
        };
        let (mut one, mut two) = (Rounder::default(), Rounder::default());
        let (made, deep) = (Made::default(), picture(Depth::Sixteen, 0x6480));
        let a = one.eight(&made, &deep, &hand).expect("rounded");
        let b = two.eight(&made, &deep, &hand).expect("rounded");
        assert!(Arc::ptr_eq(&a.buffer, &b.buffer), "once");
        assert_eq!(a.desc.depth, Depth::Eight);
        let planes = a.read_planes(&hand).unwrap();
        assert!(planes.iter().all(|p| p.iter().all(|&v| v == 0x65)));
        let plain = picture(Depth::Eight, 0x6464);
        let same = one.eight(&Made::default(), &plain, &hand).unwrap();
        assert!(Arc::ptr_eq(&same.buffer, &plain.buffer));
    }

    /// What failed for one encode has failed for the next one of the same picture too: the
    /// work isn't done again.
    #[test]
    fn what_failed_is_not_tried_again_for_the_picture() {
        let made = Made::default();
        let first = made
            .eight
            .get((Step::Own, None), || Err(io::Error::other("no buffer")));
        assert_eq!(first.unwrap_err(), "no buffer");
        let again = made
            .eight
            .get((Step::Own, None), || panic!("asked for again"));
        assert_eq!(again.unwrap_err(), "no buffer");
    }
}
