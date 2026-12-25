//! The guard at the functions a host program or the system calls in our code (a plugin's
//! callbacks, a COM object's methods, a window procedure). A panic can't unwind out of an
//! `extern` function: Rust ends the whole process there, the host's with it. [`guarded`]
//! keeps it inside, says it once and answers with a value the caller can live with.
//!
//! Only the standard library, and nothing of this crate: the OBS plugin's Windows loader,
//! which carries no dependency of ours, compiles this same file.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;

/// Different faults remembered as said; past these nothing more is logged (a fault whose
/// words change at every call would fill the host's log).
const REMEMBERED: usize = 64;

/// The faults said already: the entry point and its panic's message.
static SAID: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

/// Runs `f`, an entry point's work. A panic in it ends here: one line goes to `log` the
/// first time this entry point fails this way, and the answer is `safe`.
///
/// What `f` was changing stays as the panic left it: give `safe` a value that means
/// "nothing done" to the caller, and do steps that must each happen in calls of their own.
pub fn guarded<R>(
    log: impl FnOnce(&str),
    entry: &'static str,
    safe: R,
    f: impl FnOnce() -> R,
) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => {
            let said = catch_unwind(AssertUnwindSafe(|| {
                let why = reason(payload);
                if first_time(entry, &why) {
                    log(&format!(
                        "{entry}: stopped by a panic: {why} (the program goes on; said once)"
                    ));
                }
            }));
            // (The log's own panic: let go without running anything of it.)
            if let Err(p) = said {
                std::mem::forget(p);
            }
            safe
        }
    }
}

/// A panic's message. A payload that isn't text is never dropped (its drop could panic).
fn reason(payload: Box<dyn Any + Send>) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned());
    text.unwrap_or_else(|| {
        std::mem::forget(payload);
        "no message".to_owned()
    })
}

/// Whether `entry` hasn't failed with `why` before (remembered from here on).
fn first_time(entry: &'static str, why: &str) -> bool {
    let Ok(mut said) = SAID.lock() else {
        return false;
    };
    if said.len() >= REMEMBERED || said.iter().any(|(e, w)| *e == entry && w == why) {
        return false;
    }
    said.push((entry, why.to_owned()));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Work that ends well: its own answer, nothing logged.
    #[test]
    fn an_answer_passes_through() {
        let r = guarded(|_| panic!("nothing to log"), "test: fine", 0, || 7);
        assert_eq!(r, 7);
    }

    /// A panic: the safe answer each time, and one line for each different fault of each
    /// entry point.
    #[test]
    fn a_panic_gives_the_safe_answer_and_is_said_once() {
        let lines = RefCell::new(Vec::new());
        let log = |m: &str| lines.borrow_mut().push(m.to_owned());
        for _ in 0..3 {
            assert_eq!(guarded(log, "test: a", -1, || panic!("first")), -1);
        }
        assert_eq!(guarded(log, "test: a", -1, || panic!("second {}", 2)), -1);
        assert_eq!(guarded(log, "test: b", -1, || panic!("first")), -1);
        let lines = lines.into_inner();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].starts_with("test: a: ") && lines[0].contains("first"));
        assert!(lines[1].contains("second 2"));
        assert!(lines[2].starts_with("test: b: "));
    }

    /// A payload whose drop panics too, and a log that panics: neither gets out.
    #[test]
    fn nothing_gets_out_of_the_guard_itself() {
        struct Bad;
        impl Drop for Bad {
            fn drop(&mut self) {
                panic!("in the payload's drop");
            }
        }
        let r = guarded(|_| {}, "test: payload", 1, || std::panic::panic_any(Bad));
        assert_eq!(r, 1);
        let r = guarded(|_| panic!("the log"), "test: log", 2, || panic!("work"));
        assert_eq!(r, 2);
    }

    /// Guarded calls inside one another: the inner one's fault stays there.
    #[test]
    fn an_inner_fault_stays_inside() {
        let r = guarded(
            |_| {},
            "test: outer",
            0,
            || guarded(|_| {}, "test: inner", 1, || panic!("inner")) + 1,
        );
        assert_eq!(r, 2);
    }
}
