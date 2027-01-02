//! One receiver's rule for its GPU reconstruction, the same in every program (switcher,
//! display, OBS plugin): a picture too large for this GPU's buffers goes to the CPU alone,
//! the GPU kept for the next one; any other error means the GPU can't be relied on, and
//! the pictures go to the CPU until it is tried again, after a wait that grows with each
//! failure (`IDN_GPU_RETRY_S`). Each is noted once, for the program's own log.

use crate::{Gpu, Reconstructor};
use idn_common::backoff::Retry;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::shq::{CoefPicture, Picture};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Something to log about the receiver's GPU reconstruction, each said once.
#[derive(Debug)]
pub enum Note {
    /// The first picture too large for the GPU's buffers: it (and any later such one) is
    /// reconstructed on the CPU; the GPU stays for the others.
    TooLarge(io::Error),
    /// The GPU failed: every picture on the CPU until it is tried again after this long
    /// (`None`: it isn't).
    Failed(io::Error, Option<Duration>),
    /// Tried again after a failure, the GPU made a picture.
    Back,
}

impl Note {
    /// The one line every program logs for it (its own name and the source before it).
    pub fn line(&self) -> String {
        match self {
            Note::TooLarge(e) => {
                format!("{e}; SpeedHQ pictures that large reconstructed on the CPU")
            }
            Note::Failed(e, None) => {
                format!("{e}; SpeedHQ reconstructed on the CPU from now on")
            }
            Note::Failed(e, Some(wait)) => format!(
                "{e}; SpeedHQ reconstructed on the CPU, the GPU tried again in {} s",
                wait.as_secs_f64().round()
            ),
            Note::Back => "SpeedHQ reconstructed on the GPU again".to_owned(),
        }
    }

