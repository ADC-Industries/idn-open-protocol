# idn-shq-gpu

Reconstructs SpeedHQ pictures on the GPU. The CPU reads the bitstream into coefficients
(`idn_open_protocol::shq::CoefPicture`, which a receiver gets from
`input::InputConfig::coefficients`), and the GPU does the inverse DCT and writes the
samples. The inverse DCT was about half of a 2160p picture's CPU decode, so moving it to
the GPU is most of the saving. Through wgpu (Vulkan, DX12 or Metal); MIT OR Apache-2.0.

Two callers share it: SpeedHQ receivers and the OBS plugin read the samples back to the
CPU (`Reconstructor`); the switcher's compositor keeps them on the GPU (`idct`).

## Which API

- **`Reconstructor` — samples back to the CPU.** For a receiver that hands pictures on in
  memory. `Reconstructor::new(gpu)`, then `reconstruct(&Arc<CoefPicture>) -> io::Result<Picture>`. The `Picture` is exactly what `shq::reconstruct` produces on the CPU (bit for
  bit in f64; in f32, a sample may be one step off). `recycle(picture)` hands its plane
  buffers back to be filled again, so a steady stream doesn't reallocate. An `Err` of kind
  `FileTooLarge` is one picture too large for this GPU's buffers (that one on the CPU, the
  GPU kept); any other `Err` means the GPU can't be relied on (a lost or out-of-memory
  device): reconstruct on the CPU, and try the GPU again after a while.

- **`Decode` — pictures left on the GPU, by the way that measures better.** For a receiver
  that draws on the GPU (the switcher's inputs, the display). `Decode::adopt(&hand)` or
  `Decode::new(Some(reconstructor))`. For each `VideoIn`, `Came::of(&v)` (`None`: not SpeedHQ
  decoded here), `make(&coefficients)` where it came as coefficients (`None`: reconstruct this
  one on the CPU), then `after(&came)`, whose `Told` says whether to ask the input for
  coefficients or for samples from now on (`Input::set_coefficients`) and what to log. The
  first time a machine sees a size and rate, the GPU and the CPU's decoder each make the
  stream's own pictures for a moment; the better one is kept in `shq-decode.txt` in the state
  folder and used at once from then on. It is measured again only when the GPU falls behind.
  `IDN_SHQ_DECODE=gpu` or `cpu` fixes the way. The rule below is part of it.

  **More than 8 bits.** With `InputConfig::precise_coefficients` beside `coefficients` and
  `precise` (or `precise_hdr`), a source above 8 bits or in HDR comes as coefficients whose
  `depth` is 16 bits, and `make` gives a `GpuPicture` of 16-bit samples: those of
  `Picture::precise`, 3 fraction bits, `value << 5`. Look at its `desc.depth` before you read
  it; `desc.bits` is what the source meant, and its colours are the frame's
  (`with_color(v.rgb)`). A source's first picture comes in 8 bits, before the input knows what
  it is. On the CPU's way, and for a picture the GPU can't take (`shq::reconstruct`), the same
  samples are in `Picture::precise`. Which way is better is measured, and kept, apart from the
  same size in 8 bits. Without `precise_coefficients` such a source comes as samples.

- **`OrCpu` — the rule for a failing GPU, done for you.** Every IDN receiver uses it (the OBS
  plugin directly, the others in `Decode`): `OrCpu::new(Some(reconstructor))` or `OrCpu::adopt(&hand)`, then
  `reconstruct(&c)` / `reconstruct_gpu(&c)` give `None` when that picture is the CPU's,
  `reconstruct_gpu_or_cpu` does the CPU reconstruction itself, and `take_note()` says once
  what to log (`Note::TooLarge`, `Note::Failed`, `Note::Back`). After a failure the pictures are
  the CPU's until the GPU is tried again: after 10 s, then twice as long after each failure up
  to 10 minutes (`IDN_GPU_RETRY_S=10,600`; `0`: not until a restart). Ask `try_again()` at each
  picture: `true` once the wait is over, and coefficients are asked for again.

- **`idct::Recon` — samples stay on the GPU.** The lower-level building block.
  `Recon::new(&wgpu::Device, Precision)` (8-bit samples; `Recon::with_depth` for 16), then `record(&device, &mut encoder, &coefs,
  &pics, &jobs)` records the inverse-DCT compute pass into a command encoder you own,
  reading a coefficient buffer and writing a samples buffer you provide (pack the
  coefficients with `idct::pack` / `pack_into`). This is what the switcher's compositor
  uses to keep pictures on the GPU; use it when you have your own wgpu device and pipeline
  — see "The device" below.

## The device, and one per process

`Reconstructor` runs on a shared `Gpu`. `Gpu::shared() -> Option<Arc<Gpu>>` opens the
process's device on first use and returns that same one every time (`None` if there is no
usable, non-software GPU). `Gpu::open()` makes an unshared one.

