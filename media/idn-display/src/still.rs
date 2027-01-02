//! Pictures that aren't a feed (idn-display.md §D.8): the fallback's logo and slides read
//! from PNG or JPEG files, and the identify overlay (the screen's number and name, large).

use crate::receive::{Kind, Picture};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

/// The largest picture file taken (pixels on a side); bigger ones are refused, not
/// scaled.
pub const MAX_SIDE: usize = 8192;

/// The largest picture file read, in bytes (a picture of [`MAX_SIDE`] uncompressed at the
/// most bits a PNG has).
const MAX_FILE: u64 = 512 << 20;

/// Pixel bytes of pictures read from files kept, at most (the newest is kept whatever
/// its size).
const KEPT_BYTES: usize = 256 << 20;

/// How long after a picture that couldn't be read it is tried again while it is asked for.
const FAILED_AGAIN: Duration = Duration::from_secs(10);

/// Threads reading files at a time, at most: one asked for, the others left behind on a
/// share that doesn't answer.
const READERS_MOST: usize = 3;

/// Pictures read from files, kept: the slideshow's slides decoded once, not each time
/// round, and the logo once, not each time the fallback comes back. The most recently
/// shown last; the oldest let go past [`KEPT_BYTES`]. Files are read on a thread of their
/// own, one at a time, and never waited for: a share that stopped answering held up the
/// screen's loop, the feed's pictures with it. After new settings ([`Kept::renew`]) a
/// picture still named by them is kept, and read again in the background when it is next
/// asked for (one whose file can't be read then stays as it was).
#[derive(Default)]
pub struct Kept {
    pics: Vec<Pic>,
    reading: Option<Reading>,
    /// The picture that couldn't be read last, when, and why.
    failed: Option<(PathBuf, Instant, String)>,
    /// A folder's pictures, listed and not yet taken.
    listed: Option<(PathBuf, Vec<PathBuf>)>,
    /// A kept picture was read again ([`Kept::read_again`]).
    renewed: bool,
    /// Held by each reading thread while it runs.
    readers: Arc<()>,
}

struct Pic {
    path: PathBuf,
    pic: Picture,
    /// Read before the settings last changed: read again when next asked for.
    old: bool,
}

/// What a thread reads now: a picture, or (`folder`) a folder's list.
struct Reading {
    path: PathBuf,
    folder: bool,
    answer: Receiver<Answer>,
}

enum Answer {
    Picture(Result<Picture, String>),
    Slides(Result<Vec<PathBuf>, String>),
}

/// A picture asked of [`Kept`].
pub enum Look<'a> {
    Here(&'a Picture),
    /// Being read (or waiting to be): asked again at the next tick.
    Coming,
    /// It can't be read (tried again after [`FAILED_AGAIN`]).
    Failed,
}

