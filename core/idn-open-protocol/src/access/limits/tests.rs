use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn five_failures_block_an_address_for_the_window() {
    let l = Logins::default();
    let ip: IpAddr = "192.168.1.5".parse().unwrap();
    for _ in 0..5 {
        assert!(l.allowed(ip));
        l.failed(ip);
    }
    assert!(!l.allowed(ip));
    assert!(!l.attempt(ip));
    assert!(l.allowed("192.168.1.6".parse().unwrap()));
    l.succeeded(ip);
    assert!(l.allowed(ip));
    // Counted before the check; over when the window has passed.
    let l = Logins::new(LoginLimits {
        per_address: 2,
        per_name: 10,
        window: Duration::from_millis(100),
        ..LoginLimits::default()
    });
    assert!(l.attempt(ip) && l.attempt(ip));
    assert!(!l.attempt(ip), "two tries still being checked count");
    std::thread::sleep(Duration::from_millis(150));
    assert!(l.attempt(ip));
}

#[test]
fn a_name_is_counted_over_every_address() {
    let l = Logins::new(LoginLimits {
        per_address: 2,
        per_name: 3,
        window: Duration::from_secs(60),
        ..LoginLimits::default()
    });
    let a = |n: u8| IpAddr::from([10, 0, 0, n]);
    assert!(l.attempt_as(a(1), "Admin"));
    assert!(l.attempt_as(a(2), "admin "));
    assert!(l.attempt_as(a(3), "ADMIN"));
    assert!(
        !l.attempt_as(a(4), "admin"),
        "the name's limit, from a fresh address"
    );
    assert!(l.attempt_as(a(4), "sam"), "another name");
    assert!(
        l.attempt(a(4)),
        "the refused try wasn't counted against the address"
    );
    assert!(!l.attempt_as(a(4), "lee"), "the address's limit");
    // The right password takes back its own try; its address then passes the name's
    // limit (others using up the name's count don't keep its owner out).
    l.succeeded_as(a(1), "admin");
    assert!(
        l.attempt_as(a(5), "admin"),
        "its try taken back: one more for others"
    );
    assert!(!l.attempt_as(a(6), "admin"), "the name's limit for others");
    assert!(
        l.attempt_as(a(1), "admin"),
        "its owner's address still gets through"
    );
}

#[test]
fn a_login_takes_back_its_own_try_only() {
    let l = Logins::new(LoginLimits {
        per_address: 3,
        ..LoginLimits::default()
    });
    let ip = IpAddr::from([10, 0, 0, 9]);
    // Two wrong guesses at other names, then a valid account's login: the guesses stay.
    assert!(l.attempt_as(ip, "alice") && l.attempt_as(ip, "bob"));
    assert!(l.attempt_as(ip, "viewer"));
    l.succeeded_as(ip, "viewer");
    assert!(l.attempt_as(ip, "carol"));
    assert!(
        !l.attempt_as(ip, "dave"),
        "two guesses + carol: the address's limit"
    );
}

