//! The models offered, where they come from and how they are checked, and the
//! automatic choice of one ("auto"), measured on this machine.

use crate::{Engine, EngineConfig, Gpu, choose_device};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Where the models come from: whisper.cpp's own, on Hugging Face, at a fixed commit
/// (its last, 2024-10-29) so the files can't change under us; each is checked against
/// [`MODEL_PINS`] too (bug round E, E4-11). New pins: `scripts/dev/model-hashes.sh`.
pub const MODELS: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/";
/// Each model's exact size and SHA-256 (Hugging Face's own record of the file at that
/// commit, looked up 2026-11-10).
pub const MODEL_PINS: [(&str, u64, &str); 9] = [
    (
        "tiny.en",
        77_704_715,
        "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f",
    ),
    (
        "base.en",
        147_964_211,
        "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
    ),
    (
        "small.en",
        487_614_201,
        "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d",
    ),
    (
        "medium.en",
        1_533_774_781,
        "cc37e93478338ec7700281a7ac30a10128929eb8f427dda2e865faa8f6da4356",
    ),
    (
        "large-v3-turbo",
        1_624_555_275,
        "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
    ),
    // Every language (Spanish or Korean services on a CPU-only box had
    // nothing that kept up), at the same commit.
    (
        "tiny",
        77_691_713,
        "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
    ),
    (
        "base",
        147_951_465,
        "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
    ),
    (
        "small",
        487_601_967,
        "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
    ),
    (
        "medium",
        1_533_763_059,
        "6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208",
    ),
];
/// The models offered: name, size in MB (about), what it is for. Those ending `.en` hear
/// English only (and do it a little better than the others of their size); the rest hear
/// every language ([`model_speaks`]).
pub const MODEL_LIST: [(&str, u32, &str); 9] = [
    ("tiny.en", 75, "English: fastest, least accurate"),
    ("base.en", 142, "English: a small machine"),
    ("small.en", 466, "English: a good CPU (8 threads or more)"),
    ("medium.en", 1500, "English: a GPU, or a very fast CPU"),
    (
        "large-v3-turbo",
        1600,
        "every language: a GPU (RTX 3060 or newer), the most accurate",
    ),
    ("tiny", 75, "every language: fastest, least accurate"),
    ("base", 142, "every language: a small machine"),
    (
        "small",
        466,
        "every language: a good CPU (8 threads or more)",
    ),
    ("medium", 1500, "every language: a GPU, or a very fast CPU"),
];

/// Common languages of services, for a host's picker: whisper's code
/// ([`EngineConfig::lang`]) and the language's name in English. Whisper hears about 100;
/// any of its codes works.
pub const LANGUAGES: [(&str, &str); 24] = [
    ("en", "English"),
    ("es", "Spanish"),
    ("pt", "Portuguese"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("nl", "Dutch"),
    ("ko", "Korean"),
    ("zh", "Chinese"),
    ("ja", "Japanese"),
    ("vi", "Vietnamese"),
    ("tl", "Tagalog"),
    ("id", "Indonesian"),
    ("hi", "Hindi"),
    ("ru", "Russian"),
    ("uk", "Ukrainian"),
    ("pl", "Polish"),
    ("ro", "Romanian"),
    ("ar", "Arabic"),
    ("fa", "Persian"),
    ("sw", "Swahili"),
    ("af", "Afrikaans"),
    ("ht", "Haitian Creole"),
    ("am", "Amharic"),
];

/// Whether model `name` hears language `lang` (whisper's code): an English-only model
/// (`.en`) hears only `en`; the others every language.
pub fn model_speaks(name: &str, lang: &str) -> bool {
    !name.ends_with(".en") || lang.trim().eq_ignore_ascii_case("en")
}

/// The models "auto" tries, largest first: from large-v3-turbo on a card of its own with
/// 4 GB or more, from small(.en) on another GPU or a CPU of 8 threads or more, else from
/// base(.en); down to tiny(.en). The `.en` ones for English, the others for any other
/// language.
fn auto_candidates(gpu: Option<&Gpu>, lang: &str) -> &'static [&'static str] {
    const ENGLISH: [&str; 4] = ["large-v3-turbo", "small.en", "base.en", "tiny.en"];
    const ANY: [&str; 4] = ["large-v3-turbo", "small", "base", "tiny"];
    let order: &'static [&'static str] = if model_speaks("x.en", lang) {
        &ENGLISH
    } else {
        &ANY
    };
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    match gpu {
        Some(g) if g.discrete && g.memory_mb >= 4000 => order,
        Some(_) => &order[1..],
        None if threads >= 8 => &order[1..],
        None => &order[2..],
    }
}

