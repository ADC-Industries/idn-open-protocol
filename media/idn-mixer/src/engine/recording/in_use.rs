//! What a recording is in use for: the one place every command asks before it does
//! something to a recording that such a use forbids, and where it says why it doesn't.

use super::super::Console;
use idn_common::sync::LockOk as _;
use std::path::Path;

/// What is to be done with a recording. Each minds other uses of it ([`To::minds`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) enum To {
    /// Moved, renamed or deleted: before it is taken for that.
    TakeAway,
    /// The same, once it is taken: no export asked for from then on gets it.
    Taken,
    /// Its waveform data made.
    MakePeaks,
    /// Its recorded moves changed.
    ChangeMoves,
    /// An edit list of it changed.
    ChangeEdit,
    /// An edit list of it moved between the recording and this machine.
    StoreEdit,
    /// Loaded, exported, its markers or mix versions changed.
    Use,
}

/// A use of a recording.
#[derive(Clone, Copy)]
enum Use {
    /// It is being made: by this desk, or by another (its growing mark, by the library's
    /// rule: what a stopped desk left counts for a minute).
    Made,
    /// The same, a stopped desk's taken as ended as soon as a desk following it does
    /// ([`crate::record::being_made`]).
    MadeNow,
    /// The soundcheck has it loaded.
    Loaded,
    /// Its waveform data is being made.
    Peaks,
    /// It is being moved, renamed or deleted.
    Moving,
    /// An export of it runs.
    Exported,
    /// An export of it runs or waits its turn.
    ExportWanted,
}

impl To {
    /// The uses that forbid it, in the order they are looked at (the first is said).
    fn minds(self) -> &'static [Use] {
        match self {
            // (Being moved is looked at as it is taken, in one step with taking it.)
            To::TakeAway => &[Use::Made, Use::Loaded, Use::Peaks],
            To::Taken => &[Use::ExportWanted],
            To::MakePeaks => &[Use::Made, Use::Moving],
            To::ChangeMoves => &[Use::MadeNow],
            To::ChangeEdit => &[Use::Exported],
            To::StoreEdit => &[Use::Exported, Use::Moving],
            To::Use => &[Use::Moving],
        }
    }
}

impl Console {
    /// Why the recording in `dir` can't be had for `to` now, in the words the command is
    /// refused with; `None`: it can.
    pub(in crate::engine) fn in_use(&self, dir: &Path, to: To) -> Option<String> {
        to.minds().iter().find_map(|u| self.used(dir, *u, to))
    }

    /// Refused while the recording in `dir` is in use in a way that forbids `to`
    /// ([`Console::in_use`]).
    pub(in crate::engine) fn not_in_use(&self, dir: &Path, to: To) -> Result<(), String> {
        if let Some(why) = self.in_use(dir, to) {
            return Err(why);
        }
        // (About to go from where it is: its WAVs first given the markers they are owed.)
        if to == To::Taken {
            crate::record::markers::settle(dir);
            super::super::moves::save_touches(&self.shared);
        }
        Ok(())
    }

    fn used(&self, dir: &Path, by: Use, to: To) -> Option<String> {
        let sh = &self.shared;
        let here = || {
            sh.recorder
                .lock_ok()
                .as_ref()
                .is_some_and(|r| r.dir.as_path() == dir)
        };
        let (used, why) = match by {
            Use::Made => (
                here() || idn_library::recording::growing(dir),
                if to == To::MakePeaks {
                    "the recording is being made: its peaks are written as it records"
                } else {
                    "the recording is being made (stop the recording first)"
                },
            ),
            Use::MadeNow => (
                here() || crate::record::being_made(dir),
                "the recording is being made: its moves are written as it records (a mix \
                 version can be written: version)",
            ),
            Use::Loaded => {
                // (By its name: one of that name in the other place counts too.)
                let name = dir.file_name().unwrap_or_default().to_string_lossy();
                let loaded = sh.soundcheck.lock_ok();
                (
                    loaded.as_ref().is_some_and(|sc| sc.name == name),
                    "the recording is loaded in the soundcheck (soundcheck with no name ends it)",
                )
            }
            Use::Peaks => (
                sh.places.makes_peaks_of(dir),
                "busy: its peaks are being made",
            ),
            Use::Moving => (sh.places.moves(dir), "the recording is being moved"),
            Use::Exported => return sh.render.not_exported(dir).err(),
            Use::ExportWanted => return sh.render.not_wanted(dir).err(),
        };
        used.then(|| why.to_owned())
    }
}
