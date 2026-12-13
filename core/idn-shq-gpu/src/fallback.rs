//! One receiver's rule for its GPU reconstruction, the same in every program (switcher,
//! display, OBS plugin): a picture too large for this GPU's buffers goes to the CPU alone,
//! the GPU kept for the next one (bug runs I5-6, K7-6); any other error means the GPU can't
//! be relied on, and every later picture goes to the CPU. Each is noted once, for the
//! program's own log.

use crate::{Gpu, Reconstructor};
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::shq::{CoefPicture, Picture};
use std::io;
use std::sync::Arc;

/// Something to log about the receiver's GPU reconstruction, each said once.
#[derive(Debug)]
pub enum Note {
    /// The first picture too large for the GPU's buffers: it (and any later such one) is
    /// reconstructed on the CPU; the GPU stays for the others.
    TooLarge(io::Error),
    /// The GPU failed: every picture on the CPU from now on.
    Failed(io::Error),
}

impl Note {
    /// The one line every program logs for it (its own name and the source before it).
    pub fn line(&self) -> String {
        match self {
            Note::TooLarge(e) => {
                format!("{e}; SpeedHQ pictures that large reconstructed on the CPU")
            }
            Note::Failed(e) => format!("{e}; SpeedHQ reconstructed on the CPU from now on"),
        }
    }

    /// The GPU is gone for good. Every program then stops asking its input for
    /// coefficients (`Input::set_coefficients(false)`): the input's own decoder, on all
    /// the CPU's cores, makes the samples, not the receiving thread alone.
    pub fn gpu_gone(&self) -> bool {
        matches!(self, Note::Failed(_))
    }
}

/// Where a picture's samples were made.
pub enum Rebuilt {
    /// On the GPU, left there.
    Gpu(GpuPicture),
    /// On the CPU (`shq::reconstruct`).
    Cpu(Picture),
}

/// The policy alone (no device): what an outcome means for the next picture.
#[derive(Debug, Default)]
struct Policy {
    failed: bool,
    too_large_said: bool,
    note: Option<Note>,
}

impl Policy {
    /// The outcome of one picture on the GPU: `Some` its result, `None` that picture on
    /// the CPU.
    fn settle<T>(&mut self, r: io::Result<T>) -> Option<T> {
        match r {
            Ok(t) => Some(t),
            Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
                if !self.too_large_said {
                    self.too_large_said = true;
                    self.note = Some(Note::TooLarge(e));
                }
                None
            }
            Err(e) => {
                self.failed = true;
                self.note = Some(Note::Failed(e));
                None
            }
        }
    }
}

/// A receiver's [`Reconstructor`] with the rule above: the GPU tried for every picture
/// until it fails, the CPU for what it can't take.
pub struct OrCpu {
    recon: Option<Reconstructor>,
    policy: Policy,
}

impl OrCpu {
    /// On `recon`; `None`: every picture on the CPU.
    pub fn new(recon: Option<Reconstructor>) -> Self {
        OrCpu {
            recon,
            policy: Policy::default(),
        }
    }

    /// On a device the program already has (one device in the process).
    pub fn adopt(hand: &GpuHandIn) -> Self {
        OrCpu::new(Some(Reconstructor::new(Arc::new(Gpu::adopt(
            hand.device.clone(),
            hand.queue.clone(),
        )))))
    }

    /// The GPU is still in use (there is one and it hasn't failed).
    pub fn on_gpu(&self) -> bool {
        self.recon.is_some() && !self.policy.failed
    }

    /// The GPU failed (a [`Note::Failed`] was given).
    pub fn failed(&self) -> bool {
        self.policy.failed
    }

    /// The reconstructor in use, if the GPU is.
    pub fn reconstructor(&self) -> Option<&Reconstructor> {
        self.recon.as_ref().filter(|_| !self.policy.failed)
    }

    /// Another reconstructor (another arithmetic, OBS's measured choice); `None` for the
    /// CPU. A GPU that failed stays off.
    pub fn set(&mut self, recon: Option<Reconstructor>) {
        if !self.policy.failed {
            self.recon = recon;
        }
    }

    /// What to log since the last look, if anything.
    pub fn take_note(&mut self) -> Option<Note> {
        self.policy.note.take()
    }

    /// The picture made and left on the GPU; `None`: this one is the CPU's (too large, or
    /// the GPU off).
    pub fn reconstruct_gpu(&mut self, c: &Arc<CoefPicture>) -> Option<GpuPicture> {
        if self.policy.failed {
            return None;
        }
        let r = self.recon.as_mut()?.reconstruct_gpu(c);
        self.settle(r)
    }

    /// The picture's samples read back from the GPU; `None`: this one is the CPU's.
    pub fn reconstruct(&mut self, c: &CoefPicture) -> Option<Picture> {
        if self.policy.failed {
            return None;
        }
        let r = self.recon.as_mut()?.reconstruct(c);
        self.settle(r)
    }

    /// Left on the GPU, else made on the CPU.
    pub fn reconstruct_gpu_or_cpu(&mut self, c: &Arc<CoefPicture>) -> Rebuilt {
        match self.reconstruct_gpu(c) {
            Some(g) => Rebuilt::Gpu(g),
            None => Rebuilt::Cpu(idn_open_protocol::shq::reconstruct(c)),
        }
    }

    /// A picture read back ([`OrCpu::reconstruct`]) handed back once used.
    pub fn recycle(&mut self, p: Picture) {
        if let Some(r) = self.recon.as_mut() {
            r.recycle(p);
        }
    }

    fn settle<T>(&mut self, r: io::Result<T>) -> Option<T> {
        let t = self.policy.settle(r);
        if self.policy.failed {
            self.recon = None;
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn too_large() -> io::Result<u8> {
        Err(io::Error::new(io::ErrorKind::FileTooLarge, "8K"))
    }

    /// Too large: that picture only, the GPU kept, said once; a real failure: off for good.
    #[test]
    fn too_large_is_one_picture_a_failure_is_for_good() {
        let mut p = Policy::default();
        assert_eq!(p.settle(Ok(1u8)), Some(1));
        assert_eq!(p.settle(too_large()), None);
        assert!(matches!(p.note.take(), Some(Note::TooLarge(_))));
        assert!(!p.failed);
        assert_eq!(p.settle(too_large()), None);
        assert!(p.note.is_none(), "said once");
        assert_eq!(p.settle(Ok(2u8)), Some(2));
        assert_eq!(p.settle::<u8>(Err(io::Error::other("lost device"))), None);
        assert!(p.failed);
        assert!(matches!(p.note.take(), Some(Note::Failed(_))));
    }

    /// One line and one rule for every program: only a failure stops the coefficients.
    #[test]
    fn a_note_says_the_same_everywhere() {
        let big = Note::TooLarge(io::Error::other("8K"));
        let gone = Note::Failed(io::Error::other("lost device"));
        assert!(!big.gpu_gone());
        assert!(gone.gpu_gone());
        assert!(big.line().starts_with("8K; "));
        assert!(gone.line().contains("from now on"));
    }

    /// Without a reconstructor every picture is the CPU's, and nothing is noted.
    #[test]
    fn without_a_gpu_the_cpu() {
        let mut r = OrCpu::new(None);
        assert!(!r.on_gpu());
        assert!(!r.failed());
        assert!(r.take_note().is_none());
    }
}
