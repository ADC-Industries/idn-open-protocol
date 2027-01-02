//! A screen's pictures made planar on a GPU of the capture's own, and shared there with what
//! takes them.

use super::*;
use crate::gpu_planes::plane_sizes;
#[cfg(target_os = "linux")]
use crate::gpu_planes::read_back;
use idn_common::sync::LockOk as _;

/// A screen's pictures made planar on a GPU of the capture's own while what takes them
/// takes them there (§E.27): a receiver whose SpeedHQ is encoded on the GPU (an NDI
/// decoder), one on this machine on the GPU (a switcher), a recording from the GPU. The
/// RGB goes up and nothing more is done on the CPU; with samples wanted too (a receiver
/// that takes them in memory) the CPU's conversion goes with it. `IDN_CAPTURE_GPU=0`:
/// always on the CPU (to compare).
pub(super) struct OnGpu {
    // (Read on Linux only: the DMA-BUF path.)
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) hand: idn_open_protocol::gpu::GpuHandIn,
    conv: idn_open_protocol::rgb_gpu::RgbToPlanes,
    /// The first error its device reported, whoever worked there (the output's encoders do
    /// too): the capture gives the GPU up on it.
    errors: idn_open_protocol::gpu::ErrorSlot,
    /// Its pictures' read-back buffers.
    #[cfg(target_os = "linux")]
    down: idn_open_protocol::gpu::ReadBuffers,
    on: bool,
}

impl OnGpu {
    /// A GPU for `output` (given it), or `None` (none here, a software one, turned off).
    pub(super) fn open(output: &Output) -> Option<OnGpu> {
        // (Not with the machine's processor set to the CPU, §N.13: everything there.)
        if idn_common::switches::off("IDN_CAPTURE_GPU")
            || idn_open_protocol::node::video::machine().processor
                == Some(idn_open_protocol::node::video::Processor::Cpu)
        {
            return None;
        }
        // A second sink for the same output (the direct stream failed: the screen share
        // instead) takes the device the first gave it: no second device opened and given.
        let hand = match output.gpu() {
            Some(hand) => hand,
            None => {
                let hand = idn_open_protocol::gpu::open_device("idn capture", false)?;
                output.use_gpu(Some(hand.clone()));
                hand
            }
        };
        // (A capture's own, always: nobody else gave this output one.)
        let errors = idn_open_protocol::gpu::catch_errors(&hand.device);
        Some(OnGpu {
            errors,
            conv: idn_open_protocol::rgb_gpu::RgbToPlanes::new(&hand),
            hand,
            #[cfg(target_os = "linux")]
            down: Default::default(),
            on: false,
        })
    }

    /// `Err` once the device reported an error.
    fn works(&self) -> io::Result<()> {
        let error = self.errors.lock_ok().take();
        error.map_or(Ok(()), |e| Err(io::Error::other(format!("GPU: {e}"))))
    }

    /// A picture already planar on this GPU (a Wayland desktop's, DMA-BUF), timestamped
    /// `taken`, sent from there: its samples read back only while a receiver takes them
    /// in memory. Whether it was sent; `Err`: the GPU is to be given up.
    #[cfg(target_os = "linux")]
    pub(super) fn send_picture(
        &self,
        output: &Output,
        w: usize,
        h: usize,
        pic: &idn_open_protocol::gpu::GpuPicture,
        taken: Option<i64>,
    ) -> io::Result<bool> {
        self.works()?;
        if output.samples_wanted() {
            let sizes = plane_sizes(pic);
            match read_back(&sizes, pic, &self.hand, &self.down) {
                Ok(planes) => {
                    let _ = output.send_planes_gpu(
                        OnGpu::planar(w, h, planes, taken),
                        &pic.buffer,
                        &pic.planes,
                    );
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!("capture: {e}"));
                    return Ok(false);
                }
            }
        } else {
            OnGpu::send_sizes(output, w, h, pic, taken);
        }
        Ok(true)
    }

    /// The picture (`data`, RGB rows `stride` apart, BGRA with `bgr`, its timestamp
    /// `taken`) sent from the GPU, `cpu` making its planes in memory if they are wanted
    /// too; false (not sent) while nothing takes it on the GPU. `Err`, not sent: the GPU is to
    /// be given up.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send(
        &mut self,
        output: &Output,
        data: &[u8],
        w: usize,
        h: usize,
        stride: usize,
        bgr: bool,
        taken: Option<i64>,
        cpu: impl FnOnce() -> io::Result<idn_open_protocol::api::PlanarFrame>,
    ) -> io::Result<bool> {
        self.works()?;
        let on = output.wants_gpu_pictures();
        if on != self.on {
            self.on = on;
            idn_open_protocol::log::log(if on {
                "capture: pictures made planar on the GPU (what takes them takes them there)"
            } else {
                "capture: pictures made planar on the CPU (nothing takes them on the GPU)"
            });
        }
        if !on {
            return Ok(false);
        }
        let cfg = idn_open_protocol::color::ColorConfig::default();
        let pic = self
            .conv
            .convert(data, w, h, stride, bgr, &cfg)
            .map_err(io::Error::other)?;
        self.works()?;
        if output.samples_wanted() {
            let mut f = cpu()?;
            f.timestamp = taken;
            let _ = output.send_planes_gpu(f, &pic.buffer, &pic.planes);
        } else {
            OnGpu::send_sizes(output, w, h, &pic, taken);
        }
        Ok(true)
    }

    /// `pic` sent from the GPU with its planes' sizes only: nothing takes its samples in
    /// memory.
    fn send_sizes(
        output: &Output,
        w: usize,
        h: usize,
        pic: &idn_open_protocol::gpu::GpuPicture,
        taken: Option<i64>,
    ) {
        let f = OnGpu::planar(w, h, plane_sizes(pic), taken);
        let _ = output.send_planes_gpu_sizes(f, &pic.buffer, &pic.planes);
    }

    /// A 4:2:2 picture of `planes`, timestamped `taken` (`None`: when sent).
    pub(super) fn planar(
        w: usize,
        h: usize,
        planes: Vec<idn_open_protocol::shq::Plane>,
        taken: Option<i64>,
    ) -> idn_open_protocol::api::PlanarFrame {
        idn_open_protocol::api::PlanarFrame {
            layout: idn_open_protocol::shq::Fourcc::Shq2,
            width: w,
            height: h,
            planes: Arc::new(planes),
            timestamp: taken,
            timecode: None,
            own_clock: false,
            audio: None,
            coded: None,
            color: None,
        }
    }
}
