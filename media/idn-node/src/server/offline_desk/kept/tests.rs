use super::*;
use std::collections::BTreeSet;

const SOUND: &str = "01 Vox.wav";

fn item(id: &str, name: &str) -> Item {
    Item {
        id: id.into(),
        name: name.into(),
    }
}

/// A recording fetched into `root` before, whole, with a mix version and an edit list in
/// step with the library.
fn fetched(root: &Path, it: &Item) -> PathBuf {
    let dir = root.join(&it.name);
    it.note(&dir).unwrap();
    std::fs::create_dir_all(dir.join("more")).unwrap();
    for (f, b) in [
        (recording::SESSION, "{}"),
        (SOUND, "sound"),
        ("01 Vox.peaks", "peaks"),
        ("more/02 Keys.wav", "sound"),
        ("mix.radio.jsonl", "taken"),
        ("edit.cut.json", "taken"),
    ] {
        std::fs::write(dir.join(f), b).unwrap();
    }
    Puts::new(&dir);
    dir
}

/// [`make_room`] with what it said was kept, and the sends asked for.
fn room(root: &Path, it: &Item, send: &mut SendRest<'_>) -> (PathBuf, Vec<Left>, Vec<String>) {
    let mut asked = Vec::new();
    let (dir, kept) = make_room(
        root,
        it,
        &mut |d, id| {
            asked.push(id.to_owned());
            send(d, id)
        },
        &|_| {},
    )
    .unwrap();
    (dir, kept, asked)
}

fn away(_: &Path, _: &str) -> Result<(), String> {
    Err("the library is away".into())
}

/// Sends as the Node does, to a library that takes everything.
fn takes_all(dir: &Path, _: &str) -> Result<(), String> {
    Puts::begun(dir)
        .unwrap()
        .send(
            dir,
            &[],
            &BTreeSet::new(),
            &mut |_, _, _| Ok(None),
            &mut |_| Ok(None),
        )
        .map(drop)
}

#[test]
fn a_recording_with_nothing_unsent_makes_room() {
    let root = idn_common::testing::TempDir::new("idn-node-kept-none");
    let old = fetched(&root, &item("a", "Sunday"));
    let (dir, kept, asked) = room(&root, &item("b", "Monday"), &mut away);
    assert!(!old.exists() && kept.is_empty() && asked.is_empty());
    assert_eq!(dir, root.join("Monday"));
    assert_eq!(Item::of(&dir), Some(item("b", "Monday")));
}

/// Work the library doesn't have is sent before its folder is removed.
#[test]
fn unsent_work_is_sent_before_its_recording_is_removed() {
    let root = idn_common::testing::TempDir::new("idn-node-kept-sent");
    let old = fetched(&root, &item("a", "Sunday"));
    std::fs::write(old.join("mix.mine.jsonl"), "made here").unwrap();
    let mut got = Vec::new();
    let (_, kept, asked) = room(&root, &item("b", "Monday"), &mut |d, _| {
        Puts::begun(d)
            .unwrap()
            .send(
                d,
                &[],
                &BTreeSet::new(),
                &mut |f, b, _| {
                    got.push((f.to_owned(), b.unwrap().to_vec()));
                    Ok(None)
                },
                &mut |_| Ok(None),
            )
            .map(drop)
    });
    assert_eq!(asked, ["a"], "to the recording it is of");
    assert_eq!(got, [("mix.mine.jsonl".to_owned(), b"made here".to_vec())]);
    assert!(!old.exists() && kept.is_empty());
}

/// Work that can't be sent stays, without the sound, and is said; it goes when the library
/// takes it.
#[test]
fn unsent_work_that_can_not_be_sent_stays_without_the_sound() {
    let root = idn_common::testing::TempDir::new("idn-node-kept-stays");
    let old = fetched(&root, &item("a", "Sunday"));
    std::fs::write(old.join("mix.mine.jsonl"), "made here").unwrap();
    std::fs::write(old.join("edit.cut.json"), "changed here").unwrap();
    let b = item("b", "Monday");
    let (_, kept, _) = room(&root, &b, &mut away);
    let left = Left {
        recording: "Sunday".into(),
        folder: old.clone(),
        files: vec!["edit.cut.json".into(), "mix.mine.jsonl".into()],
    };
    assert_eq!(kept, std::slice::from_ref(&left));
    assert_eq!(left_in(&root, None), std::slice::from_ref(&left));
    assert!(left_in(&root, Some(&old)).is_empty(), "the running desk's");
    let read = |f: &str| std::fs::read_to_string(old.join(f)).unwrap();
    assert_eq!(read("mix.mine.jsonl"), "made here");
    assert_eq!(read("edit.cut.json"), "changed here");
    for f in [SOUND, "01 Vox.peaks", "more"] {
        assert!(!old.join(f).exists(), "{f}");
    }
    // Never taken for a whole copy.
    assert!(old.join(recording::LOCK).exists());
    // Again with the library still away: as it was. Then back: sent, and gone.
    assert_eq!(room(&root, &b, &mut away).1, std::slice::from_ref(&left));
    assert_eq!(read("mix.mine.jsonl"), "made here");
    let (_, kept, asked) = room(&root, &b, &mut takes_all);
    assert!(kept.is_empty() && !old.exists());
    assert_eq!(asked, ["a"]);
}

