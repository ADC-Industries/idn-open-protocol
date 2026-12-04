//! Failures in a row: a codec refusing once costs one packet or one frame; refusing on
//! and on ends what uses it, with an error, rather than spinning.

use std::io;

/// Failures in a row allowed before giving up.
pub(crate) const MAX_IN_ROW: u32 = 100;

/// Counts failures in a row.
#[derive(Debug, Default)]
pub(crate) struct FailureRun(u32);

impl FailureRun {
    /// A success: the count starts again.
    pub(crate) fn ok(&mut self) {
        self.0 = 0;
    }

    /// One more failure, `e`: an error (saying how many in a row) once the run reaches
    /// [`MAX_IN_ROW`]; otherwise whether it is the first of a run (worth a log line).
    pub(crate) fn failed(&mut self, e: &io::Error) -> io::Result<bool> {
        self.0 = self.0.saturating_add(1);
        if self.0 >= MAX_IN_ROW {
            return Err(io::Error::new(
                e.kind(),
                format!("{MAX_IN_ROW} failures in a row: {e}"),
            ));
        }
        Ok(self.0 == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_count_in_a_row() {
        let e = io::Error::other("refused");
        let mut run = FailureRun::default();
        assert!(run.failed(&e).unwrap());
        for _ in 2..MAX_IN_ROW {
            assert!(!run.failed(&e).unwrap());
        }
        // A success starts the count again.
        run.ok();
        assert!(run.failed(&e).unwrap());
        for _ in 2..MAX_IN_ROW {
            run.failed(&e).unwrap();
        }
        let end = run.failed(&e).unwrap_err();
        assert!(end.to_string().starts_with("100 failures in a row"));
    }
}