    /// The GPU is gone, for now or for good. Every program then stops asking its input for
    /// coefficients (`Input::set_coefficients(false)`): the input's own decoder, on all
    /// the CPU's cores, makes the samples, not the receiving thread alone. They are asked
    /// for again once [`OrCpu::try_again`] says so.
    pub fn gpu_gone(&self) -> bool {
        matches!(self, Note::Failed(..))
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
#[derive(Debug)]
struct Policy {
    retry: Retry,
    /// Tried again, and no picture made since.
    trying: bool,
    too_large_said: bool,
    note: Option<Note>,
}

impl Policy {
    fn new(retry: Retry) -> Policy {
        Policy {
            retry,
            trying: false,
            too_large_said: false,
            note: None,
        }
    }

    /// Whether the GPU, off after a failure, is to be tried again from now on: once.
    fn try_again(&mut self, now: Instant) -> bool {
        let due = self.retry.due(now);
        self.trying |= due;
        due
    }

    /// The outcome of one picture on the GPU at `now`: `Some` its result, `None` that
    /// picture on the CPU.
    fn settle<T>(&mut self, r: io::Result<T>, now: Instant) -> Option<T> {
        match r {
            Ok(t) => {
                if std::mem::take(&mut self.trying) {
                    self.note = Some(Note::Back);
                }
                Some(t)
            }
            Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
                if !self.too_large_said {
                    self.too_large_said = true;
                    self.note = Some(Note::TooLarge(e));
                }
                None
            }
            Err(e) => {
                self.trying = false;
                self.note = Some(Note::Failed(e, self.retry.failed(now)));
                None
            }
        }
    }
}

/// A receiver's [`Reconstructor`] with the rule above: the GPU for every picture until it
/// fails and again after a while, the CPU for what it can't take.
pub struct OrCpu {
    recon: Option<Reconstructor>,
    policy: Policy,
}

impl OrCpu {
    /// On `recon`; `None`: every picture on the CPU.
    pub fn new(recon: Option<Reconstructor>) -> Self {
        OrCpu {
            recon,
            policy: Policy::new(Retry::of_gpu()),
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
        self.recon.is_some() && !self.policy.retry.off()
    }

    /// The GPU failed (a [`Note::Failed`] was given) and isn't tried again yet.
    pub fn failed(&self) -> bool {
        self.policy.retry.off()
    }

    /// Whether the GPU is to be tried again now, after a failure: `true` once, when its
    /// wait is over. The caller then asks its input for coefficients again
    /// (`Input::set_coefficients(true)`); the first picture made there is noted
    /// ([`Note::Back`]), another failure as the first was. To be asked at each picture.
    pub fn try_again(&mut self) -> bool {
        self.recon.is_some() && self.policy.try_again(Instant::now())
    }

    /// Whether the GPU was done with the last picture left there when this is asked, which
    /// waits for nothing: `false` as the next picture comes, it falls behind. `None`: there
    /// was none.
    pub(crate) fn last_done(&self) -> Option<bool> {
        self.recon.as_ref()?.last_done()
    }

    /// The reconstructor in use, if the GPU is.
    pub fn reconstructor(&self) -> Option<&Reconstructor> {
        self.recon.as_ref().filter(|_| !self.policy.retry.off())
    }

    /// Another reconstructor (another arithmetic, OBS's measured choice); `None` for the
    /// CPU. Not while the GPU is off after a failure.
    pub fn set(&mut self, recon: Option<Reconstructor>) {
        if !self.policy.retry.off() {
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
        if self.policy.retry.off() {
            return None;
        }
        let r = self.recon.as_mut()?.reconstruct_gpu(c);
        self.settle(r)
    }

    /// The picture's samples read back from the GPU; `None`: this one is the CPU's.
    pub fn reconstruct(&mut self, c: &Arc<CoefPicture>) -> Option<Picture> {
        if self.policy.retry.off() {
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
        let t = self.policy.settle(r, Instant::now());
        if self.policy.retry.off()
            && let Some(r) = self.recon.as_mut()
        {
            r.let_go();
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

    fn policy(first: u64) -> Policy {
        let s = Duration::from_secs;
        Policy::new(Retry::new(s(first), s(600)))
    }

    /// Too large: that picture only, the GPU kept, said once; a real failure: off until its
    /// wait is over, and longer after the next.
    #[test]
    fn too_large_is_one_picture_a_failure_lasts() {
        let mut now = Instant::now();
        let mut p = policy(10);
        assert_eq!(p.settle(Ok(1u8), now), Some(1));
        assert!(
            p.note.is_none(),
            "nothing to say of a GPU that never failed"
        );
        assert_eq!(p.settle(too_large(), now), None);
        assert!(matches!(p.note.take(), Some(Note::TooLarge(_))));
        assert!(!p.retry.off());
        assert_eq!(p.settle(too_large(), now), None);
        assert!(p.note.is_none(), "said once");
        assert_eq!(p.settle(Ok(2u8), now), Some(2));
        for wait in [10, 20] {
            let wait = Duration::from_secs(wait);
            let lost = io::Error::other("lost device");
            assert_eq!(p.settle::<u8>(Err(lost), now), None);
            assert!(p.retry.off());
            assert!(matches!(p.note.take(), Some(Note::Failed(_, Some(w))) if w == wait));
            assert!(!p.try_again(now + wait / 2));
            now += wait;
            assert!(p.try_again(now) && !p.retry.off());
            assert!(!p.try_again(now), "asked for again once");
        }
        // The first picture made there says so, the next ones nothing.
        assert_eq!(p.settle(Ok(3u8), now), Some(3));
        assert!(matches!(p.note.take(), Some(Note::Back)));
        assert_eq!(p.settle(Ok(4u8), now), Some(4));
        assert!(p.note.is_none());
    }

    /// With a first wait of zero a failure is for good.
    #[test]
    fn a_wait_of_zero_is_never() {
        let now = Instant::now();
        let mut p = policy(0);
        assert_eq!(p.settle::<u8>(Err(io::Error::other("lost")), now), None);
        assert!(matches!(p.note.take(), Some(Note::Failed(_, None))));
        assert!(!p.try_again(now + Duration::from_secs(1_000_000)));
    }

    /// One line and one rule for every program: only a failure stops the coefficients.
    #[test]
    fn a_note_says_the_same_everywhere() {
        let big = Note::TooLarge(io::Error::other("8K"));
        let lost = || io::Error::other("lost device");
        let gone = Note::Failed(lost(), None);
        let away = Note::Failed(lost(), Some(Duration::from_secs(10)));
        assert!(!big.gpu_gone() && !Note::Back.gpu_gone());
        assert!(gone.gpu_gone() && away.gpu_gone());
        assert!(big.line().starts_with("8K; "));
        assert!(gone.line().contains("from now on"));
        assert!(away.line().contains("tried again in 10 s"));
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