impl Kept {
    /// The picture in `path`: kept from before, else read in the background.
    pub fn get(&mut self, path: &Path, now: Instant) -> Look<'_> {
        self.take_in(now);
        if let Some(i) = self.pics.iter().position(|p| p.path == path) {
            if self.pics[i].old && self.read(path, false) {
                self.pics[i].old = false;
            }
            let p = self.pics.remove(i);
            self.pics.push(p);
            return Look::Here(&self.pics.last().expect("one put there above").pic);
        }
        if let Some((p, at, _)) = &self.failed
            && p == path
        {
            // (Failed until the next try worked: not on its way again and again.)
            if now.saturating_duration_since(*at) >= FAILED_AGAIN {
                self.read(path, false);
            }
            return Look::Failed;
        }
        self.read(path, false);
        Look::Coming
    }

    /// Whether a kept picture was read again since the last look: to be given to the
    /// renderer again.
    pub fn read_again(&mut self, now: Instant) -> bool {
        self.take_in(now);
        std::mem::take(&mut self.renewed)
    }

    /// The pictures of the folder `dir`, by name, listed in the background: `None` until
    /// they are (or when it couldn't be read), then once.
    pub fn slides(&mut self, dir: &Path, now: Instant) -> Option<Vec<PathBuf>> {
        self.take_in(now);
        self.listed.take_if(|(d, _)| *d == *dir).map(|(_, l)| l)
    }

    /// Lists `dir` for [`Kept::slides`]; `false`: something else is being read, to be asked
    /// again.
    pub fn list(&mut self, dir: &Path) -> bool {
        self.read(dir, true)
    }

    /// Whether a folder is being listed.
    pub fn listing(&self) -> bool {
        self.reading.as_ref().is_some_and(|r| r.folder)
    }

    /// New settings, with this logo and this slideshow's folder (either may be empty): what
    /// they don't name let go.
    pub fn renew(&mut self, logo: &Path, slideshow: &Path) {
        let named = |p: &Path| p == logo || p == slideshow || p.parent() == Some(slideshow);
        self.pics.retain(|p| named(&p.path));
        for p in &mut self.pics {
            p.old = true;
        }
        // (One that doesn't answer is left to itself.)
        let _ = self.reading.take_if(|r| !named(&r.path));
        self.failed = None;
        self.listed = None;
    }

    /// Reads `path` on a thread of its own (one at a time): whether it was started.
    fn read(&mut self, path: &Path, folder: bool) -> bool {
        if self.reading.is_some() || Arc::strong_count(&self.readers) > READERS_MOST {
            return false;
        }
        let (tx, answer) = channel();
        let (p, running) = (path.to_path_buf(), self.readers.clone());
        let started = std::thread::Builder::new()
            .name("idn-display-still".into())
            .spawn(move || {
                let _running = running;
                let _ = tx.send(if folder {
                    Answer::Slides(slides(&p))
                } else {
                    Answer::Picture(load(&p))
                });
            });
        if started.is_ok() {
            self.reading = Some(Reading {
                path: path.to_path_buf(),
                folder,
                answer,
            });
        }
        started.is_ok()
    }

    /// Takes in what the reading thread has read, if it has.
    fn take_in(&mut self, now: Instant) {
        let Some(r) = &self.reading else { return };
        let answer = match r.answer.try_recv() {
            Err(TryRecvError::Empty) => return,
            Ok(a) => a,
            // (A panic in it: a file its decoder doesn't stand.)
            Err(TryRecvError::Disconnected) => {
                Answer::Picture(Err(format!("{}: not readable", r.path.display())))
            }
        };
        let path = self.reading.take().expect("seen above").path;
        match answer {
            Answer::Slides(Ok(l)) => self.listed = Some((path, l)),
            Answer::Picture(Ok(pic)) => {
                self.failed = None;
                let had = self.pics.len();
                self.pics.retain(|p| p.path != path);
                self.renewed |= self.pics.len() < had;
                self.pics.push(Pic {
                    path,
                    pic,
                    old: false,
                });
                let mut total: usize = self.pics.iter().map(|p| bytes(&p.pic)).sum();
                while total > KEPT_BYTES && self.pics.len() > 1 {
                    total -= bytes(&self.pics.remove(0).pic);
                }
            }
            Answer::Slides(Err(e)) | Answer::Picture(Err(e)) => {
                // (Said once while it stays the same.)
                if self.failed.as_ref().is_none_or(|(_, _, was)| *was != e) {
                    idn_common::err_line!("idn-display: {e}");
                }
                self.failed = Some((path, now, e));
            }
        }
    }
}

/// A picture's sample bytes.
fn bytes(p: &Picture) -> usize {
    match &p.kind {
        Kind::Rgba(v) => v.len(),
        Kind::Planes { y, cb, cr, .. } => y.len() + cb.len() + cr.len(),
        // (Not in this memory; never read from a file.)
        Kind::Gpu { .. } | Kind::GpuRgba(_) | Kind::GpuRgb10(_) => 0,
    }
}

