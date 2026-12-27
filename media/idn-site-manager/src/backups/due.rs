//! When a backup is due, or is tried or sent again, and what a run changes in the schedule and has
//! said.

use super::*;

/// Whether `wait` seconds have passed at `now` since `at` (a time in the future counts as long
/// ago).
fn passed(now: u64, at: u64, wait: u64) -> bool {
    at > now || now - at >= wait
}

/// When backups that couldn't be sent are tried again (Unix seconds).
pub(super) fn send_again_at(s: &Schedule) -> u64 {
    let wait = match s.send_tries {
        0 => 0,
        n => idn_cloud::backup::retry_wait(n).as_secs(),
    };
    s.send_tried_at + wait
}

/// When backups that couldn't be sent are tried again, for the location's health: `None` when
/// none wait to be, or when that isn't after `now` (they are due then).
pub(super) fn next_send(s: &Schedule, now: u64) -> Option<u64> {
    let at = send_again_at(s);
    let waits = !s.location.is_empty() && s.unsent && s.send_tries > 0;
    // (Tried in the future: the clock was ahead then, and they are due.)
    (waits && s.send_tried_at <= now && at > now).then_some(at)
}

/// Whether a scheduled backup is due at `now` (seconds since 1970): `every_hours` after the
/// last one made, and after one that failed not before a wait that grows with each
/// ([`idn_cloud::backup::retry_wait`]; never longer than `every_hours`). A time in the
/// future (noted while the clock was set ahead) counts as long ago: else none ran until
/// the clock caught up with it. One that failed for want of a passphrase, given since, is
/// due without waiting for the period.
pub(super) fn is_due(s: &Schedule, now: u64) -> bool {
    let every = u64::from(s.every_hours) * 3600;
    let passed = |at, wait| passed(now, at, wait);
    let wait = match s.tries {
        0 => 0,
        n => idn_cloud::backup::retry_wait(n).as_secs().min(every),
    };
    let given = s.last_error == NO_PASSPHRASE && !s.passphrase.is_empty();
    s.on && (given || passed(s.last_ok, every)) && passed(s.last_at, wait)
}

/// The schedule's last error as the status shows it: a failure for want of a passphrase
/// is over once one is given (the backup it is due for is made at the next look; the
/// status said both "set" and "give it again" until then).
pub(super) fn shown_error(s: &Schedule) -> &str {
    if s.last_error == NO_PASSPHRASE && !s.passphrase.is_empty() {
        ""
    } else {
        &s.last_error
    }
}

/// What a run (`made`: its file's name, or why it failed) at `now` changes in the schedule,
/// and what is said of it: a failure once, until a backup is made again.
pub(super) fn ended(
    s: &mut Schedule,
    made: Result<&str, &str>,
    now: u64,
) -> Option<(&'static str, String, serde_json::Value)> {
    s.last_at = now;
    match made {
        Ok(name) => {
            let failed = std::mem::take(&mut s.tries) > 0;
            s.last_ok = now;
            s.last_file = name.to_owned();
            s.last_error.clear();
            failed.then(|| {
                (
                    "ok",
                    format!("site backup: made again ({name})"),
                    serde_json::json!({"over": true, "last_ok": now, "file": name}),
                )
            })
        }
        Err(why) => {
            s.tries = s.tries.saturating_add(1);
            s.last_error = why.to_owned();
            (s.tries == 1).then(|| {
                (
                    "error",
                    format!("site backup failed: {why}"),
                    serde_json::json!({"error": why, "last_ok": s.last_ok}),
                )
            })
        }
    }
}