#[test]
fn a_login_whole_counts_checks_and_takes_back() {
    let l = Logins::new(LoginLimits {
        per_address: 2,
        per_name: 3,
        ..LoginLimits::default()
    });
    let a = |n: u8| IpAddr::from([10, 0, 1, n]);
    // Wrong: counted; right: its own try taken back.
    assert_eq!(l.check(a(1), || false), Err(LoginRefused::Wrong));
    assert_eq!(l.check(a(1), || Some(7)), Ok(7));
    assert_eq!(l.check(a(1), || None::<()>), Err(LoginRefused::Wrong));
    // Over the limit: refused, and not checked.
    assert_eq!(
        l.check(a(1), || -> bool { panic!("checked while over the limit") }),
        Err(LoginRefused::TooMany)
    );
    // Per name too: three wrong for "admin" from three addresses, then refused from a
    // fourth; the check's own refusal passed through (its try not counted: no
    // password was checked).
    for n in 2..5 {
        assert_eq!(
            l.check_as(a(n), "admin", || false),
            Err(LoginRefused::Wrong)
        );
    }
    assert_eq!(
        l.check_as(a(5), "Admin", || true),
        Err(LoginRefused::TooMany)
    );
    assert_eq!(
        l.check_as(a(6), "sam", || Err::<(), _>(LoginRefused::TooMany)),
        Err(LoginRefused::TooMany)
    );
    assert_eq!(l.check_as(a(6), "sam", || true), Ok(()));
    // A known address's right login takes back only its own count, not someone
    // else's failure on the name.
    let k = Logins::new(LoginLimits {
        per_name: 2,
        ..LoginLimits::default()
    });
    assert_eq!(k.check_as(a(1), "boss", || true), Ok(()));
    for n in 2..4 {
        assert_eq!(k.check_as(a(n), "boss", || false), Err(LoginRefused::Wrong));
    }
    assert_eq!(k.check_as(a(1), "boss", || true), Ok(()));
    assert_eq!(
        k.check_as(a(4), "boss", || true),
        Err(LoginRefused::TooMany)
    );
    // The check's own refusal doesn't make the address known for the name: the
    // name's limit still applies to it.
    let t = Logins::new(LoginLimits {
        per_name: 1,
        ..LoginLimits::default()
    });
    assert_eq!(
        t.check_as(a(9), "kit", || Err::<(), _>(LoginRefused::TooMany)),
        Err(LoginRefused::TooMany)
    );
    assert_eq!(t.check_as(a(8), "kit", || false), Err(LoginRefused::Wrong));
    assert_eq!(t.check_as(a(9), "kit", || true), Err(LoginRefused::TooMany));
    // From async code: the same.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let checks = PasswordChecks::new(1);
    let l = Logins::new(LoginLimits {
        per_address: 1,
        ..LoginLimits::default()
    });
    rt.block_on(async {
        assert_eq!(
            l.check_in_turn_async(a(7), None, &checks, || Some(1)).await,
            Ok(1)
        );
        assert_eq!(
            l.check_in_turn_async(a(7), Some("lee"), &checks, || false)
                .await,
            Err(LoginRefused::Wrong)
        );
        assert_eq!(
            l.check_in_turn_async(a(7), Some("lee"), &checks, || true)
                .await,
            Err(LoginRefused::TooMany)
        );
    });
}

#[test]
fn ipv6_is_counted_by_address_and_by_its_64_and_mapped_ipv4_as_ipv4() {
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    assert_eq!(address_key(ip("192.168.1.5")), ip("192.168.1.5"));
    assert_eq!(address_key(ip("::ffff:192.168.1.5")), ip("192.168.1.5"));
    assert_eq!(
        address_key(ip("2001:db8:1:2:aaaa:bbbb:cccc:dddd")),
        ip("2001:db8:1:2::")
    );
    let l = Logins::new(LoginLimits {
        per_address: 2,
        per_name: 4,
        ..LoginLimits::default()
    });
    // One address: its own limit.
    assert_eq!(
        l.check(ip("2001:db8:1:2::1"), || false),
        Err(LoginRefused::Wrong)
    );
    assert_eq!(
        l.check(ip("2001:db8:1:2::1"), || false),
        Err(LoginRefused::Wrong)
    );
    assert_eq!(
        l.check(ip("2001:db8:1:2::1"), || -> bool {
            panic!("checked over the limit")
        }),
        Err(LoginRefused::TooMany)
    );
    // Its neighbours on the LAN's /64 aren't locked out by it...
    assert!(l.allowed(ip("2001:db8:1:2::2")), "a neighbour in the /64");
    // ...but one host taking a new address in its /64 for each try meets the /64's
    // (the name's) limit.
    assert_eq!(
        l.check(ip("2001:db8:1:2::2"), || false),
        Err(LoginRefused::Wrong)
    );
    assert_eq!(
        l.check(ip("2001:db8:1:2::3"), || false),
        Err(LoginRefused::Wrong)
    );
    assert_eq!(
        l.check(ip("2001:db8:1:2::4"), || -> bool {
            panic!("checked over the limit")
        }),
        Err(LoginRefused::TooMany)
    );
    assert!(!l.allowed(ip("2001:db8:1:2:ffff::9")));
    assert!(l.allowed(ip("2001:db8:1:3::1")), "another /64");
    // The same IPv4 address written both ways is one address.
    assert_eq!(l.check(ip("10.0.0.1"), || false), Err(LoginRefused::Wrong));
    assert_eq!(
        l.check(ip("::ffff:10.0.0.1"), || false),
        Err(LoginRefused::Wrong)
    );
    assert!(!l.allowed(ip("10.0.0.1")));
    // Known per address: a login from one address of a /64 doesn't pass the name's
    // limit for the others.
    let k = Logins::new(LoginLimits {
        per_name: 1,
        ..LoginLimits::default()
    });
    assert_eq!(k.check_as(ip("2001:db8::1"), "", || true), Ok(()));
    assert_eq!(
        k.check_as(ip("10.0.2.1"), "", || false),
        Err(LoginRefused::Wrong)
    );
    assert_eq!(
        k.check_as(ip("10.0.2.2"), "", || true),
        Err(LoginRefused::TooMany)
    );
    assert_eq!(k.check_as(ip("2001:db8::1"), "", || true), Ok(()));
    assert_eq!(
        k.check_as(ip("2001:db8::77"), "", || true),
        Err(LoginRefused::TooMany)
    );
}

