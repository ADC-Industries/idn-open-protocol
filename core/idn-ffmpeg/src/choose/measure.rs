//! A codec's GPU encoders measured against each other, where several work: a few test
//! pictures at the output's size through each, in the background, once for a machine and
//! its driver, and remembered (`gpu-encoders.txt` in the state folder). From the next
//! encoder on, the first that keeps up is taken. The pictures' quality isn't compared.

use super::*;
use crate::encode::{open_ff_encoder, sixteen};
use idn_open_protocol::shq::Plane16;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How a codec's GPU encoders are measured against each other, where several work
/// ([`Ffmpeg::set_encoder_trial`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncoderTrial {
    /// Test pictures given to each.
    pub pictures: u32,
    /// An encoder keeps up when it encodes this many times the output's frame rate.
    pub keep_up: f64,
    /// How long after an encoder was opened its alternatives are tried: not while the
    /// program is still starting.
    pub after: Duration,
    /// The longest one encoder is tried.
    pub most: Duration,
}

impl Default for EncoderTrial {
    /// 60 pictures, one and a half times the frame rate, after 30 seconds, 10 seconds each
    /// at most.
    fn default() -> Self {
        EncoderTrial {
            pictures: 60,
            keep_up: 1.5,
            after: Duration::from_secs(30),
            most: Duration::from_secs(10),
        }
    }
}

impl EncoderTrial {
    /// The usual trial, unless it is switched off (`IDN_ENCODER_TRIAL=0`) or a person chose
    /// the encoder (`IDN_GPU_ENCODER`).
    pub(super) fn from_env() -> Option<Self> {
        let off = idn_common::switches::off("IDN_ENCODER_TRIAL") || backend_set().is_some();
        (!off).then(Self::default)
    }
}

/// The file with what was measured, in the state folder: `v1 CODEC WxH BITSbit ENCODER GPU
/// AND DRIVER RATE` a line, the rate in pictures a second.
const FILE: &str = "gpu-encoders.txt";

/// The most lines it keeps: past them the other drivers' go (each driver, FFmpeg version and
/// picture size has its own).
const MOST_LINES: usize = 500;

/// What was measured, as this process knows it (read once).
static KNOWN: Mutex<Option<BTreeMap<String, f64>>> = Mutex::new(None);

/// What `b` encoding for `cfg` on `driver` is remembered by.
fn key(cfg: &EncoderConfig, b: Backend, driver: &str) -> String {
    let bits = match cfg.depth {
        Depth::Eight => 8,
        Depth::Sixteen => 10,
    };
    let (codec, w, h) = (cfg.codec.name(), cfg.width, cfg.height);
    format!("v1 {codec} {w}x{h} {bits}bit {} {driver}", b.key())
}

/// The pictures a second measured for `key`, if any.
fn known(key: &str) -> Option<f64> {
    let mut k = KNOWN.lock_ok();
    k.get_or_insert_with(read).get(key).copied()
}

/// What the file has.
fn read() -> BTreeMap<String, f64> {
    let path = idn_common::paths::state_dir_or_temp().join(FILE);
    parse(&std::fs::read_to_string(path).unwrap_or_default())
}

/// What the file's `text` has; a line that isn't one of its own is left out.
fn parse(text: &str) -> BTreeMap<String, f64> {
    text.lines()
        .filter_map(|l| {
            let (key, rate) = l.trim().rsplit_once(' ')?;
            let rate: f64 = rate.parse().ok()?;
            (key.starts_with("v1 ") && rate.is_finite() && rate >= 0.0)
                .then(|| (key.to_owned(), rate))
        })
        .collect()
}

/// The file's text for `rates`.
fn text(rates: &BTreeMap<String, f64>) -> String {
    rates.iter().map(|(k, r)| format!("{k} {r:.1}\n")).collect()
}

/// `new` (measured on `driver`) put into `rates`; past `most` lines the other drivers' are
/// let go, then all but the new ones.
fn put_in(rates: &mut BTreeMap<String, f64>, new: &[(String, f64)], driver: &str, most: usize) {
    rates.extend(new.iter().cloned());
    if rates.len() > most {
        let ours = format!(" {driver}");
        rates.retain(|k, _| k.ends_with(&ours));
    }
    if rates.len() > most {
        rates.retain(|k, _| new.iter().any(|n| n.0 == *k));
    }
}