/// The longest one pass of whisper may take for a model to keep up: a pass runs for each
/// step while a line is said, so drafts come about this often.
pub const KEEPS_UP: Duration = Duration::from_millis(2500);

/// The model "auto" means on this machine, measured on it: the largest of
/// [`auto_candidates`] whose pass takes [`KEEPS_UP`] or less on the device `cfg` gives
/// ([`EngineConfig::gpu_device`]: by default a card of its own, else the CPU), downloaded
/// into `dir` as tried. Kept in `dir/auto.txt` (English)
/// or `dir/auto-multilingual.txt` (other languages) with the device's name, so it is
/// measured once per device (deleting the file measures again); `log` hears what happens.
/// Measured where whisper will run: in the worker at its priority (the device asked of
/// it), under the machine's load at the time, so a busy machine chooses a smaller model.
pub fn auto_choose(
    dir: &Path,
    cfg: &EngineConfig,
    log: &mut dyn FnMut(&str),
) -> Result<String, String> {
    auto_choose_with(dir, cfg, log, &mut |_, _, _| {})
}

/// [`auto_choose`], telling each model's download as numbers too: `progress` gets the
/// model's name, the bytes so far and its size (when known), as [`ensure_model`]'s
/// callback does (an integrator's ask on Beta8: only log text had it).
pub fn auto_choose_with(
    dir: &Path,
    cfg: &EngineConfig,
    log: &mut dyn FnMut(&str),
    progress: &mut dyn FnMut(&str, u64, Option<u64>),
) -> Result<String, String> {
    auto_choose_stop(dir, cfg, log, progress, &Arc::new(AtomicBool::new(false)))
}

/// [`auto_choose_with`], ended when `stop` is set: within about a second (a download or a
/// measuring pass under way included), with the error [`STOPPED`]; nothing is kept as the
/// choice, and no model file is left half-written.
pub fn auto_choose_stop(
    dir: &Path,
    cfg: &EngineConfig,
    log: &mut dyn FnMut(&str),
    progress: &mut dyn FnMut(&str, u64, Option<u64>),
    stop: &Arc<AtomicBool>,
) -> Result<String, String> {
    let (gpu, name) = choose_device(cfg)?;
    // One choice kept for English and one for the other languages (two services on one
    // box in two languages measured over each other's).
    let kept = dir.join(if model_speaks("x.en", &cfg.lang) {
        "auto.txt"
    } else {
        "auto-multilingual.txt"
    });
    if let Ok(t) = std::fs::read_to_string(&kept) {
        let field = |k: &str| {
            t.lines()
                .find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_owned()))
        };
        if field("device ").as_deref() == Some(name.as_str())
            && let Some(m) = field("model ")
            // (One for its kind of language: an English choice for English, else a
            // multilingual one; Spanish's `small` was kept when switched to English; bug
            // run 2026-11-25.)
            && auto_candidates(gpu.as_ref(), &cfg.lang).contains(&m.as_str())
            && model_file(&m).is_some_and(|f| dir.join(f).exists())
        {
            return Ok(m);
        }
    }
    let candidates = auto_candidates(gpu.as_ref(), &cfg.lang);
    let (mut chosen, mut failed) = (None, String::from("no model to try"));
    for (i, model) in candidates.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        log(&format!("measuring {model} on {name}"));
        let mut tenth = 0;
        // One that won't download or load (too little GPU memory): the next one down.
        let pass = ensure_model_stop(
            dir,
            model,
            &mut |n, total| {
                progress(model, n, total);
                if let Some(t) = total.filter(|t| *t > 0)
                    && n * 10 / t != tenth
                {
                    tenth = n * 10 / t;
                    log(&format!("downloading the {model} model: {}%", tenth * 10));
                }
            },
            stop,
        )
        .and_then(|path| Engine::new(&path, cfg.clone()))
        // (Loading a model takes a moment: a stop meanwhile ends it here.)
        .and_then(|e| {
            if stop.load(Ordering::Relaxed) {
                Err(STOPPED.to_owned())
            } else {
                Ok(e)
            }
        })
        .and_then(|mut e| e.measure_stop(stop));
        let pass = match pass {
            Ok(p) => p,
            // (Stopped: no next model, and nothing kept as the choice.)
            Err(e) if e == STOPPED => return Err(e),
            Err(e) => {
                log(&format!("{model}: {e}"));
                failed = e;
                continue;
            }
        };
        log(&format!(
            "{model} on {name}: {} ms a pass",
            pass.as_millis()
        ));
        if pass <= KEEPS_UP || i + 1 == candidates.len() {
            chosen = Some((*model, pass));
            break;
        }
    }
    let (model, pass) = chosen.ok_or(failed)?;
    let _ = idn_common::fsutil::write(
        &kept,
        format!(
            "device {name}\nmodel {model}\npass_ms {}\n",
            pass.as_millis()
        ),
    );
    Ok(model.to_owned())
}

