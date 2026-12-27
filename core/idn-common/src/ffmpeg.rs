//! FFmpeg's programs (`ffmpeg`, `ffprobe`): where they are found, and the one answer when
//! one is missing. Only the video downloads need them: yt-dlp starts them itself, to join a
//! video and its sound. (All else IDN does with media files goes through FFmpeg's libraries,
//! `idn-ffmpeg`, in the media worker: [`crate::media_worker`].) A state that says one is
//! missing says it in the same words ([`Missing`]) with the same code ([`NOT_FOUND`]).

use crate::paths;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code::with_code;
    use serde_json::json;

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
}
