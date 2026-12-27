//! What the sender does with what its work came to: no bucket and no hub.

use super::*;
use crate::clips::tests::quick;

/// A sender with nothing to do, and no hub.
fn idle(d: &std::path::Path) -> Sending {
    Sending::new(Arc::new(Shared::new(
        Some(Arc::new(MemoryClips::default())),
        None,
        None,
        quick(),
        d.to_owned(),
        None,
    )))
}

#[test]
fn only_a_recordings_first_failure_holds_up_the_others() {
    let d = idn_common::testing::TempDir::new("voice-clips-first-failure");
    let mut s = idle(d.path());
    s.on_job(Some(Job::Upload(1)));
    assert_eq!(s.uploads.pop_first(), Some(1));
    s.sending.insert(1);
    s.on_done(Done::Later(1, "out of reach".into()));
    assert!(s.paused.is_some() && s.sending.is_empty());
    assert!(s.wake_at().is_some());
    // Waiting for its next try: not queued a second time, and still counted.
    s.on_job(Some(Job::Upload(1)));
    s.on_done(Done::Marks(vec![1], Vec::new(), None));
    assert!(s.uploads.is_empty());
    s.publish();
    assert_eq!(s.sh.waiting.load(Ordering::Relaxed), 1);
    s.paused = None;
    s.on_done(Done::Later(1, "out of reach".into()));
    assert!(s.paused.is_none());
    assert_eq!(s.unsent.failed(&1), 2);
    s.on_done(Done::Uploaded(1));
    s.publish();
    assert_eq!(s.sh.waiting.load(Ordering::Relaxed), 0);
    assert_eq!(s.wake_at(), None);
    assert!(s.sh.last_error.lock_ok().is_none());
}

/// A file that can't be read now waits by itself, the marks too; neither for the next
/// start.
#[test]
fn what_cant_be_read_now_is_tried_again() {
    let d = idn_common::testing::TempDir::new("voice-clips-unread");
    let mut s = idle(d.path());
    s.sending.insert(1);
    s.on_done(Done::Unread(1, "its file: too many open files".into()));
    assert!(s.paused.is_none(), "the others go on");
    assert_eq!((s.unsent.failed(&1), s.unsent.waiting()), (1, 1));
    s.on_done(Done::Uploaded(1));
    assert_eq!(s.wake_at(), None);
    let failed = Some("reading those to send: busy".to_owned());
    s.on_done(Done::Marks(Vec::new(), Vec::new(), failed));
    assert!(s.wake_at().is_some());
    assert!(s.sh.last_error.lock_ok().is_some());
    s.on_done(Done::Marks(vec![2], Vec::new(), None));
    assert_eq!(s.wake_at(), None);
    assert!(s.uploads.contains(&2));
}

#[test]
fn a_place_out_of_reach_holds_up_its_own_removals_alone() {
    let d = idn_common::testing::TempDir::new("voice-clips-place-away");
    let mut s = idle(d.path());
    let at = |key: &str, location: &str| ClipAt {
        key: key.into(),
        place: Some(ClipPlace {
            location: location.into(),
            folder: String::new(),
        }),
    };
    s.removing.insert(at("a", "one"));
    s.on_done(Done::Marks(
        Vec::new(),
        vec![at("a", "one"), at("b", "one"), at("c", "two")],
        None,
    ));
    // (The one being removed isn't queued again.)
    assert_eq!(s.deletes, BTreeSet::from([at("b", "one"), at("c", "two")]));
    s.on_done(Done::DeleteLater(
        at("a", "one"),
        io::Error::new(io::ErrorKind::TimedOut, "no answer"),
    ));
    assert_eq!(s.deletes, BTreeSet::from([at("c", "two")]));
    assert_eq!(s.tries.waiting(), 2);
    // (Not a try of theirs that failed: none is given up for it.)
    assert_eq!(s.tries.failed(&at("a", "one")), 0);
    s.publish();
    assert_eq!(s.sh.delete_waiting.load(Ordering::Relaxed), 3);
}
