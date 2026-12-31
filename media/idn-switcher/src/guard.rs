//! Files of anyone's read in this process: what panics on one is an error of that file's,
//! not the end of the thread that reads it.

use std::panic::{AssertUnwindSafe, catch_unwind};

/// What `read` gives, or that `what` failed if it panicked. What `read` changes is to be
/// made anew then, by whoever has it: it may be half done.
pub(crate) fn guarded<T>(
    what: &str,
    read: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(read))
        .unwrap_or_else(|_| Err(format!("{what} failed inside the switcher")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panic is an error, and an answer comes back as it is.
    #[test]
    fn a_panic_is_an_error() {
        let none = Vec::<u8>::new();
        let e = guarded("reading the table", || Ok(none[3])).err();
        assert_eq!(
            e.as_deref(),
            Some("reading the table failed inside the switcher")
        );
        assert_eq!(guarded("x", || Ok(3)), Ok(3));
        assert_eq!(guarded("x", || Err::<u8, _>("no".into())), Err("no".into()));
    }
}
