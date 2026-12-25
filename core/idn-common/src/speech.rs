//! The speech-to-text models IDN's programs offer (whisper.cpp's), one table: what a
//! picker shows, what a setting takes and what a download is checked against. And the
//! folder they are kept in ([`models_dir`]). whisper itself is in `idn-captions`; the
//! programs that only name a model don't build it.

use std::path::{Path, PathBuf};

/// A model offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeechModel {
    /// Its name; its file is `ggml-NAME.bin`. One ending `.en` hears English only (and
    /// does it a little better than the others of its size); the rest hear every language.
    pub name: &'static str,
    /// Its size in MB (about), as shown.
    pub mb: u32,
    /// What it is for.
    pub about: &'static str,
    /// Its file's exact size, and its SHA-256 (hex): a file that differs isn't taken.
    pub bytes: u64,
    pub sha256: &'static str,
}

/// The models offered, in the order they are listed. The sizes and hashes are Hugging
/// Face's own record of the files at the commit the downloads come from
/// (`idn_captions::MODELS`). New ones: `scripts/dev/model-hashes.sh`.
pub const MODELS: &[SpeechModel] = &[
    SpeechModel {
        name: "tiny.en",
        mb: 75,
        about: "English: fastest, least accurate",
        bytes: 77_704_715,
        sha256: "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f",
    },
    SpeechModel {
        name: "base.en",
        mb: 142,
        about: "English: a small machine",
        bytes: 147_964_211,
        sha256: "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
    },
    SpeechModel {
        name: "small.en",
        mb: 466,
        about: "English: a good CPU (8 threads or more)",
        bytes: 487_614_201,
        sha256: "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d",
    },
    SpeechModel {
        name: "medium.en",
        mb: 1500,
        about: "English: a GPU, or a very fast CPU",
        bytes: 1_533_774_781,
        sha256: "cc37e93478338ec7700281a7ac30a10128929eb8f427dda2e865faa8f6da4356",
    },
    SpeechModel {
        name: "large-v3-turbo",
        mb: 1600,
        about: "every language: a GPU (RTX 3060 or newer), the most accurate",
        bytes: 1_624_555_275,
        sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
    },
    SpeechModel {
        name: "tiny",
        mb: 75,
        about: "every language: fastest, least accurate",
        bytes: 77_691_713,
        sha256: "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
    },
    SpeechModel {
        name: "base",
        mb: 142,
        about: "every language: a small machine",
        bytes: 147_951_465,
        sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
    },
    SpeechModel {
        name: "small",
        mb: 466,
        about: "every language: a good CPU (8 threads or more)",
        bytes: 487_601_967,
        sha256: "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
    },
    SpeechModel {
        name: "medium",
        mb: 1500,
        about: "every language: a GPU, or a very fast CPU",
        bytes: 1_533_763_059,
        sha256: "6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208",
    },
];

/// The model called `name`, if one is offered.
pub fn model(name: &str) -> Option<&'static SpeechModel> {
    MODELS.iter().find(|m| m.name == name)
}

/// The models' names, a comma and a space between: what a refusal lists.
pub fn names() -> String {
    MODELS.iter().map(|m| m.name).collect::<Vec<_>>().join(", ")
}

/// The models' folder in a program's state folder.
pub const MODELS_FOLDER: &str = "models";

/// Where the models are (`ggml-NAME.bin`) for a program whose state folder is `state`,
/// unless it is told another folder.
pub fn models_dir(state: &Path) -> PathBuf {
    state.join(MODELS_FOLDER)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each model once, with a hash that is one, and the size shown near its file's.
    #[test]
    fn the_table_holds_together() {
        for m in MODELS {
            assert_eq!(MODELS.iter().filter(|o| o.name == m.name).count(), 1);
            assert_eq!(model(m.name), Some(m));
            assert_eq!(crate::hex::unhex(m.sha256).map(|h| h.len()), Some(32));
            let mib = m.bytes as f64 / (1024.0 * 1024.0);
            let near = (f64::from(m.mb) - mib).abs() / mib;
            assert!(
                near < 0.05,
                "{}: {} MB shown, {mib:.0} in all",
                m.name,
                m.mb
            );
            assert_eq!(m.name.ends_with(".en"), m.about.starts_with("English"));
        }
        assert!(model("auto").is_none());
        assert_eq!(
            names(),
            "tiny.en, base.en, small.en, medium.en, large-v3-turbo, tiny, base, small, medium"
        );
        assert_eq!(
            models_dir(Path::new("/state")),
            Path::new("/state").join("models")
        );
    }
}