/// Whether `path` is a picture this reads (by its extension).
pub fn is_picture(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg"))
}

/// A PNG or JPEG file as an RGBA picture.
pub fn load(path: &Path) -> Result<Picture, String> {
    let bytes = idn_common::fsutil::read_capped(path, MAX_FILE)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// PNG or JPEG bytes (by their signature) as an RGBA picture.
pub fn decode(bytes: &[u8]) -> Result<Picture, String> {
    let (w, h, rgba) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        png_rgba(bytes)?
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        jpeg_rgba(bytes)?
    } else {
        return Err("not a PNG or JPEG picture".into());
    };
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || rgba.len() < w * h * 4 {
        return Err(format!(
            "a picture of {w}×{h}: 1 to {MAX_SIDE} pixels a side"
        ));
    }
    Ok(Picture {
        width: w as u32,
        height: h as u32,
        kind: Kind::Rgba(rgba),
        came: None,
    })
}

fn png_rgba(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info().map_err(|e| e.to_string())?;
    let (w, h) = (r.info().width as usize, r.info().height as usize);
    if w > MAX_SIDE || h > MAX_SIDE {
        return Err(format!(
            "a picture of {w}×{h}: at most {MAX_SIDE} pixels a side"
        ));
    }
    let mut buf = vec![0u8; r.output_buffer_size().ok_or("too large")?];
    let info = r.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let px = w * h;
    let line = info.line_size;
    // Already 8-bit RGBA in rows with nothing between them (EXPAND and STRIP_16 made it
    // so): the decoder's buffer is the picture, kept as it is.
    if info.color_type == png::ColorType::Rgba && line == w * 4 && info.buffer_size() >= px * 4 {
        buf.truncate(px * 4);
        return Ok((w, h, flatten(buf)));
    }
    // Else row by row, the layout chosen once (it was matched again at every pixel).
    let expand: fn(&[u8], &mut Vec<u8>) = match info.color_type {
        png::ColorType::Rgba => |r: &[u8], out: &mut Vec<u8>| out.extend_from_slice(r),
        png::ColorType::Rgb => |r: &[u8], out: &mut Vec<u8>| {
            for p in r.as_chunks::<3>().0 {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        },
        png::ColorType::GrayscaleAlpha => |r: &[u8], out: &mut Vec<u8>| {
            for p in r.as_chunks::<2>().0 {
                out.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
        },
        png::ColorType::Grayscale => |r: &[u8], out: &mut Vec<u8>| {
            for &g in r {
                out.extend_from_slice(&[g, g, g, 255]);
            }
        },
        // EXPAND turns palettes into RGB(A).
        png::ColorType::Indexed => return Err("a palette PNG not expanded".into()),
    };
    let bytes_pp = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        _ => 1,
    };
    let src = &buf[..info.buffer_size()];
    let mut out = Vec::with_capacity(px * 4);
    for y in 0..h {
        expand(&src[y * line..][..w * bytes_pp], &mut out);
    }
    Ok((w, h, flatten(out)))
}

fn jpeg_rgba(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_SIDE)
        .set_max_height(MAX_SIDE);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(std::io::Cursor::new(bytes), opts);
    let rgba = d.decode().map_err(|e| format!("{e:?}"))?;
    let (w, h) = d.dimensions().ok_or("no size")?;
    Ok((w, h, rgba))
}

/// A picture with transparency over black (the screen behind a logo is black).
fn flatten(mut rgba: Vec<u8>) -> Vec<u8> {
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a < 255 {
            for c in &mut p[..3] {
                *c = (*c as u32 * a / 255) as u8;
            }
            p[3] = 255;
        }
    }
    rgba
}

