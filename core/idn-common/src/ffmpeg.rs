//! FFmpeg's programs (`ffmpeg`, `ffprobe`): where they are found, and the one answer when
//! one is missing. Every feature that runs them (the library's previews, thumbnails and
//! facts, the desk's exports, the downloads) looks for them here, so each says the same
//! thing in the same words ([`Missing`]) and its state carries the same code
//! ([`NOT_FOUND`], [`with_code`]).

use crate::paths;
use serde_json::{Value, json};
use std::path::PathBuf;

/// The code of a missing FFmpeg program, beside the text in answers and states.
pub const NOT_FOUND: &str = "ffmpeg_not_found";

/// What follows the program's name in [`Missing`]'s text: what [`code_of`] knows it by.
const SAID: &str = "not found: looked for in IDN's programs folder";

/// One of FFmpeg's programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    Ffmpeg,
    Ffprobe,
}

impl Program {
    /// Its name, without `.exe`.
    pub fn name(self) -> &'static str {
        match self {
            Program::Ffmpeg => "ffmpeg",
            Program::Ffprobe => "ffprobe",
        }
    }

    /// Where it is: IDN's programs folder ([`paths::programs_dir`]), else the `PATH`.
    pub fn find(self) -> Result<PathBuf, Missing> {
        paths::find_program(self.name(), true).ok_or_else(|| self.missing())
    }

    /// That it is missing, as looked for now.
    pub fn missing(self) -> Missing {
        Missing {
            program: self,
            folder: paths::programs_dir(),
        }
    }

    /// Why starting it failed with `e`: [`Missing`]'s text when the file wasn't there (it
    /// went after it was found, or a path given by hand is wrong).
    pub fn not_started(self, e: &std::io::Error) -> String {
        if e.kind() == std::io::ErrorKind::NotFound {
            self.missing().to_string()
        } else {
            format!("{}: {e}", self.name())
        }
    }
}

/// One of FFmpeg's programs is in neither IDN's programs folder nor on the `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    pub program: Program,
    /// IDN's programs folder, looked in first.
    pub folder: Option<PathBuf>,
}

impl Missing {
    /// Its code for a program to act on: [`NOT_FOUND`].
    pub fn code(&self) -> &'static str {
        NOT_FOUND
    }
}

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {SAID}", self.program.name())?;
        if let Some(d) = &self.folder {
            write!(f, " ({})", d.display())?;
        }
        write!(f, " and on the PATH")
    }
}

impl std::error::Error for Missing {}

impl From<Missing> for String {
    fn from(m: Missing) -> String {
        m.to_string()
    }
}

/// The code of the error text `said`: [`NOT_FOUND`] when it is, or carries, a
/// [`Missing`]'s; `None` for any other.
pub fn code_of(said: &str) -> Option<&'static str> {
    said.contains(SAID).then_some(NOT_FOUND)
}

/// `v`, an answer or a state whose `error` is a text, with that error's `code` beside it
/// when it has one ([`code_of`]).
pub fn with_code(mut v: Value) -> Value {
    if let Some(c) = v["error"].as_str().and_then(code_of) {
        v["code"] = json!(c);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A missing program is named with where it was looked for, and known by its text
    /// wherever that went; other errors have no code.
    #[test]
    fn a_missing_program_is_named_and_has_a_code() {
        let m = Missing {
            program: Program::Ffprobe,
            folder: Some("/opt/idn/bin".into()),
        };
        let said = m.to_string();
        assert_eq!(
            said,
            "ffprobe not found: looked for in IDN's programs folder (/opt/idn/bin) and on the PATH"
        );
        assert_eq!(m.code(), NOT_FOUND);
        assert_eq!(code_of(&format!("Sunday.mp3: {said}")), Some(NOT_FOUND));
        assert_eq!(
            code_of("ffmpeg failed (exit status: 1): no such codec"),
            None
        );
        let v = with_code(json!({"ok": false, "error": said}));
        assert_eq!(v["code"], NOT_FOUND);
        let v = with_code(json!({"ok": false, "error": "cancelled"}));
        assert!(v.get("code").is_none(), "{v}");
        assert_eq!(with_code(json!({"ok": true})), json!({"ok": true}));
    }

    /// A program that couldn't be started: missing only when its file wasn't there.
    #[test]
    fn a_failed_start_says_missing_only_when_it_is() {
        let gone = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(
            code_of(&Program::Ffmpeg.not_started(&gone)),
            Some(NOT_FOUND)
        );
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let said = Program::Ffmpeg.not_started(&denied);
        assert!(said.starts_with("ffmpeg: "), "{said}");
        assert_eq!(code_of(&said), None);
    }
}