/// Backups on with no passphrase, as found at `now`: a run that failed ([`ended`]), said
/// though others failed before for another reason; `None` when it isn't so, or was said.
pub(super) fn without_passphrase(
    s: &mut Schedule,
    now: u64,
) -> Option<(&'static str, String, serde_json::Value)> {
    if !s.on || !s.passphrase.is_empty() || s.last_error == NO_PASSPHRASE {
        return None;
    }
    s.tries = 0;
    ended(s, Err(NO_PASSPHRASE), now)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status no longer asks for a passphrase that was given, and shows any other error.
    #[test]
    fn a_passphrase_given_ends_the_ask_for_one_in_the_status() {
        let mut s = Schedule {
            last_error: NO_PASSPHRASE.into(),
            ..Schedule::default()
        };
        assert_eq!(shown_error(&s), NO_PASSPHRASE);
        s.passphrase = Passphrase("one".into());
        assert_eq!(shown_error(&s), "");
        s.last_error = "the disk is full".into();
        assert_eq!(shown_error(&s), "the disk is full");
    }

    /// The next try is one still to come of backups that wait to be sent.
    #[test]
    fn the_next_try_to_send_is_one_still_to_come() {
        let now = 1_765_000_000;
        let first = idn_cloud::backup::retry_wait(1).as_secs();
        let waits = Schedule {
            location: "loc-a".into(),
            unsent: true,
            send_tries: 1,
            send_tried_at: now,
            ..Schedule::default()
        };
        assert_eq!(next_send(&waits, now), Some(now + first));
        assert_eq!(next_send(&waits, now + first), None, "due");
        assert_eq!(next_send(&waits, now - 60), None, "the clock was ahead");
        for none in [
            Schedule {
                unsent: false,
                ..waits.clone()
            },
            Schedule {
                send_tries: 0,
                ..waits.clone()
            },
            Schedule {
                location: String::new(),
                ..waits.clone()
            },
        ] {
            assert_eq!(next_send(&none, now), None);
        }
    }

    /// A last run in the future (the clock was ahead then) doesn't stop the schedule until
    /// the clock gets there.
    #[test]
    fn a_last_run_in_the_future_leaves_a_backup_due() {
        let now = 1_765_000_000;
        let s = |last_at| Schedule {
            on: true,
            last_ok: last_at,
            last_at,
            ..Schedule::default()
        };
        assert!(!is_due(&s(now - 3600), now), "made an hour ago");
        assert!(is_due(&s(now - 24 * 3600), now), "a day ago");
        assert!(is_due(&s(now + 180 * 24 * 3600), now), "half a year ahead");
        let off = Schedule {
            last_ok: now + 3600,
            last_at: now + 3600,
            ..Schedule::default()
        };
        assert!(!is_due(&off, now), "off is off");
    }

    /// A backup that failed is tried again soon, not a whole period later, and the failure
    /// is said once, as is its end.
    #[test]
    fn a_failed_backup_is_tried_again_soon() {
        let now = 1_765_000_000;
        let mut s = Schedule {
            on: true,
            ..Schedule::default()
        };
        assert!(ended(&mut s, Ok("a.idnsite"), now - 25 * 3600).is_none());
        assert!(is_due(&s, now));
        let (level, text, f) = ended(&mut s, Err("the share is away"), now).unwrap();
        assert_eq!(level, "error");
        assert!(text.contains("the share is away"), "{text}");
        assert_eq!(f["last_ok"], now - 25 * 3600);
        assert_eq!((s.last_file.as_str(), s.tries), ("a.idnsite", 1));
        let first = idn_cloud::backup::retry_wait(1).as_secs();
        assert!(!is_due(&s, now + first - 1), "not at once");
        assert!(is_due(&s, now + first), "soon");
        // Failing again: not said again, and a longer wait.
        assert!(ended(&mut s, Err("the share is away"), now + first).is_none());
        assert!(!is_due(&s, now + 2 * first), "a longer wait");
        // Never longer than the period itself.
        s.tries = 1000;
        s.every_hours = 1;
        assert!(is_due(&s, now + first + 3600));
        // Made: its end said, and none due until the period has passed.
        let at = now + 7200;
        let (level, _, f) = ended(&mut s, Ok("b.idnsite"), at).unwrap();
        assert_eq!((level, &f["over"]), ("ok", &serde_json::json!(true)));
        assert_eq!((s.tries, s.last_error.as_str()), (0, ""));
        assert!(!is_due(&s, at + 3599) && is_due(&s, at + 3600));
    }

    /// Backups on with no passphrase: said before one is due, once; given, one is made soon.
    #[test]
    fn a_missing_passphrase_is_said_at_once() {
        let now = 1_765_000_000;
        let mut s = Schedule {
            on: true,
            last_ok: now - 60,
            last_at: now - 60,
            // (Said for another reason before.)
            tries: 3,
            last_error: "the disk is full".into(),
            ..Schedule::default()
        };
        assert!(!is_due(&s, now));
        let (level, _, f) = without_passphrase(&mut s, now).unwrap();
        assert_eq!(level, "error");
        assert_eq!(
            f,
            serde_json::json!({"error": NO_PASSPHRASE, "last_ok": now - 60})
        );
        assert!(without_passphrase(&mut s, now + 60).is_none());
        let first = idn_cloud::backup::retry_wait(1).as_secs();
        assert!(!is_due(&s, now + first), "none can be made");
        s.passphrase = Passphrase("a long passphrase".into());
        assert!(without_passphrase(&mut s, now + first).is_none());
        assert!(is_due(&s, now + first));
        let (level, _, _) = ended(&mut s, Ok("a.idnsite"), now + first).unwrap();
        assert_eq!(level, "ok");
        // Off: nothing to say.
        assert!(without_passphrase(&mut Schedule::default(), now).is_none());
    }
}