#[test]
fn a_password_without_a_name_is_limited_over_every_address() {
    let l = Logins::new(LoginLimits {
        per_name: 3,
        ..LoginLimits::default()
    });
    let a = |n: u8| IpAddr::from([10, 0, 3, n]);
    // An address that logged in with the LAN password before the guessing.
    assert_eq!(l.check_as(a(1), "", || true), Ok(()));
    for n in 2..5 {
        assert_eq!(l.check_as(a(n), "", || false), Err(LoginRefused::Wrong));
    }
    // A new address is refused, unchecked; one known lately still gets in.
    assert_eq!(
        l.check_as(a(5), "", || -> bool {
            panic!("checked over the name's limit")
        }),
        Err(LoginRefused::TooMany)
    );
    assert_eq!(l.check_as(a(1), "", || true), Ok(()));
    // This machine is never refused for the name's count, written either way, but
    // still for its own address's count.
    let local: IpAddr = "127.0.0.1".parse().unwrap();
    let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
    let six: IpAddr = "::1".parse().unwrap();
    assert_eq!(l.check_as(mapped, "", || true), Ok(()));
    assert_eq!(l.check_as(six, "", || true), Ok(()));
    for _ in 0..5 {
        assert_eq!(l.check_as(local, "", || false), Err(LoginRefused::Wrong));
    }
    assert_eq!(l.check_as(mapped, "", || true), Err(LoginRefused::TooMany));
    // Its wrong tries don't add to the name's count either.
    let f = Logins::new(LoginLimits {
        per_name: 3,
        ..LoginLimits::default()
    });
    for _ in 0..5 {
        assert_eq!(f.check_as(local, "", || false), Err(LoginRefused::Wrong));
    }
    for n in 6..9 {
        assert_eq!(f.check_as(a(n), "", || false), Err(LoginRefused::Wrong));
    }
    assert_eq!(f.check_as(a(9), "", || true), Err(LoginRefused::TooMany));
}

#[test]
fn a_pin_locks_after_its_tries_and_unlocks_after_the_wait() {
    let p = PinLock::new(3, Duration::from_millis(100));
    assert_eq!(p.check(|| false), Err("wrong PIN".into()));
    assert_eq!(p.check(|| false), Err("wrong PIN".into()));
    // The right one clears the count.
    assert_eq!(p.check(|| true), Ok(()));
    for _ in 0..3 {
        assert_eq!(p.check(|| false), Err("wrong PIN".into()));
    }
    // Locked: even the right one is refused, without being checked.
    let e = p.check(|| panic!("checked while locked")).unwrap_err();
    assert!(e.contains("wait"), "{e}");
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(p.check(|| true), Ok(()));
    // Counted before the check: tries at once can't pass the limit.
    let p = Arc::new(PinLock::new(5, Duration::from_secs(60)));
    let checked = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (p, checked) = (p.clone(), checked.clone());
            std::thread::spawn(move || {
                p.check(|| {
                    checked.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(50));
                    false
                })
            })
        })
        .collect();
    for t in threads {
        assert!(t.join().unwrap().is_err());
    }
    assert_eq!(checked.load(Ordering::Relaxed), 5);
    assert_eq!(wait_text(Duration::from_secs(60)), "a minute");
    assert_eq!(wait_text(Duration::from_secs(300)), "5 minutes");
    assert_eq!(wait_text(Duration::from_secs(90)), "90 seconds");
}

