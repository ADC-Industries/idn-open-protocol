//! What a file's decoding errors mean and say, by the network input's rule ([`Decoding`]).

use idn_open_protocol::codec::{Decoding, Failed};
use std::io;

/// How decoding a file's video went, over the decoders opened for it.
#[derive(Default)]
pub(super) struct Errors {
    decoding: Decoding,
    /// An error was logged since the last keyframe: the pictures after it fail for the same
    /// reason.
    said: bool,
}

/// What to do about a failure ([`Errors::failed`]).
#[derive(Debug, PartialEq)]
pub(super) enum Do {
    /// Nothing more than count it.
    Count,
    /// Log this.
    Say(String),
    /// Go to the software decoder: the GPU can't decode this video.
    LeaveGpu,
}

impl Errors {
    /// A keyframe goes to the decoder.
    pub fn keyframe(&mut self) {
        self.decoding.keyframe();
        self.said = false;
    }

    /// A picture came out, converted.
    pub fn picture_out(&mut self) {
        self.decoding.picture_out();
    }

    /// The GPU is given up for this file.
    pub fn stay_in_software(&mut self) {
        self.decoding.stay_in_software();
    }

    /// Whether the GPU was given up.
    pub fn software(&self) -> bool {
        self.decoding.software()
    }

    /// Decoding or converting a picture of the codec named `name` failed (`e`), `on_gpu` or
    /// in software.
    pub fn failed(&mut self, name: &str, e: &io::Error, on_gpu: bool) -> Do {
        let in_software = self.decoding.software() || !on_gpu;
        match self.decoding.failed(in_software) {
            Failed::Wait if std::mem::replace(&mut self.said, true) => Do::Count,
            Failed::Wait => Do::Say(format!("player: {e}")),
            Failed::LeaveGpu => Do::LeaveGpu,
            Failed::Cant => Do::Say(format!(
                "player: {name}: this video can't be decoded here ({e}); further errors are \
                 only counted until a picture comes out"
            )),
            Failed::StillCant => Do::Count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file nothing decodes: the GPU left at its third keyframe, then said once at
    /// software's third, whatever fails between and after them; a picture starts it again.
    #[test]
    fn a_file_nothing_decodes_is_said_once() {
        let e = io::Error::other("no such profile");
        let mut errors = Errors::default();
        let mut done = Vec::new();
        for n in 1..=9 {
            errors.keyframe();
            for _ in 0..3 {
                match errors.failed("h264", &e, !errors.software()) {
                    Do::Count => {}
                    d => done.push((n, d)),
                }
            }
        }
        let say = |n: i32| (n, Do::Say("player: no such profile".into()));
        let cant = "player: h264: this video can't be decoded here (no such profile); further \
                    errors are only counted until a picture comes out";
        assert_eq!(
            done,
            [
                say(1),
                say(2),
                (3, Do::LeaveGpu),
                // (The pictures after that keyframe, in software.)
                say(3),
                say(4),
                say(5),
                (6, Do::Say(cant.into())),
            ]
        );
        errors.picture_out();
        errors.keyframe();
        assert_eq!(
            errors.failed("h264", &e, false),
            Do::Say("player: no such profile".into())
        );
    }

    /// Damaged pictures with good ones between them leave the file on the GPU.
    #[test]
    fn damaged_pictures_leave_the_file_on_the_gpu() {
        let e = io::Error::other("damaged");
        let mut errors = Errors::default();
        for _ in 0..5 {
            errors.keyframe();
            assert_eq!(
                errors.failed("h264", &e, true),
                Do::Say("player: damaged".into())
            );
            errors.picture_out();
        }
        assert!(!errors.software());
    }
}