/// A model's file name.
pub fn model_file(name: &str) -> Option<String> {
    MODEL_LIST
        .iter()
        .any(|(n, _, _)| *n == name)
        .then(|| format!("ggml-{name}.bin"))
}

/// Model `name` in `dir`, downloaded first if it isn't there (`progress`: bytes, size).
pub fn ensure_model(
    dir: &Path,
    name: &str,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<PathBuf, String> {
    ensure_model_stop(dir, name, progress, &Arc::new(AtomicBool::new(false)))
}

/// What a call ended by its stop flag returns as its error ([`ensure_model_stop`],
/// [`auto_choose_stop`]).
pub const STOPPED: &str = "stopped";

/// [`ensure_model`], ended when `stop` is set (an integrator's ask on v0.3.4-Beta10: the operator
/// switched captions off or chose another model): within about a second, with the error
/// [`STOPPED`]. A download is written to a part file of its own and renamed only whole and
/// checked, so nothing is left under the model's name; a later call starts it again. Two
/// calls for the same model in the same folder at once are safe: each downloads to its own
/// part file, and the second rename puts the same checked file in place.
pub fn ensure_model_stop(
    dir: &Path,
    name: &str,
    progress: &mut dyn FnMut(u64, Option<u64>),
    stop: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let file = model_file(name).ok_or(format!(
        "model {name:?}: one of {}",
        MODEL_LIST.map(|m| m.0).join(", ")
    ))?;
    let pin = model_pin(name).ok_or(format!("model {name:?}: no pinned hash"))?;
    let path = dir.join(&file);
    if path.exists() {
        match already_checked(&path, pin, stop) {
            Ok(true) => return Ok(path),
            Ok(false) => {
                // Not the pinned file (an older or changed download): set aside, said, and
                // downloaded again. Only the latest kept (a model can be 1.6 GB).
                if let Ok(rd) = std::fs::read_dir(dir) {
                    let old = format!("{file}.bad-");
                    for e in rd.flatten() {
                        if e.file_name().to_string_lossy().starts_with(&old) {
                            let _ = std::fs::remove_file(e.path());
                        }
                    }
                }
                let bad = path.with_extension(format!("bin.bad-{}", idn_common::epoch::secs()));
                let _ = std::fs::rename(&path, &bad);
                idn_open_protocol::log::log(&format!(
                    "idn-captions: {file} isn't the pinned model (size or SHA-256): set aside as {}; downloading it again",
                    bad.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Err(STOPPED.into()),
            Err(e) => return Err(format!("checking {file}: {e}")),
        }
    }
    idn_web::httpc::download_stoppable(
        &format!("{MODELS}{file}"),
        &path,
        Duration::from_secs(60),
        Some(pin),
        progress,
        Some(stop),
    )
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::Interrupted {
            STOPPED.to_owned()
        } else {
            format!("downloading {file}: {e}")
        }
    })?;
    let _ = mark_checked(&path, pin);
    Ok(path)
}

/// Model `name`'s pinned size and SHA-256.
pub fn model_pin(name: &str) -> Option<idn_web::httpc::Expected> {
    let (_, size, hex) = MODEL_PINS.iter().find(|(n, _, _)| *n == name)?;
    let sha256: [u8; 32] = idn_common::hex::unhex(hex)?.try_into().ok()?;
    Some(idn_web::httpc::Expected {
        size: *size,
        sha256,
    })
}

/// The marker beside a model checked against its pin: `MODEL.ok`.
fn marker(path: &Path) -> PathBuf {
    path.with_extension("bin.ok")
}

/// What the marker holds: the file's size and modified time, and the pin it matched.
fn marker_text(path: &Path, pin: idn_web::httpc::Expected) -> std::io::Result<String> {
    let m = std::fs::metadata(path)?;
    let mtime = m
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let hex = idn_common::hex::hex(&pin.sha256);
    Ok(format!("{} {mtime} {hex}\n", m.len()))
}

fn mark_checked(path: &Path, pin: idn_web::httpc::Expected) -> std::io::Result<()> {
    std::fs::write(marker(path), marker_text(path, pin)?)
}

/// Whether the model at `path` is the pinned file. Hashed once (a 1.6 GB model takes a
/// few seconds); after that a marker with its size and time stands for the check, until
/// the file or the pin changes.
fn already_checked(
    path: &Path,
    pin: idn_web::httpc::Expected,
    stop: &AtomicBool,
) -> std::io::Result<bool> {
    use sha2::Digest;
    use std::io::Read;
    if std::fs::metadata(path)?.len() != pin.size {
        return Ok(false);
    }
    let want = marker_text(path, pin)?;
    if std::fs::read_to_string(marker(path)).is_ok_and(|t| t == want) {
        return Ok(true);
    }
    let mut f = std::fs::File::open(path)?;
    let mut hash = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        // (A stop looked at each megabyte: hashing a 1.5 GB model held it up.)
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                STOPPED,
            ));
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let sum: [u8; 32] = hash.finalize().into();
    if sum != pin.sha256 {
        return Ok(false);
    }
    let _ = std::fs::write(marker(path), want);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each language gets models that hear it: English the `.en` ones,
    /// others the multilingual ones; the languages listed are whisper's codes, once each.
    #[test]
    fn models_for_each_language() {
        assert!(model_speaks("small.en", "en") && model_speaks("small.en", " EN "));
        assert!(!model_speaks("small.en", "es") && model_speaks("small", "es"));
        assert!(model_speaks("large-v3-turbo", "ko"));
        for lang in ["en", "es", "ko"] {
            for gpu in [
                None,
                Some(Gpu {
                    index: 0,
                    name: "card".into(),
                    discrete: true,
                    memory_mb: 8000,
                }),
            ] {
                let c = auto_candidates(gpu.as_ref(), lang);
                assert!(!c.is_empty());
                assert!(c.iter().all(|m| model_speaks(m, lang)), "{lang}: {c:?}");
                assert!(c.iter().all(|m| MODEL_LIST.iter().any(|(n, _, _)| n == m)));
            }
        }
        let mut codes: Vec<&str> = LANGUAGES.iter().map(|l| l.0).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), LANGUAGES.len());
        assert!(codes.iter().all(|c| c.len() == 2));
    }

    /// Every offered model has a pin; a model on disk is taken only when it is the pinned
    /// file, checked once (bug round E, E4-11).
    #[test]
    fn models_on_disk_are_taken_only_when_they_match_their_pin() {
        for (name, _, _) in MODEL_LIST {
            let p = model_pin(name).unwrap_or_else(|| panic!("{name}: no pin"));
            assert!(p.size > 1_000_000);
        }
        assert!(MODELS.contains("/resolve/") && !MODELS.contains("/main/"));
        let dir = idn_common::testing::TempDir::new("captions-pin");
        let path = dir.join("ggml-test.bin");
        let body = vec![7u8; 4096];
        std::fs::write(&path, &body).unwrap();
        let pin = idn_web::httpc::Expected {
            size: body.len() as u64,
            sha256: idn_open_protocol::hash::sha256(&body),
        };
        // The right file: taken, and marked.
        assert!(already_checked(&path, pin, &AtomicBool::new(false)).unwrap());
        assert!(marker(&path).exists());
        assert!(already_checked(&path, pin, &AtomicBool::new(false)).unwrap());
        // Changed in place (same size; its time moves on): hashed again and refused.
        let mut changed = body.clone();
        changed[100] = 8;
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, &changed).unwrap();
        assert!(!already_checked(&path, pin, &AtomicBool::new(false)).unwrap());
        // Another size: refused without hashing.
        std::fs::write(&path, b"short").unwrap();
        assert!(!already_checked(&path, pin, &AtomicBool::new(false)).unwrap());
    }
}