/// Keeps what was measured, here and in the file (called on the trial's own thread: a busy
/// disk takes seconds).
fn remember(new: &[(String, f64)], driver: &str) {
    put_in(
        KNOWN.lock_ok().get_or_insert_with(read),
        new,
        driver,
        MOST_LINES,
    );
    // (What other programs wrote meanwhile stays.)
    let mut rates = read();
    put_in(&mut rates, new, driver, MOST_LINES);
    let path = idn_common::paths::state_dir_or_temp().join(FILE);
    if let Err(e) = idn_common::fsutil::write_atomic(&path, text(&rates).as_bytes()) {
        // (Measured again by the next program: nothing is lost but that.)
        idn_open_protocol::log::log(&format!("encoders measured, but not remembered: {e}"));
    }
}

/// `all` (in the usual order) for an output that needs `need` pictures a second, by what each
/// was measured to give (`rate`): those that keep up, in the usual order; then those not
/// measured; then those that don't keep up, the fastest first.
fn by_rate(all: Vec<Backend>, rate: impl Fn(Backend) -> Option<f64>, need: f64) -> Vec<Backend> {
    let (mut order, mut unknown, mut slow) = (Vec::new(), Vec::new(), Vec::new());
    for b in all {
        match rate(b) {
            Some(r) if r >= need => order.push(b),
            Some(r) => slow.push((b, r)),
            None => unknown.push(b),
        }
    }
    slow.sort_by(|a: &(Backend, f64), b| b.1.total_cmp(&a.1));
    order.extend(unknown);
    order.extend(slow.into_iter().map(|s| s.0));
    order
}

/// The pictures a second an encoder for `cfg` must give to keep up.
fn needed(cfg: &EncoderConfig, t: &EncoderTrial) -> f64 {
    t.keep_up * f64::from(cfg.frame_rate.0) / f64::from(cfg.frame_rate.1.max(1))
}

/// `all`, the encoders that work for `cfg`, in the order to try them.
pub(super) fn order(ff: &Ffmpeg, cfg: &EncoderConfig, all: Vec<Backend>) -> Vec<Backend> {
    let (Some(t), Some(driver)) = (&ff.trial, &ff.driver) else {
        return all;
    };
    if all.len() < 2 {
        return all;
    }
    by_rate(all, |b| known(&key(cfg, b, driver)), needed(cfg, t))
}

/// Measures the encoders that work for `cfg` in the background, where there are several and
/// one isn't measured yet: once in this process for a codec, size and depth, and one such
/// trial at a time (another's turn comes when its encoder is opened again).
pub(super) fn later(ff: &Ffmpeg, cfg: &EncoderConfig) {
    /// A codec, a size and a depth tried here already.
    type Tried = (Codec, (usize, usize), Depth);
    static TRIED: Mutex<Vec<Tried>> = Mutex::new(Vec::new());
    static BUSY: AtomicBool = AtomicBool::new(false);
    let (Some(t), Some(driver)) = (ff.trial, ff.driver.clone()) else {
        return;
    };
    let all = ff.works_on_gpu(cfg.codec, cfg.depth);
    if all.len() < 2 || all.iter().all(|&b| known(&key(cfg, b, &driver)).is_some()) {
        return;
    }
    let what = (cfg.codec, (cfg.width, cfg.height), cfg.depth);
    {
        let mut tried = TRIED.lock_ok();
        if tried.contains(&what) || BUSY.swap(true, Ordering::Relaxed) {
            return;
        }
        tried.push(what);
    }
    let own = ff.with_decoder(ff.decode.unwrap_or_default());
    let cfg = cfg.clone();
    let started = std::thread::Builder::new()
        .name("idn-encoder-trial".into())
        .spawn(move || {
            idn_common::rt::background_this_thread();
            std::thread::sleep(t.after);
            measure(&own, &cfg, &t, &driver);
            BUSY.store(false, Ordering::Relaxed);
        });
    if let Err(e) = started {
        BUSY.store(false, Ordering::Relaxed);
        idn_open_protocol::log::log(&format!("encoders not measured: {e}"));
    }
}