**There is one wgpu device per process, by design.** Some Vulkan loaders race when a
process stands up more than one device, so `Gpu::shared` is a singleton and every
`Reconstructor` uses it. If your host application already has a wgpu device, don't stand up
a second one for SpeedHQ work — give the crate yours:

- **Hand your device in:** `Gpu::adopt(device, queue)` wraps a clone of your own
  `Device`/`Queue` (both are cheap, reference-counted handles) as a `Gpu`; build
  `Reconstructor`s on an `Arc` of it. The one device in the process is then yours, and the
  samples come back to the CPU exactly as with `shared`. An adopted device keeps *your*
  uncaptured-error handler (an opened one gets the crate's); `reconstruct` still returns
  `Err` on a submission or read-back failure.
- **Or keep the pictures on your device:** drive `idct::Recon::new(&your_device, precision)`
  directly and record the pass yourself (as the switcher's compositor does), so the samples
  never leave the GPU.
- **No device of your own?** `Gpu::shared()` opens and owns the single process device
  for you.

## Arithmetic (f64 / f32)

`Precision::F64` matches the CPU exactly; `Precision::F32` is for GPUs without f64 shaders
(a sample one step off now and then). `Precision::for_features(device.features())`
chooses f64 where the device has it, unless `IDN_GPU_IDCT` is `f32` (one switch for every
program: switcher, display, OBS plugin) or, with it unset, the machine's video settings say
`fast`.
`Gpu::precision` and `Gpu::has_f64` report what a device does; one without f64 is forced to
f32 regardless of what you ask for.

## Output format and colour

`reconstruct` yields an `shq::Picture`: **planar Y'CbCr**, not RGB and not an sRGB texture.
Per `shq::Plane`, the samples are **limited range** (Y 16–235, Cb/Cr 16–240, 128 = neutral)
at 8 bits. A `high_precision` (10-bit/HDR) source has 11 bits (`value << 5` in 16-bit
samples): `reconstruct_gpu` makes them where the coefficients' `depth` asks, the input's own
decoder and `shq::reconstruct` in `Picture::precise`; `reconstruct` reads back 8. Alpha, when the layout has
it, is a **separate plane, straight (not premultiplied)**, 0–255. The chroma layout —
4:2:2, 4:2:0, 4:4:4, with or without alpha — is `Picture::fourcc`. Convert to RGB and
apply the transfer you need yourself; the samples are the video's own non-linear
(gamma-encoded) Y'CbCr, BT.709 for SDR.

## Synchronisation and ownership

`Reconstructor::reconstruct` submits the work and blocks until the samples are mapped back,
so you receive a finished `Picture` and own it — there is no fence for you to manage. The
`idct::Recon` path hands you a recorded pass instead: you submit it on your own queue,
order it against your render pass yourself, and own the lifetime of the `coefs`/`pics`
buffers. The shared `Gpu` installs an uncaptured-error handler, so a device error comes
back to you as an `Err` rather than panicking wgpu's default handler.

## Build

`cargo build -p idn-shq-gpu`. Requires **wgpu 31** (the switcher's version too, so an app
embedding both agrees on one wgpu; `Cargo.toml` has the exact one). wgpu pulls the platform's
Vulkan, DX12 or Metal backend. There are no codecs here — only the inverse DCT; reading
the bitstream into coefficients is in `idn-open-protocol` (`shq`).