/// Not sent and no error either (a list open on another machine): it stays too.
#[test]
fn work_a_send_passed_over_stays() {
    let root = idn_common::testing::TempDir::new("idn-node-kept-passed");
    let old = fetched(&root, &item("a", "Sunday"));
    std::fs::write(old.join("edit.cut.json"), "changed here").unwrap();
    let (_, kept, _) = room(&root, &item("b", "Monday"), &mut |_, _| Ok(()));
    assert_eq!(kept.len(), 1);
    assert!(old.join("edit.cut.json").is_file());
}

/// Another recording that has the name now never goes on from the bytes of the one that
/// had it before.
#[test]
fn another_recording_of_the_same_name_starts_afresh() {
    let root = idn_common::testing::TempDir::new("idn-node-kept-name");
    let old = fetched(&root, &item("a", "Sunday"));
    let b = item("b", "Sunday");
    let (dir, kept, _) = room(&root, &b, &mut away);
    assert_eq!(dir, old);
    assert!(!dir.join(SOUND).exists() && kept.is_empty());
    assert_eq!(Item::of(&dir), Some(b));
    // With work not sent: that goes on beside it, still the first one's.
    std::fs::write(dir.join(recording::SESSION), "{}").unwrap();
    std::fs::write(dir.join(SOUND), "other sound").unwrap();
    Puts::new(&dir);
    std::fs::write(dir.join("mix.mine.jsonl"), "made here").unwrap();
    let c = item("c", "Sunday");
    let (dir, _, _) = room(&root, &c, &mut away);
    assert!(!dir.join(SOUND).exists() && !dir.join("mix.mine.jsonl").exists());
    let left = left_in(&root, None);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].folder, root.join("Sunday (2)"));
    assert_eq!(left[0].recording, "Sunday");
    assert_eq!(Item::of(&left[0].folder).unwrap().id, "b");
    // Opened again itself: its folder is found by what it is, whatever it is called.
    let (dir, _, asked) = room(&root, &item("b", "Sunday early"), &mut away);
    assert_eq!(dir, root.join("Sunday early"));
    assert!(asked.is_empty(), "its own work goes with its mirror");
    assert!(dir.join("mix.mine.jsonl").is_file());
    assert!(!root.join("Sunday (2)").exists() && !root.join("Sunday").exists());
}

/// The same recording keeps what is here.
#[test]
fn the_same_recording_goes_on_from_what_is_here() {
    let root = idn_common::testing::TempDir::new("idn-node-kept-same");
    let a = item("a", "Sunday");
    let old = fetched(&root, &a);
    let (dir, kept, asked) = room(&root, &a, &mut away);
    assert_eq!(dir, old);
    assert!(dir.join(SOUND).is_file() && kept.is_empty() && asked.is_empty());
}

/// A folder being sent, or that a desk starts or ends on, isn't discarded, nor is any other
/// asked for with it; once it is let go it is.
#[test]
fn a_folder_in_use_is_not_discarded() {
    let root = idn_common::testing::TempDir::new("idn-node-kept-in-use");
    let root = root.join("recordings");
    let [a, b] = [("a", "Sunday"), ("b", "Monday")].map(|(id, name)| {
        let dir = fetched(&root, &item(id, name));
        std::fs::write(dir.join("mix.mine.jsonl"), "made here").unwrap();
        dir
    });
    let in_use = InUse::default();
    let sunday = a.to_string_lossy().into_owned();
    // (Held twice, by the desk and by its mirror; by another spelling of its path too.)
    let desk = in_use.hold(&a);
    let mirror = in_use.hold(&root.join("Monday").join("..").join("Sunday"));
    let ask = |folder: Option<&str>| discard(&root, folder, None, &in_use).unwrap();
    assert!(ask(Some(&sunday)).is_none() && ask(None).is_none());
    drop(desk);
    assert!(ask(Some(&sunday)).is_none());
    assert!(a.join("mix.mine.jsonl").is_file() && b.join("mix.mine.jsonl").is_file());
    drop(mirror);
    let done = ask(Some(&sunday)).unwrap();
    assert!(done.failed.is_empty() && done.gone.len() == 1);
    assert_eq!(done.gone[0].recording, "Sunday");
    assert!(!a.exists() && b.is_dir());
}
