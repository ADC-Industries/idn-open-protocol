use super::*;
use crate::plugins::tests::{chain, insert};

/// A thread's sound in plugin `plugin` of chain `chain`.
fn audio(chain: u32, plugin: usize) -> Running {
    Running {
        chain,
        plugin: Some(plugin),
        main: false,
    }
}

/// Chains as built.
fn built_with(chains: &[(u32, Vec<Insert>)]) -> BTreeMap<u32, Built> {
    chains
        .iter()
        .map(|(id, ins)| (*id, chain(ins.clone())))
        .collect()
}

/// The chains wanted, as built.
fn want_of(built: &BTreeMap<u32, Built>) -> BTreeMap<u32, (u16, Vec<Insert>)> {
    built
        .iter()
        .map(|(&id, b)| (id, (b.channels, b.inserts.clone())))
        .collect()
}

/// A crash while one plugin processed sound sets that plugin aside
/// (bypassed), not its chain's others nor other chains.
#[test]
fn a_crash_while_one_plugin_processed_sets_only_that_one_aside() {
    let built = built_with(&[
        (
            3,
            vec![
                insert("clap:/eq#e", "", false),
                insert("clap:/rev#r", "", false),
            ],
        ),
        (5, vec![insert("clap:/comp#c", "", false)]),
    ]);
    let mut blame = Blame::default();
    let now = std::time::Instant::now();
    let (chain, b) = blame
        .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
        .expect("blamed");
    assert_eq!((chain, b.key.as_str(), b.nth), (3, "clap:/rev#r", 0));
    let mut want = want_of(&built);
    let notes = blame.apply_to(&mut want);
    assert!(want[&3].1[1].bypass, "the one that crashed: bypassed");
    assert!(
        !want[&3].1[0].bypass && !want[&5].1[0].bypass,
        "the others run"
    );
    assert_eq!(notes.len(), 1);
    let note = &notes[&(3, 1)];
    assert!(note.why.contains("clap:/rev#r"), "{notes:?}");
    assert_eq!(note.place.as_ref().map(|p| p.index), Some(1));
}

/// A crash that can't be tied to one plugin's sound blames none (it counts toward
/// giving up, as before).
#[test]
fn a_crash_not_tied_to_one_plugin_blames_none() {
    let built = built_with(&[
        (3, vec![insert("clap:/a#x", "", false)]),
        (5, vec![insert("clap:/b#y", "", false)]),
    ]);
    let mut blame = Blame::default();
    let now = std::time::Instant::now();
    let w = CRASH_WINDOW;
    // Nothing noted (no shared memory, or between blocks).
    assert_eq!(blame.crashed(&[], &built, now, w), None);
    // A plugin's window, loading or saving: the chain's main thread.
    let main = Running {
        chain: 3,
        plugin: Some(0),
        main: true,
    };
    assert_eq!(blame.crashed(&[main], &built, now, w), None);
    // One chain's sound and another's window at once.
    assert_eq!(blame.crashed(&[audio(5, 0), main], &built, now, w), None);
    // A chain's processors being replaced (no one plugin), or a chain not built.
    let swap = Running {
        chain: 3,
        plugin: None,
        main: false,
    };
    assert_eq!(blame.crashed(&[swap], &built, now, w), None);
    assert_eq!(blame.crashed(&[audio(9, 0)], &built, now, w), None);
    assert!(blame.blamed.is_empty());
}

/// Several plugins processing at once: not told apart by one crash; the one that was
/// processing at the crash before too (within the window) is blamed.
#[test]
fn several_processing_at_once_blame_the_one_in_both_crashes() {
    let built = built_with(&[
        (1, vec![insert("clap:/a#x", "", false)]),
        (2, vec![insert("clap:/b#y", "", false)]),
        (3, vec![insert("clap:/c#z", "", false)]),
    ]);
    let w = CRASH_WINDOW;
    let t0 = std::time::Instant::now();
    let mut blame = Blame::default();
    assert_eq!(
        blame.crashed(&[audio(1, 0), audio(2, 0)], &built, t0, w),
        None
    );
    let later = t0 + Duration::from_secs(5);
    let (chain, b) = blame
        .crashed(&[audio(2, 0), audio(3, 0)], &built, later, w)
        .expect("the one in both");
    assert_eq!((chain, b.key.as_str()), (2, "clap:/b#y"));
    // Suspects older than the window don't count.
    let mut blame = Blame::default();
    assert_eq!(
        blame.crashed(&[audio(1, 0), audio(2, 0)], &built, t0, w),
        None
    );
    let too_late = t0 + w + Duration::from_secs(1);
    assert_eq!(
        blame.crashed(&[audio(2, 0), audio(3, 0)], &built, too_late, w),
        None
    );
}

/// A blamed plugin stays set aside while others are added around it; bypassing it
/// (and back) or removing it lets it go.
#[test]
fn a_blame_lasts_until_the_plugin_is_removed_or_bypassed_and_back() {
    let built = built_with(&[(
        3,
        vec![
            insert("clap:/a#x", "", false),
            insert("clap:/b#y", "", false),
        ],
    )]);
    let now = std::time::Instant::now();
    let mut blame = Blame::default();
    blame
        .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
        .expect("blamed");
    // Another plugin added before it: still the one set aside.
    let mut want = want_of(&built);
    want.get_mut(&3)
        .unwrap()
        .1
        .insert(0, insert("clap:/n#w", "", false));
    let notes = blame.apply_to(&mut want);
    assert!(want[&3].1[2].bypass);
    assert!(!want[&3].1[0].bypass && !want[&3].1[1].bypass);
    assert!(notes.contains_key(&(3, 2)), "its place now");
    // Bypassed by the strip itself: let go of; turned on again, it runs.
    let mut want = want_of(&built);
    want.get_mut(&3).unwrap().1[1].bypass = true;
    assert!(blame.apply_to(&mut want).is_empty());
    let mut want = want_of(&built);
    assert!(blame.apply_to(&mut want).is_empty());
    assert!(!want[&3].1[1].bypass);
    // Removed: let go of.
    blame
        .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
        .expect("blamed again");
    let mut want = want_of(&built);
    want.get_mut(&3).unwrap().1.remove(1);
    assert!(blame.apply_to(&mut want).is_empty());
    assert!(blame.blamed.is_empty());
}