#[test]
fn password_checks_run_so_many_at_once() {
    let checks = Arc::new(PasswordChecks::new(2));
    let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let threads: Vec<_> = (0..6)
        .map(|i| {
            let (c, now, most) = (checks.clone(), now.clone(), most.clone());
            std::thread::spawn(move || {
                c.run_blocking(|| {
                    let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    now.fetch_sub(1, Ordering::SeqCst);
                    i
                })
            })
        })
        .collect();
    let got: usize = threads
        .into_iter()
        .map(|t| t.join().unwrap().unwrap())
        .sum();
    assert_eq!(got, 15);
    assert!(most.load(Ordering::SeqCst) <= 2, "at most two at once");
    // From async code: on a blocking thread, the same cap.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_time()
        .build()
        .unwrap();
    let checks = Arc::new(PasswordChecks::new(1));
    let ok = rt.block_on(async {
        let a = checks.run(|| 1);
        let b = checks.run(|| 2);
        let (a, b) = tokio::join!(a, b);
        a.unwrap() + b.unwrap()
    });
    assert_eq!(ok, 3);
}

#[test]
fn password_check_keeps_its_turn_when_the_caller_stops_waiting() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()
        .unwrap();
    let checks = PasswordChecks::new(1);
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    rt.block_on(async {
        let mut run = Box::pin(checks.run(move || {
            started_tx.send(()).unwrap();
            go_rx.recv().ok();
        }));
        // Wait until the check runs, then drop the caller (a client gone mid-login).
        let started = tokio::task::spawn_blocking(move || started_rx.recv());
        tokio::select! {
            _ = &mut run => panic!("the check ended before it was let go"),
            _ = started => {}
        }
        drop(run);
    });
    // The check still runs: its turn is still taken.
    assert_eq!(
        checks.turns.available_permits(),
        0,
        "turn freed while the check runs"
    );
    go_tx.send(()).unwrap();
    // Given back once the check itself ends.
    while checks.turns.available_permits() == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Holds one turn of `checks` until the sender given back sends or is dropped.
fn hold_a_turn(
    checks: &Arc<PasswordChecks>,
) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let c = checks.clone();
    let t = std::thread::spawn(move || {
        c.run_blocking(|| {
            started_tx.send(()).unwrap();
            go_rx.recv().ok();
        })
        .unwrap();
    });
    started_rx.recv().unwrap();
    (go_tx, t)
}

#[test]
fn a_full_queue_refuses_after_the_wait_and_counts_nothing() {
    let wait = Duration::from_millis(50);
    let checks = Arc::new(PasswordChecks::new(1).with_wait(wait));
    let (go, held) = hold_a_turn(&checks);
    let l = Logins::new(LoginLimits {
        per_address: 1,
        per_name: 1,
        ..LoginLimits::default()
    });
    let ip = IpAddr::from([10, 0, 0, 1]);
    let since = Instant::now();
    // More tries than either limit: each refused unchecked, and taken back.
    for _ in 0..2 {
        let mut checked = false;
        let r = l.check_in_turn(ip, Some("sam"), &checks, || {
            checked = true;
            true
        });
        assert_eq!(r, Err(LoginRefused::Busy));
        assert!(!checked, "checked without a turn");
    }
    assert!(since.elapsed() >= wait * 2, "each waited for a turn");
    assert!(l.failures.lock_ok().is_empty(), "nothing stays counted");
    // From async code the same.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let r = rt.block_on(l.check_in_turn_async(ip, Some("sam"), &checks, || true));
    assert_eq!(r, Err(LoginRefused::Busy));
    assert_eq!(rt.block_on(checks.run(|| 1)), Err(NoCheck::Busy));
    assert!(l.failures.lock_ok().is_empty());
    // A turn free again: checked, and a wrong one counted.
    go.send(()).unwrap();
    held.join().unwrap();
    assert_eq!(l.check_in_turn(ip, Some("sam"), &checks, || true), Ok(()));
    assert_eq!(
        l.check_in_turn(ip, Some("sam"), &checks, || false),
        Err(LoginRefused::Wrong)
    );
    assert!(!l.allowed(ip));
}