/// Each encoder that works for `cfg` and isn't measured yet tried, and the result remembered
/// and logged. One that fails is said, not remembered (another program may have had the
/// GPU's last session).
fn measure(ff: &Ffmpeg, cfg: &EncoderConfig, t: &EncoderTrial, driver: &str) {
    let pictures: Vec<Vec<Plane>> = (0..3).map(|k| pattern(cfg.width, cfg.height, k)).collect();
    let mut new = Vec::new();
    let mut said = Vec::new();
    for b in ff.works_on_gpu(cfg.codec, cfg.depth) {
        let k = key(cfg, b, driver);
        let rate = match known(&k) {
            Some(r) => Ok(r),
            None => try_one(ff, b, cfg, t, &pictures).inspect(|&r| new.push((k, r))),
        };
        said.push(match rate {
            Ok(r) => format!("{} {r:.0} pictures/s", b.label()),
            Err(e) => format!("{} failed ({e})", b.label()),
        });
    }
    if new.is_empty() {
        return;
    }
    remember(&new, driver);
    let first = ff.gpu_encoders(cfg).first().map_or("none", |b| b.label());
    idn_open_protocol::log::log(&format!(
        "encoders measured: {} {}x{}{}: {}; {:.0} are needed: {first} from the next one opened on",
        cfg.codec.name(),
        cfg.width,
        cfg.height,
        if cfg.depth == Depth::Sixteen {
            " in 10 bits"
        } else {
            ""
        },
        said.join(", "),
        needed(cfg, t)
    ));
}

/// The pictures a second `b` encodes for `cfg`: `pictures` in turn from this memory, one
/// first that isn't counted (the encoder starting), those still inside it at the end waited
/// for.
fn try_one(
    ff: &Ffmpeg,
    b: Backend,
    cfg: &EncoderConfig,
    t: &EncoderTrial,
    pictures: &[Vec<Plane>],
) -> io::Result<f64> {
    let deep: Vec<Vec<Plane16>> = match cfg.depth {
        Depth::Eight => Vec::new(),
        Depth::Sixteen => pictures
            .iter()
            .map(|p| p.iter().map(sixteen).collect())
            .collect(),
    };
    let mut e = open_ff_encoder(&ff.lend_device(b), b, cfg, false)?;
    let mut put = |i: usize| -> io::Result<usize> {
        let (pts, key) = (i as i64, i == 0);
        let out = match cfg.depth {
            Depth::Eight => e.encode(&pictures[i % pictures.len()], Fourcc::Shq2, pts, key)?,
            Depth::Sixteen => e.encode16(&deep[i % deep.len()], pts, key)?,
        };
        Ok(out.len())
    };
    let mut units = put(0)?;
    let start = Instant::now();
    let mut n = 0;
    while n < t.pictures.max(1) && (n == 0 || start.elapsed() < t.most) {
        n += 1;
        units += put(n as usize)?;
    }
    units += e.finish().map_or(0, |out| out.len());
    if units == 0 {
        return Err(io::Error::other("no video came out"));
    }
    Ok(f64::from(n) / start.elapsed().as_secs_f64().max(1e-6))
}

