//! Changes handed to a sound thread: each is in force exactly once, whoever puts it
//! there, and its sender learns what became of it.

use idn_sound::mail::{Answer, Kept, Mail, Refused};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// A sender as a program's control thread is one: posts, asks until it knows, and puts
/// the change in force itself when no sound thread takes it. Gives what was replaced
/// (`None`: lost with the sound thread) and whether the change had to be made again.
fn send(
    mail: &Mail<u64, u64>,
    mut change: u64,
    direct: &dyn Fn(u64) -> u64,
) -> (Option<u64>, bool) {
    let ticket = loop {
        match mail.post(change) {
            Ok(ticket) => break ticket,
            Err(Refused::NotTaken(change)) => return (Some(direct(change)), false),
            Err(Refused::Full(back)) => {
                change = back;
                std::thread::yield_now();
            }
        }
    };
    loop {
        match mail.answer(&ticket) {
            Some(Answer::Done(old)) => return (Some(old), false),
            Some(Answer::DoneLost) => return (None, false),
            Some(Answer::Lost) => return (Some(direct(change)), true),
            None => {}
        }
        if !mail.taken()
            && let Some(change) = mail.take_back(&ticket)
        {
            return (Some(direct(change)), false);
        }
        std::thread::sleep(Duration::from_micros(20));
    }
}

/// Many threads change at once while the sound thread runs, stops taking for a while
/// (as when something else has what it runs) and takes again: every change is in force
/// exactly once, and each sender gets the value its own change replaced.
#[test]
fn many_changes_at_once_lose_none() {
    const SENDERS: u64 = 8;
    const EACH: u64 = 300;
    let mail: Arc<Mail<u64, u64>> = Arc::new(Mail::new());
    // What the sound thread runs: a sum, changed by adding. Whoever adds holds `value`
    // as a program holds what its sound thread runs.
    let value = Arc::new(std::sync::Mutex::new(0u64));
    let stop = Arc::new(AtomicBool::new(false));
    let by_thread = Arc::new(AtomicU64::new(0));
    let sound = {
        let (mail, value, stop, by_thread) =
            (mail.clone(), value.clone(), stop.clone(), by_thread.clone());
        std::thread::spawn(move || {
            let _run = mail.begin();
            let mut kept = Kept::none();
            let mut block = 0u64;
            while !stop.load(Ordering::Relaxed) {
                block += 1;
                // Every third stretch of 50 blocks it takes none.
                let takes = (block / 50) % 3 != 2;
                let done = mail.turn(&mut kept, takes, |add| {
                    let mut v = value.lock().unwrap();
                    let old = *v;
                    *v += add;
                    old
                });
                if done {
                    by_thread.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_micros(30));
            }
            // (Hands back what it still holds before it ends.)
            for _ in 0..1_000 {
                mail.turn(&mut kept, false, |add| add);
                std::thread::sleep(Duration::from_micros(30));
            }
        })
    };
    let senders: Vec<_> = (0..SENDERS)
        .map(|_| {
            let (mail, value) = (mail.clone(), value.clone());
            std::thread::spawn(move || {
                let direct = |add: u64| {
                    let mut v = value.lock().unwrap();
                    let old = *v;
                    *v += add;
                    old
                };
                let mut last = None;
                for _ in 0..EACH {
                    let (old, again) = send(&mail, 1, &direct);
                    assert!(!again, "the sound thread did not end");
                    let old = old.expect("what it replaced");
                    // What a sender's change replaced never goes back.
                    assert!(last.is_none_or(|l| old > l), "{last:?} then {old}");
                    last = Some(old);
                }
            })
        })
        .collect();
    for s in senders {
        s.join().expect("a sender");
    }
    stop.store(true, Ordering::Relaxed);
    sound.join().expect("the sound thread");
    assert_eq!(*value.lock().unwrap(), SENDERS * EACH);
    let by_thread = by_thread.load(Ordering::Relaxed);
    assert_eq!(mail.count() > 0, by_thread > 0);
    assert!(
        by_thread > 0 && by_thread < SENDERS * EACH,
        "{by_thread}: both ways were taken"
    );
}

/// With no sound thread, and with one that takes none now, a change comes back to its
/// sender; one that was posted and not taken can be taken back, once.
#[test]
fn a_change_nobody_takes_comes_back() {
    let mail: Mail<u64, u64> = Mail::new();
    assert_eq!(mail.post(1), Err(Refused::NotTaken(1)));
    let run = mail.begin();
    assert_eq!(
        mail.post(1),
        Err(Refused::NotTaken(1)),
        "it has run no block yet"
    );
    let mut kept = Kept::none();
    assert!(!mail.turn(&mut kept, true, |c| c));
    let ticket = mail.post(2).expect("posted");
    // It stops taking (something else has what it runs) before it took this one.
    assert!(!mail.turn(&mut kept, false, |c| c));
    assert!(!mail.taken());
    assert_eq!(mail.answer(&ticket), None);
    assert_eq!(mail.take_back(&ticket), Some(2));
    assert_eq!(mail.take_back(&ticket), None);
    assert_eq!(mail.count(), 0);
    // And the same when it ends with one posted.
    mail.turn(&mut kept, true, |c| c);
    let ticket = mail.post(3).expect("posted");
    drop(run);
    assert_eq!(mail.answer(&ticket), None, "never taken: to be taken back");
    assert_eq!(mail.take_back(&ticket), Some(3));
}

/// A sound thread that ends with a change in hand: its sender is told whether the
/// change was in force by then. Afterwards a new run of the thread takes changes again.
#[test]
fn a_sound_thread_that_ends_with_a_change_in_hand() {
    let mail: Arc<Mail<u64, u64>> = Arc::new(Mail::new());
    // It ends while it puts the change in force.
    let ended = {
        let mail = mail.clone();
        std::thread::spawn(move || {
            let _run = mail.begin();
            let mut kept = Kept::none();
            mail.turn(&mut kept, true, |c| c);
            let ticket = mail.post(5).expect("posted");
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut kept = kept;
                mail.turn(&mut kept, true, |_| {
                    panic!("the sound thread ends, as the test asks")
                });
            }));
            assert!(unwound.is_err());
            ticket
        })
    };
    let ticket = ended.join().expect("the thread's own end is caught");
    assert_eq!(mail.answer(&ticket), Some(Answer::Lost));
    assert_eq!(mail.count(), 0);

    // It ends after the change was in force, before it could hand the answer back.
    let mut kept = Kept::none();
    let ticket = {
        let run = mail.begin();
        mail.turn(&mut kept, true, |c| c);
        let first = mail.post(6).expect("posted");
        assert!(mail.turn(&mut kept, true, |c| c));
        // (As many answers lie there as there is room for, so the last one's is kept.)
        for c in 1..idn_sound::mail::ANSWERS as u64 {
            mail.post(60 + c).expect("posted");
            assert!(mail.turn(&mut kept, true, |c| c));
        }
        let second = mail.post(7).expect("posted");
        assert!(mail.turn(&mut kept, true, |c| c));
        drop(kept);
        drop(run);
        assert_eq!(mail.answer(&first), Some(Answer::Done(6)));
        second
    };
    assert_eq!(mail.answer(&ticket), Some(Answer::DoneLost));

    // A new run: as from the start.
    let _run = mail.begin();
    let mut kept = Kept::none();
    mail.turn(&mut kept, true, |c| c);
    let ticket = mail.post(8).expect("posted");
    assert!(mail.turn(&mut kept, true, |c| c + 1));
    assert_eq!(mail.answer(&ticket), Some(Answer::Done(9)));
}