/// A check that panics is no wrong password: refused as when there is no turn, taken back,
/// its turn free again, and the caller goes on.
#[test]
fn a_check_that_fails_to_run_counts_nothing() {
    fn broken() -> bool {
        panic!("the check failed")
    }
    let checks = PasswordChecks::new(1);
    let l = Logins::new(LoginLimits {
        per_address: 1,
        per_name: 1,
        ..LoginLimits::default()
    });
    let ip = IpAddr::from([10, 0, 0, 1]);
    assert_eq!(caught(broken), Err(NoCheck::Failed));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    for _ in 0..2 {
        let r = l.check_in_turn(ip, Some("sam"), &checks, broken);
        assert_eq!(r, Err(LoginRefused::Busy));
        let r = rt.block_on(l.check_in_turn_async(ip, Some("sam"), &checks, broken));
        assert_eq!(r, Err(LoginRefused::Busy));
        let r = rt.block_on(l.check_in_turn_async(ip, None, &checks, broken));
        assert_eq!(r, Err(LoginRefused::Busy));
    }
    assert!(l.failures.lock_ok().is_empty(), "nothing stays counted");
    assert_eq!(checks.run_blocking(|| 1), Ok(1));
}

#[test]
fn two_parts_do_not_wait_for_each_other() {
    let wait = Duration::from_millis(50);
    let busy = Arc::new(PasswordChecks::new(1).with_wait(wait));
    let other = PasswordChecks::new(1).with_wait(wait);
    let (go, held) = hold_a_turn(&busy);
    assert_eq!(busy.run_blocking(|| 1), Err(NoCheck::Busy));
    assert_eq!(other.run_blocking(|| 2), Ok(2));
    go.send(()).unwrap();
    held.join().unwrap();
    assert_eq!(busy.run_blocking(|| 3), Ok(3));
}

/// More right logins at once from one address than its limit all get in: those over it wait
/// for the others' checks. (They were refused as too many tries.)
#[test]
fn right_logins_at_once_wait_for_each_other() {
    let l = Logins::new(LoginLimits {
        per_address: 2,
        ..LoginLimits::default()
    });
    let checks = PasswordChecks::new(4);
    let ip = IpAddr::from([10, 0, 0, 1]);
    let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let right = || {
        let n = now.fetch_add(1, Ordering::SeqCst) + 1;
        most.fetch_max(n, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(20));
        now.fetch_sub(1, Ordering::SeqCst);
        true
    };
    std::thread::scope(|s| {
        let threads: Vec<_> = (0..8)
            .map(|_| s.spawn(|| l.check_in_turn(ip, Some("sam"), &checks, right)))
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), Ok(()));
        }
    });
    assert!(most.load(Ordering::SeqCst) <= 2, "past the address's limit");
    assert!(l.failures.lock_ok().is_empty(), "nothing stays counted");
    assert_eq!(l.line.held(), 0);
    // From async code the same.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let one = || {
            l.check_in_turn_async(ip, Some("sam"), &checks, || {
                std::thread::sleep(Duration::from_millis(20));
                true
            })
        };
        let got = tokio::join!(one(), one(), one(), one());
        assert_eq!(got, (Ok(()), Ok(()), Ok(()), Ok(())));
    });
    assert!(l.failures.lock_ok().is_empty());
}