/// The test pattern at the screen's size (`test_pattern`, §D.8): seven colour bars at
/// 75% over the top two thirds, a grey ramp from black to white under them, a white
/// edge two pixels wide (what overscan hides shows) and a cross at the centre.
pub fn test_pattern(width: u32, height: u32) -> Picture {
    let w = (width as usize).clamp(16, MAX_SIDE);
    let h = (height as usize).clamp(16, MAX_SIDE);
    const BARS: [[u8; 3]; 7] = [
        [191, 191, 191],
        [191, 191, 0],
        [0, 191, 191],
        [0, 191, 0],
        [191, 0, 191],
        [191, 0, 0],
        [0, 0, 191],
    ];
    let mut out = vec![255u8; w * h * 4];
    let split = h * 2 / 3;
    let (cx, cy, arm) = (w / 2, h / 2, (h / 20).max(4));
    for y in 0..h {
        for x in 0..w {
            let edge = x < 2 || y < 2 || x >= w - 2 || y >= h - 2;
            let cross = (x == cx && y.abs_diff(cy) <= arm) || (y == cy && x.abs_diff(cx) <= arm);
            let px = if edge || cross {
                [255, 255, 255]
            } else if y < split {
                BARS[(x * 7 / w).min(6)]
            } else {
                let g = (x * 255 / (w - 1)) as u8;
                [g, g, g]
            };
            out[(y * w + x) * 4..(y * w + x) * 4 + 3].copy_from_slice(&px);
        }
    }
    Picture {
        width: w as u32,
        height: h as u32,
        kind: Kind::Rgba(out),
        came: None,
    }
}

/// The pictures of a folder, by name. A link is taken only to a file in the same folder (or
/// one inside it): one leading out would show any file of this machine, and give it back as
/// a thumbnail.
pub fn slides(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let said = |e: std::io::Error| format!("{}: {e}", dir.display());
    let real = dir.canonicalize().map_err(said)?;
    let stays = |e: &std::fs::DirEntry| match e.file_type() {
        Ok(t) if t.is_symlink() => e.path().canonicalize().is_ok_and(|p| p.starts_with(&real)),
        Ok(_) => true,
        Err(_) => false,
    };
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .map_err(said)?
        .flatten()
        .filter(|e| is_picture(&e.path()) && stays(e))
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    v.sort();
    Ok(v)
}