/// Test picture `k`, 4:2:0: slopes with some grain, moved a little from one to the next, so
/// that the encoder has work to do.
fn pattern(w: usize, h: usize, k: usize) -> Vec<Plane> {
    let plane = |w: usize, h: usize, seed: usize| Plane {
        width: w,
        height: h,
        data: (0..h)
            .flat_map(|y| {
                (0..w).map(move |x| {
                    let slope = (x + 5 * k) / 4 + y / 3 + seed;
                    let grain = (x * 7 + y * 13 + k * 29) % 11;
                    (32 + (slope + grain) % 180) as u8
                })
            })
            .collect(),
    };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    vec![plane(w, h, 0), plane(cw, ch, 40), plane(cw, ch, 90)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use Backend::*;

    /// The first in the usual order that keeps up, the unmeasured after those, the ones that
    /// don't keep up last, the fastest of them first; nothing measured: the usual order.
    #[test]
    fn the_first_that_keeps_up() {
        let all = [Vaapi, NvencCuda, Vulkan];
        for (rates, want) in [
            ([None, None, None], [Vaapi, NvencCuda, Vulkan]),
            (
                [Some(90.0), Some(400.0), Some(95.0)],
                [Vaapi, NvencCuda, Vulkan],
            ),
            (
                [Some(89.0), Some(400.0), Some(95.0)],
                [NvencCuda, Vulkan, Vaapi],
            ),
            ([Some(40.0), None, Some(95.0)], [Vulkan, NvencCuda, Vaapi]),
            (
                [Some(40.0), Some(20.0), Some(60.0)],
                [Vulkan, Vaapi, NvencCuda],
            ),
            ([Some(40.0), None, None], [NvencCuda, Vulkan, Vaapi]),
        ] {
            let rate = |b: Backend| all.iter().position(|&a| a == b).and_then(|i| rates[i]);
            assert_eq!(by_rate(all.to_vec(), rate, 90.0), want, "{rates:?}");
        }
    }

    fn config(depth: Depth) -> EncoderConfig {
        EncoderConfig {
            depth,
            frame_rate: (60000, 1001),
            ..test_config(Codec::Hevc)
        }
    }

    /// What is written is read again, a driver's name with spaces too; other lines are left
    /// out. A codec, a size, a depth, an encoder and a driver each have their own.
    #[test]
    fn the_file_is_read_as_written() {
        let driver = "Some GPU 680 radv Mesa 25.1 ffmpeg 62";
        let eight = key(&config(Depth::Eight), Vaapi, driver);
        assert_eq!(eight, format!("v1 hevc 256x144 8bit vaapi {driver}"));
        let mut rates = BTreeMap::new();
        for (i, k) in [
            eight.clone(),
            key(&config(Depth::Sixteen), Vaapi, driver),
            key(&config(Depth::Eight), Vulkan, driver),
            key(&config(Depth::Eight), Vaapi, "another"),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(rates.insert(k, 100.5 + i as f64), None);
        }
        assert_eq!(parse(&text(&rates)), rates);
        let mixed = format!("{eight} 61.0\nnonsense\nv0 x 5\nv1 y fast\nv1 z NaN\n\n");
        assert_eq!(parse(&mixed), BTreeMap::from([(eight, 61.0)]));
    }

    /// The file stays short: the other drivers' lines go first, and what was just measured
    /// always stays.
    #[test]
    fn the_file_stays_short() {
        let old: BTreeMap<String, f64> = (0..4)
            .map(|i| (format!("v1 hevc {i}x1 8bit vaapi before"), 1.0))
            .chain((0..3).map(|i| (format!("v1 hevc {i}x1 8bit vaapi now"), 2.0)))
            .collect();
        let new = [("v1 av1 9x9 8bit vaapi now".to_owned(), 3.0)];
        for (most, left) in [(8, 8), (7, 4), (4, 4), (3, 1)] {
            let mut rates = old.clone();
            put_in(&mut rates, &new, "now", most);
            assert_eq!(rates.len(), left, "at most {most}");
            assert_eq!(rates.get(&new[0].0), Some(&3.0));
        }
    }

    /// One and a half times the frame rate by default; a machine whose GPU and driver aren't
    /// known, or with the trial off, keeps the usual order.
    #[test]
    fn what_keeps_up() {
        let t = EncoderTrial::default();
        assert!((needed(&config(Depth::Eight), &t) - 89.91).abs() < 0.01);
        let mut ff = Ffmpeg::probe_decoders(true, || {});
        ff.trial = Some(t);
        assert!(ff.driver.is_none());
        let all = vec![Vaapi, Vulkan];
        assert_eq!(order(&ff, &config(Depth::Eight), all.clone()), all);
    }

    /// An encoder here measured: a rate, from pictures of its own depth.
    #[test]
    fn an_encoder_is_measured() {
        let ff = Ffmpeg::probe();
        let t = EncoderTrial {
            pictures: 5,
            ..Default::default()
        };
        let try_it = |c: Codec, b: Backend, depth: Depth| {
            let cfg = EncoderConfig {
                depth,
                ..test_config(c)
            };
            let pictures: Vec<Vec<Plane>> =
                (0..3).map(|k| pattern(cfg.width, cfg.height, k)).collect();
            let rate = try_one(&ff, b, &cfg, &t, &pictures).unwrap();
            assert!(rate > 0.0, "{c:?} {b:?} {depth:?}");
        };
        let eight = ff.encoders.first().or(ff.cpu_encoders.first());
        if let Some(&(c, b)) = eight {
            try_it(c, b, Depth::Eight);
        }
        if let Some(&(c, b)) = ff.ten.first() {
            try_it(c, b, Depth::Sixteen);
        }
        if eight.is_none() {
            idn_common::testing::skip("ffmpeg", "no video encoder here");
        }
    }
}