/// Wrong tries sent at once, more than the limit: those that waited are refused unchecked
/// once the checked ones have filled it.
#[test]
fn wrong_logins_at_once_still_lock_out() {
    let l = Logins::new(LoginLimits {
        per_address: 3,
        ..LoginLimits::default()
    });
    let checks = PasswordChecks::new(4);
    let ip = IpAddr::from([10, 0, 0, 1]);
    let checked = AtomicUsize::new(0);
    let wrong = || {
        checked.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(20));
        false
    };
    let got: Vec<_> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8)
            .map(|_| s.spawn(|| l.check_in_turn(ip, None, &checks, wrong)))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let many = got
        .iter()
        .filter(|r| **r == Err(LoginRefused::TooMany))
        .count();
    assert_eq!((checked.load(Ordering::SeqCst), many), (3, 5));
    // Locked out: the right one too, at once.
    assert_eq!(
        l.check_in_turn(ip, None, &checks, || true),
        Err(LoginRefused::TooMany)
    );
}

/// The wait for another try's check is bounded in time and in number, and another part's
/// sign-ins go on meanwhile.
#[test]
fn waiting_logins_are_bounded() {
    let wait = Duration::from_millis(500);
    let l = Logins::new(LoginLimits {
        per_address: 1,
        waiting: 1,
        ..LoginLimits::default()
    });
    let checks = PasswordChecks::new(4).with_wait(wait);
    let ip = IpAddr::from([10, 0, 0, 1]);
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (l, checks) = (&l, &checks);
    // (`move`: a failed assertion drops the sender, so the held check ends.)
    std::thread::scope(move |s| {
        let first = s.spawn(move || {
            l.check_in_turn(ip, None, checks, || {
                started_tx.send(()).unwrap();
                go_rx.recv().ok();
                true
            })
        });
        started_rx.recv().unwrap();
        let since = Instant::now();
        let second = s.spawn(move || l.check_in_turn(ip, None, checks, || true));
        while l.line.held() == 0 && !second.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        // One waits: another is refused without a wait, as one that may not wait is.
        assert_eq!(
            l.check_in_turn(ip, None, checks, || true),
            Err(LoginRefused::Busy)
        );
        assert_eq!(l.check(ip, || true), Err(LoginRefused::Busy));
        // Another address, and another part, aren't held up.
        assert_eq!(
            l.check_in_turn(IpAddr::from([10, 0, 0, 2]), None, checks, || true),
            Ok(())
        );
        let part = Logins::default();
        assert_eq!(
            part.check_in_turn(ip, None, &PasswordChecks::new(1), || true),
            Ok(())
        );
        // The one waiting is refused once its time is over.
        assert_eq!(second.join().unwrap(), Err(LoginRefused::Busy));
        assert!(since.elapsed() >= wait);
        assert_eq!(l.line.held(), 0);
        go_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Ok(()));
    });
    assert!(l.failures.lock_ok().is_empty(), "nothing stays counted");
}

/// A client gone before its turn came leaves nothing counted, nor a place in the line; one
/// gone during its check counts as a failure.
#[test]
fn a_login_given_up_counts_only_once_checked() {
    let checks = Arc::new(PasswordChecks::new(1));
    let l = Logins::default();
    let ip = IpAddr::from([10, 0, 0, 1]);
    let short = Duration::from_millis(20);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let (go, held) = hold_a_turn(&checks);
    rt.block_on(async {
        let login = l.check_in_turn_async(ip, None, &checks, || true);
        assert!(tokio::time::timeout(short, login).await.is_err());
    });
    assert!(l.failures.lock_ok().is_empty());
    go.send(()).unwrap();
    held.join().unwrap();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    rt.block_on(async {
        let login = l.check_in_turn_async(ip, None, &checks, move || {
            go_rx.recv().ok();
            true
        });
        assert!(tokio::time::timeout(short, login).await.is_err());
    });
    go_tx.send(()).unwrap();
    let f = l.failures.lock_ok();
    let t = &f[&Key::Addr(ip)];
    assert_eq!((t.failed.len(), t.checking), (1, 0));
}
