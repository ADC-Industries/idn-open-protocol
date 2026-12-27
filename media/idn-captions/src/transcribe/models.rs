//! The models installed, and which of them a request runs with.

use super::*;
use crate::whisper::known_language;
use crate::{MODEL_LIST, model_speaks};
use idn_common::speech;
use idn_voice_audio::transcribe::AUTO;

/// A model in the models folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledModel {
    /// Its name in [`MODEL_LIST`] (`base.en`, `small`…).
    pub name: String,
    /// It hears English only (`.en`).
    pub english_only: bool,
    /// Its file's size.
    pub bytes: u64,
}

/// The models of [`MODEL_LIST`] whose files are in `dir` (`ggml-NAME.bin`), in that list's
/// order. A file is checked against its pinned hash only when a job first loads it.
pub fn installed_models(dir: &Path) -> Vec<InstalledModel> {
    MODEL_LIST
        .iter()
        .filter_map(|(name, _, _)| {
            let m = std::fs::metadata(dir.join(model_file(name)?)).ok()?;
            m.is_file().then(|| InstalledModel {
                name: (*name).to_owned(),
                english_only: name.ends_with(".en"),
                bytes: m.len(),
            })
        })
        .collect()
}

/// The model taken when a request names none and the configuration has no default (or
/// its default isn't installed or doesn't hear the language): the first installed of
/// these. A transcript is background work, so a model that is accurate but still fits a
/// CPU (`small`) comes before the faster ones; the large ones only when nothing else is
/// there, as on a CPU they take several times the sound's length.
const ENGLISH_ORDER: [&str; 9] = [
    "small.en",
    "base.en",
    "medium.en",
    "small",
    "base",
    "medium",
    "large-v3-turbo",
    "tiny.en",
    "tiny",
];
const OTHER_ORDER: [&str; 5] = ["small", "base", "medium", "large-v3-turbo", "tiny"];

/// [`Transcriber::resolve`] over the models `installed` (in `dir`), `default` the
/// configuration's.
pub(super) fn resolve_in(
    installed: &[InstalledModel],
    default: Option<&str>,
    dir: &Path,
    language: &str,
    model: Option<&str>,
) -> Result<(String, String), String> {
    let lang = language.trim().to_ascii_lowercase();
    if lang.is_empty() {
        return Err("language: a code (en, es, …) or auto".to_owned());
    }
    if lang != AUTO && !known_language(&lang) {
        return Err(format!(
            "language {lang:?}: not one whisper knows (en, es, … or auto)"
        ));
    }
    let listed = || {
        installed
            .iter()
            .map(|m| {
                if m.english_only {
                    format!("{} (English only)", m.name)
                } else {
                    m.name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    if installed.is_empty() {
        return Err(format!(
            "no whisper model is installed (none in {}: ggml-NAME.bin, NAME one of {})",
            dir.display(),
            speech::names()
        ));
    }
    // `auto` with an English-only model can only be English.
    let fit = |m: &InstalledModel| m.english_only.then(|| "en".to_owned());
    if let Some(name) = model.map(str::trim).filter(|m| !m.is_empty()) {
        let Some(m) = installed.iter().find(|m| m.name == name) else {
            return Err(format!(
                "model {name:?} isn't installed here; installed: {}",
                listed()
            ));
        };
        if lang != AUTO && !model_speaks(&m.name, &lang) {
            return Err(format!(
                "model {name} hears English only, not {lang:?}; installed: {}",
                listed()
            ));
        }
        let lang = if lang == AUTO {
            fit(m).unwrap_or(lang)
        } else {
            lang
        };
        return Ok((lang, m.name.clone()));
    }
    let hears = |name: &str| {
        installed
            .iter()
            .find(|m| m.name == name && (lang == AUTO || model_speaks(&m.name, &lang)))
    };
    let order: &[&str] = if lang == "en" || lang == AUTO {
        &ENGLISH_ORDER
    } else {
        &OTHER_ORDER
    };
    // (`auto` prefers a model that hears every language: an English-only one would hear
    // Spanish as English.)
    let chosen = default
        .and_then(hears)
        .or_else(|| {
            (lang == AUTO)
                .then(|| OTHER_ORDER.iter().find_map(|n| hears(n)))
                .flatten()
        })
        .or_else(|| order.iter().find_map(|n| hears(n)));
    match chosen {
        Some(m) => {
            let lang = if lang == AUTO {
                fit(m).unwrap_or(lang)
            } else {
                lang
            };
            Ok((lang, m.name.clone()))
        }
        None => Err(format!(
            "no installed model hears {lang:?} (English-only models hear only en); installed: {}",
            listed()
        )),
    }
}