/// The identify overlay (§D.8.6), straight RGBA of `w × h` (drawn over the whole screen,
/// sampled without smoothing): a dark band across the middle, the first line large (the
/// screen's number), the others under it.
pub fn identify(lines: &[String], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    if w == 0 || h == 0 || lines.is_empty() {
        return out;
    }
    let big = (h / 3 / 7).max(1);
    let small = (h / 16 / 7).max(1);
    let total = 7 * big + lines.len().saturating_sub(1) * 9 * small;
    let pad = 4 * small;
    let top = h.saturating_sub(total) / 2;
    let (y0, y1) = (top.saturating_sub(pad), (top + total + pad).min(h));
    for y in y0..y1 {
        for x in 0..w {
            out[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[0, 0, 0, 180]);
        }
    }
    let mut ty = top;
    for (k, line) in lines.iter().enumerate() {
        let scale = if k == 0 { big } else { small };
        let tw = idn_common::font5x7::width(line, scale).min(w);
        let x = w.saturating_sub(tw) / 2;
        idn_common::font5x7::draw(line, x, ty, scale, w - x, |px, py| {
            if px < w && py < h {
                out[(py * w + px) * 4..(py * w + px) * 4 + 4].copy_from_slice(&[255; 4]);
            }
        });
        ty += if k == 0 {
            7 * big + 2 * small
        } else {
            9 * small
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_pattern_fills_the_screen() {
        let p = test_pattern(1920, 1080);
        assert_eq!((p.width, p.height), (1920, 1080));
        let Kind::Rgba(px) = &p.kind else { panic!() };
        let at = |x: usize, y: usize| &px[(y * 1920 + x) * 4..(y * 1920 + x) * 4 + 4];
        assert_eq!(at(0, 500), [255, 255, 255, 255], "the edge");
        assert_eq!(at(100, 100), [191, 191, 191, 255], "the first bar");
        assert_eq!(at(1900, 100), [0, 0, 191, 255], "the last bar");
        assert_eq!(at(10, 1000)[0], 1, "the ramp's dark end");
    }

    #[test]
    fn png_and_jpeg_files_become_pictures() {
        // A 3 × 2 RGBA PNG, half transparent red over black.
        let mut png_bytes = Vec::new();
        {
            let mut e = png::Encoder::new(&mut png_bytes, 3, 2);
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            let mut w = e.write_header().unwrap();
            let px: Vec<u8> = (0..6).flat_map(|_| [255u8, 0, 0, 128]).collect();
            w.write_image_data(&px).unwrap();
        }
        let p = decode(&png_bytes).unwrap();
        assert_eq!((p.width, p.height), (3, 2));
        let Kind::Rgba(rgba) = &p.kind else { panic!() };
        assert_eq!(&rgba[..4], &[128, 0, 0, 255]);
        // RGB and grey PNGs, row by row into RGBA.
        let encode = |colour: png::ColorType, px: &[u8]| {
            let mut bytes = Vec::new();
            let mut e = png::Encoder::new(&mut bytes, 3, 2);
            e.set_color(colour);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().unwrap().write_image_data(px).unwrap();
            bytes
        };
        for (colour, px, want) in [
            (
                png::ColorType::Rgb,
                [10u8, 20, 30].repeat(6),
                [10, 20, 30, 255],
            ),
            (png::ColorType::Grayscale, vec![77u8; 6], [77, 77, 77, 255]),
            (
                png::ColorType::GrayscaleAlpha,
                [200u8, 255].repeat(6),
                [200, 200, 200, 255],
            ),
        ] {
            let p = decode(&encode(colour, &px)).unwrap();
            let Kind::Rgba(rgba) = &p.kind else { panic!() };
            assert_eq!(rgba.len(), 3 * 2 * 4);
            assert!(
                rgba.as_chunks::<4>().0.iter().all(|p| *p == want),
                "{colour:?}"
            );
        }
        // A JPEG from the shared encoder.
        let rgba: Vec<u8> = (0..64 * 32).flat_map(|_| [0u8, 0, 255, 255]).collect();
        let j = idn_common::jpeg::encode_rgba(64, 32, &rgba, 90);
        let p = decode(&j).unwrap();
        assert_eq!((p.width, p.height), (64, 32));
        let Kind::Rgba(rgba) = &p.kind else { panic!() };
        assert!(rgba[2] > 200 && rgba[0] < 40, "{:?}", &rgba[..4]);
        assert!(decode(b"GIF89a").is_err());
        // A folder's pictures, by name.
        let dir = idn_common::testing::TempDir::new("display-slides");
        std::fs::write(dir.join("b.png"), &png_bytes).unwrap();
        std::fs::write(dir.join("a.JPG"), &j).unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        let s = slides(&dir).unwrap();
        assert!(slides(&dir.join("nowhere")).is_err());
        assert_eq!(
            s.iter()
                .map(|p| p.file_name().unwrap().to_str().unwrap())
                .collect::<Vec<_>>(),
            ["a.JPG", "b.png"]
        );
        assert!(load(&s[0]).is_ok());
    }

    /// A link in a slideshow's folder that leads out of it isn't one of its slides; one to a
    /// picture of the folder is.
    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_folder_is_no_slide() {
        use std::os::unix::fs::symlink;
        let dir = idn_common::testing::TempDir::new("display-slide-links");
        let folder = dir.join("slides");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(dir.join("outside.png"), b"x").unwrap();
        std::fs::write(folder.join("b.png"), b"x").unwrap();
        symlink(dir.join("outside.png"), folder.join("a.png")).unwrap();
        symlink("../outside.png", folder.join("c.png")).unwrap();
        symlink("b.png", folder.join("d.png")).unwrap();
        assert_eq!(
            slides(&folder).unwrap(),
            [folder.join("b.png"), folder.join("d.png")]
        );
    }

    /// `path` asked for until it is read or can't be: its width.
    fn wait(kept: &mut Kept, path: &Path) -> Option<u32> {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            match kept.get(path, Instant::now()) {
                Look::Here(p) => return Some(p.width),
                Look::Failed => return None,
                Look::Coming => assert!(Instant::now() < until, "never read"),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Kept once read: shown again with the file gone, also after new settings that still
    /// name it; let go by settings that don't.
    #[test]
    fn a_picture_read_is_kept_while_the_settings_name_it() {
        let dir = idn_common::testing::TempDir::new("display-kept");
        let px = vec![200u8; 16 * 8 * 4];
        let (a, b) = (dir.join("a.jpg"), dir.join("slides/b.jpg"));
        std::fs::create_dir(dir.join("slides")).unwrap();
        for p in [&a, &b] {
            std::fs::write(p, idn_common::jpeg::encode_rgba(16, 8, &px, 90)).unwrap();
        }
        let mut kept = Kept::default();
        assert_eq!(wait(&mut kept, &a), Some(16));
        assert_eq!(wait(&mut kept, &b), Some(16));
        std::fs::remove_file(&a).unwrap();
        assert_eq!(wait(&mut kept, &a), Some(16));
        // Other settings, the same logo: there at once, and still there once the reading
        // again has failed.
        kept.renew(&a, &dir.join("slides"));
        assert_eq!(kept.pics.len(), 2);
        assert!(matches!(kept.get(&a, Instant::now()), Look::Here(_)));
        while kept.reading.is_some() {
            kept.take_in(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(kept.get(&a, Instant::now()), Look::Here(_)));
        // Another logo, no slideshow.
        kept.renew(&dir.join("c.jpg"), Path::new(""));
        assert_eq!(kept.pics.len(), 0);
        assert_eq!(wait(&mut kept, &a), None);
    }

    /// A read that doesn't answer (a share that hangs) holds nobody up: other pictures are
    /// only waited for, and new settings leave it behind, up to so many threads.
    #[test]
    fn a_read_that_hangs_is_not_waited_for() {
        let mut kept = Kept::default();
        let hung = Path::new("/share/logo.png");
        let (_never, answer) = channel();
        kept.reading = Some(Reading {
            path: hung.into(),
            folder: false,
            answer,
        });
        let now = Instant::now();
        assert!(matches!(kept.get(hung, now), Look::Coming));
        assert!(!kept.list(Path::new("/share/slides")));
        kept.renew(hung, Path::new(""));
        assert!(kept.reading.is_some(), "still the logo asked for");
        kept.renew(Path::new("/other.png"), Path::new(""));
        assert!(kept.reading.is_none());
        let _left: Vec<_> = (0..READERS_MOST).map(|_| kept.readers.clone()).collect();
        assert!(matches!(
            kept.get(Path::new("/other.png"), now),
            Look::Coming
        ));
        assert!(kept.reading.is_none(), "no further thread");
    }

    #[test]
    fn identify_draws_the_number_large_in_the_middle() {
        let (w, h) = (480, 270);
        let o = identify(&["2".into(), "DP-2".into()], w, h);
        let lit = o.as_chunks::<4>().0.iter().filter(|p| p[0] == 255).count();
        assert!(lit > 500, "{lit} pixels of text");
        // The corners are clear (the desktop's picture shows there).
        assert_eq!(o[3], 0);
        assert_eq!(o[(w * h - 1) * 4 + 3], 0);
        // The band behind the text is dark and half see-through.
        let mid = (h / 2 * w + 5) * 4;
        assert_eq!(&o[mid..mid + 4], &[0, 0, 0, 180]);
    }
}
