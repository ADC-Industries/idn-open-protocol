//! The library's files the switcher has loaded, held in their places: what an input is made
//! from (a file, a list's items, a slideshow's pictures, a title's) is played from the folder
//! of the library this machine's Node serves, and the library removes the file of an item it
//! has in its bucket when nothing uses it. It can't see the switcher open a file, so it is told
//! (its `hold` and `release`). (A list's next clip was gone when its turn came.)
//!
//! Looked at as the state changes, and every few seconds: each name an input uses has one hold,
//! released once no input uses it. The holds are the Node connection's: they end with it when
//! the switcher dies, and are taken again when it connects anew.

use super::library::{Own, on_this_machine};
use super::*;
use idn_common::code::{Code, Refusal};
use idn_open_protocol::node::{Node, Refused};
use idn_open_protocol::xml::Element;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// How often it is looked at with no change of the state.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// The least between two looks: a state that changes all the time isn't followed at each.
const LOOK_GAP: Duration = Duration::from_millis(500);

/// How long until a hold not given is asked for again (a file with no item, or not yet).
const TRY_AGAIN: Duration = Duration::from_secs(30);

/// What a hold is said to be for, with the item.
const WHY: &str = "the switcher has it loaded";

/// Puts a request to the library ([`ask_library`]).
type Ask<'a> = &'a dyn Fn(Value) -> Result<Value, Refusal>;

/// The holds there are.
#[derive(Default)]
pub(super) struct HeldFiles(Mutex<State>);

#[derive(Default)]
struct State {
    /// By the name an input uses.
    names: BTreeMap<String, Kept>,
    /// Holds no longer needed, not released yet.
    owed: Vec<String>,
    /// When a hold was last seen to be there still.
    checked: Option<Instant>,
}

#[derive(Default)]
struct Kept {
    held: Option<Held>,
    /// When a hold on its file was last asked for (`None`: its file wasn't there yet).
    tried: Option<Instant>,
}

struct Held {
    item: String,
    hold: String,
}

/// The folder of the library this machine's Node serves (`None`: it serves none).
pub(super) fn own_library(node: &Node) -> std::io::Result<Option<PathBuf>> {
    let media = node.request(Element::new("media"))?;
    let dir = media.attr("dir").filter(|d| !d.is_empty());
    Ok(dir
        .filter(|_| media.attr("library") == Some("true"))
        .map(PathBuf::from))
}

/// Puts the request `v` to the library this machine's Node serves.
pub(super) fn ask_library(node: &Node, v: &Value) -> Result<Value, Refusal> {
    let r = node
        .request(Element::new("library").with_attr("json", &v.to_string()))
        .map_err(|e| match Refused::of(&e) {
            Some(r) => r.code.why(&r.text),
            None => Code::NotRunning.why(e),
        })?;
    serde_json::from_str(r.attr("json").unwrap_or("null")).map_err(|e| Code::Internal.why(e))
}

/// The place of `file` in the library in `dir`, as the library names it; `None`: not in its
/// own folder (one of a folder indexed in place is never removed).
fn place_in(dir: &Path, file: &Path) -> Option<String> {
    let inside = |dir: &Path, file: &Path| -> Option<String> {
        let parts = file.strip_prefix(dir).ok()?.components();
        let parts: Vec<_> = parts.map(|c| c.as_os_str().to_string_lossy()).collect();
        (!parts.is_empty()).then(|| parts.join("/"))
    };
    inside(dir, file).or_else(|| inside(&dir.canonicalize().ok()?, &file.canonicalize().ok()?))
}

/// The id of the item the file at `place` is, or is in (a recording's track); `None`: of none.
fn item_at(place: &str, ask: Ask<'_>) -> Result<Option<String>, Refusal> {
    let id = |v: Value| match ask(v) {
        Ok(v) => Ok(v["id"].as_str().map(str::to_owned)),
        Err(e) if e.text == idn_library::NO_SUCH_ITEM => Ok(None),
        Err(e) => Err(e),
    };
    if let Some(own) = id(json!({"op": "file", "path": place}))? {
        return Ok(Some(own));
    }
    let mut parts = place.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(folder), Some(name), Some(_)) if folder == idn_library::recording::FOLDER => {
            id(json!({"op": "item", "path": format!("{folder}/{name}")}))
        }
        _ => Ok(None),
    }
}

/// Item `item` held.
fn take(item: String, ask: Ask<'_>) -> Result<Held, Refusal> {
    let v = ask(json!({"op": "hold", "id": item, "why": WHY}))?;
    let hold = v["hold"].as_str().map(str::to_owned);
    let hold = hold.ok_or_else(|| Code::Internal.why("its answer names no hold"))?;
    Ok(Held { item, hold })
}

/// Hold `hold` released: whether it was there.
fn release(hold: &str, ask: Ask<'_>) -> Result<bool, Refusal> {
    ask(json!({"op": "release", "hold": hold})).map(|v| v["released"] == true)
}

impl State {
    /// Releases what is owed, until the Node doesn't answer.
    fn pay(&mut self, ask: Ask<'_>) {
        while let Some(hold) = self.owed.last() {
            if release(hold, ask).is_err_and(|e| e.code == Code::NotRunning) {
                return;
            }
            self.owed.pop();
        }
    }

    /// Looks whether the holds are there still, by one taken anew for an old one: with a new
    /// connection to the Node, or its library opened again, all are gone, and to be taken again.
    fn check(&mut self, ask: Ask<'_>) {
        if self.checked.is_some_and(|t| t.elapsed() < LOOK_EVERY) {
            return;
        }
        self.checked = Some(Instant::now());
        let some = self.names.iter().find(|(_, k)| k.held.is_some());
        let Some(name) = some.map(|(n, _)| n.clone()) else {
            return;
        };
        let Some(old) = self.names.get_mut(&name).and_then(|k| k.held.take()) else {
            return;
        };
        // (The new one first: the file is held all the time. One that can't be asked for now
        // stays as it is.)
        let mut lost = false;
        let new = match take(old.item.clone(), ask) {
            Err(e) if e.code == Code::NotRunning => Some(old),
            taken => {
                match release(&old.hold, ask) {
                    Ok(there) => lost = !there,
                    Err(_) => self.owed.push(old.hold),
                }
                taken.ok()
            }
        };
        if lost {
            for k in self.names.values_mut() {
                *k = Kept::default();
            }
        }
        if let Some(k) = self.names.get_mut(&name) {
            k.held = new;
        }
    }
}

impl HeldFiles {
    /// Holds the files of the names `used`, those of the library in `dir`, and releases those
    /// of the names used no more. `here`: the file a name stands for, on this machine now;
    /// `go_on`: asked before each name.
    fn look(
        &self,
        used: &BTreeSet<String>,
        dir: &Path,
        here: &dyn Fn(&str) -> Option<PathBuf>,
        ask: Ask<'_>,
        go_on: &dyn Fn() -> bool,
    ) {
        let mut st = self.0.lock_ok();
        let st = &mut *st;
        let owed = &mut st.owed;
        st.names.retain(|name, k| {
            let stays = used.contains(name);
            if !stays {
                owed.extend(k.held.take().map(|h| h.hold));
            }
            stays
        });
        st.pay(ask);
        st.check(ask);
        for name in used {
            if !go_on() {
                return;
            }
            let k = st.names.entry(name.clone()).or_default();
            if k.held.is_some() || k.tried.is_some_and(|t| t.elapsed() < TRY_AGAIN) {
                continue;
            }
            let Some(file) = here(name).filter(|f| f.is_file()) else {
                k.tried = None;
                continue;
            };
            let first = k.tried.replace(Instant::now()).is_none();
            let Some(place) = place_in(dir, &file) else {
                continue;
            };
            let item = item_at(&place, ask);
            match item.and_then(|id| id.map(|id| take(id, ask)).transpose()) {
                Ok(held) => k.held = held,
                Err(e) if first => idn_open_protocol::log::log(&format!(
                    "switcher: {name}: the library doesn't hold its file ({e}): it may be removed \
                     from this machine once it is in the bucket; asked again"
                )),
                Err(_) => {}
            }
        }
    }

    /// Every hold there is, to be released: there are none any more.
    fn all(&mut self) -> Vec<String> {
        let st = std::mem::take(&mut *self.0.lock_ok());
        let held = st.names.into_values().filter_map(|k| k.held);
        st.owed.into_iter().chain(held.map(|h| h.hold)).collect()
    }
}

impl MediaFiles {
    /// What the library this machine's Node serves has for `item`, a `library:` name without
    /// its beginning.
    pub(super) fn own_item(&self, item: &str) -> Own {
        let Some(node) = self.node.get() else {
            return Own::Nothing;
        };
        match own_library(node) {
            Ok(Some(dir)) => on_this_machine(&dir, item, &|v| ask_library(node, &v)),
            _ => Own::Nothing,
        }
    }

    /// One look at the holds on the library's files ([`HeldFiles`]), `used` being the names the
    /// inputs use. Nothing with no Node, or one that doesn't answer.
    fn hold_used(&self, used: &BTreeSet<String>, go_on: &dyn Fn() -> bool) {
        let Some(node) = self.node.get() else {
            return;
        };
        match own_library(node) {
            Ok(Some(dir)) => {
                let here = |name: &str| self.file_here(name);
                let ask = |v: Value| ask_library(node, &v);
                self.held.look(used, &dir, &here, &ask, go_on);
            }
            // (No library there now: no holds either.)
            Ok(None) => *self.held.0.lock_ok() = State::default(),
            Err(_) => {}
        }
    }
}

impl Drop for MediaFiles {
    /// The holds end with the switcher, not only with its connection: a program it runs in may
    /// keep that.
    fn drop(&mut self) {
        let holds = self.held.all();
        let Some(node) = self.node.get().filter(|_| !holds.is_empty()).cloned() else {
            return;
        };
        // (On a thread of its own: a Node that hangs doesn't hold up the end.)
        let _ = std::thread::Builder::new()
            .name("idn-switcher-release".into())
            .spawn(move || {
                let ask = |v: Value| ask_library(&node, &v);
                for hold in holds {
                    if release(&hold, &ask).is_err_and(|e| e.code == Code::NotRunning) {
                        return;
                    }
                }
            });
    }
}

impl Service {
    /// The names of the files the inputs are made from, those still to be made too.
    fn names_used(&self) -> BTreeSet<String> {
        let st = self.sw.state_to_keep();
        let mut used = BTreeSet::new();
        for i in st["inputs"].as_array().into_iter().flatten() {
            let Some(x) = self.saved_input(&st, i) else {
                continue;
            };
            let (opened, looked_up) = MediaFiles::names_in(&x);
            let all = opened.into_iter().chain(looked_up);
            used.extend(all.filter(|n| !n.contains("://")).map(str::to_owned));
        }
        used
    }

    /// Keeps the library's files the switcher has loaded held in their places
    /// ([`HeldFiles`]).
    pub(super) fn keep_files_held(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the switcher's holds on the library's files";
        let mut version = 0;
        self.keep_thread(
            "idn-switcher-held",
            "library",
            what,
            move |service, rounds| {
                while let Some(api) = service.upgrade() {
                    let files = api.media.files.clone();
                    let used = files.node.get().map(|_| api.names_used());
                    // (The service isn't held while the library is waited for.)
                    drop(api);
                    if let Some(used) = used {
                        files.hold_used(&used, &|| service.strong_count() > 0);
                    }
                    drop(files);
                    rounds.done();
                    std::thread::sleep(LOOK_GAP);
                    let Some(v) = wait_change_weak(service, version, LOOK_EVERY) else {
                        return;
                    };
                    version = v;
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_library::server::LibraryServer;

    /// The library in `dir` with a clip and a recording, asked as the Node asks it for the
    /// program connected as 7.
    fn library(dir: &Path) -> Arc<LibraryServer> {
        std::fs::create_dir_all(dir.join("Recordings/Sunday")).unwrap();
        std::fs::write(dir.join("a.mp4"), b"a video").unwrap();
        std::fs::write(dir.join("Recordings/Sunday/session.json"), b"{}").unwrap();
        std::fs::write(dir.join("Recordings/Sunday/01 Vox.wav"), b"sound").unwrap();
        LibraryServer::open(dir, "Lib").unwrap()
    }

    fn names(all: &[&str]) -> BTreeSet<String> {
        all.iter().map(|n| (*n).to_owned()).collect()
    }

    /// A file is held while a name in use stands for it, one of a recording by the recording,
    /// and no longer; one that is no item isn't.
    #[test]
    fn a_file_in_use_is_held_until_it_is_not() {
        let base = idn_common::testing::TempDir::new("switcher-held");
        let dir = base.join("media");
        let lib = library(&dir);
        std::fs::write(dir.join("later.mp4"), b"not in the index yet").unwrap();
        let held = HeldFiles::default();
        let ask = |v: Value| lib.local_of(7, &v).map_err(Refusal::from);
        let here = |n: &str| Some(dir.join(n));
        let look = |used: &[&str]| held.look(&names(used), &dir, &here, &ask, &|| true);
        let holds = |path: &str| {
            let it = lib.item(&lib.id_of(path).unwrap()).unwrap();
            it.held_by.len()
        };
        look(&[
            "a.mp4",
            "Recordings/Sunday/01 Vox.wav",
            "later.mp4",
            "none.mp4",
        ]);
        assert_eq!((holds("a.mp4"), holds("Recordings/Sunday")), (1, 1));
        look(&["a.mp4", "Recordings/Sunday/01 Vox.wav"]);
        assert_eq!((holds("a.mp4"), holds("Recordings/Sunday")), (1, 1));
        look(&["a.mp4"]);
        assert_eq!((holds("a.mp4"), holds("Recordings/Sunday")), (1, 0));
        look(&[]);
        assert_eq!(holds("a.mp4"), 0);
    }

    /// Holds that ended with the connection to the Node are taken again; one that can't be
    /// released now is later; what is left is given up at the end.
    #[test]
    fn holds_lost_are_taken_again_and_one_owed_is_released_later() {
        let base = idn_common::testing::TempDir::new("switcher-held-again");
        let dir = base.join("media");
        let lib = library(&dir);
        let mut held = HeldFiles::default();
        let away = std::cell::Cell::new(false);
        let ask = |v: Value| match away.get() {
            true => Err(Code::NotRunning.why("away")),
            false => lib.local_of(7, &v).map_err(Refusal::from),
        };
        let here = |n: &str| Some(dir.join(n));
        let holds = || {
            let of = |p: &str| lib.item(&lib.id_of(p).unwrap()).unwrap().held_by.len();
            (of("a.mp4"), of("Recordings/Sunday"))
        };
        let both = names(&["a.mp4", "Recordings/Sunday/01 Vox.wav"]);
        held.look(&both, &dir, &here, &ask, &|| true);
        assert_eq!(holds(), (1, 1));
        lib.program_gone(7);
        assert_eq!(holds(), (0, 0));
        held.0.lock_ok().checked = None;
        held.look(&both, &dir, &here, &ask, &|| true);
        assert_eq!(holds(), (1, 1));

        away.set(true);
        held.look(&names(&["a.mp4"]), &dir, &here, &ask, &|| true);
        assert_eq!(holds(), (1, 1));
        away.set(false);
        held.look(&names(&["a.mp4"]), &dir, &here, &ask, &|| true);
        assert_eq!(holds(), (1, 0));
        for hold in held.all() {
            assert!(release(&hold, &ask).unwrap());
        }
        assert_eq!(holds(), (0, 0));
    }

    /// A file's place in the library, whichever way its folder is named; none outside it.
    #[test]
    fn a_files_place_is_the_librarys_own_name_for_it() {
        let base = idn_common::testing::TempDir::new("switcher-held-place");
        let dir = base.join("media");
        std::fs::create_dir_all(dir.join("co")).unwrap();
        std::fs::write(dir.join("co/a.mp4"), b"a").unwrap();
        std::fs::write(base.join("b.mp4"), b"b").unwrap();
        let file = dir.join("co/a.mp4");
        assert_eq!(place_in(&dir, &file).as_deref(), Some("co/a.mp4"));
        let full = file.canonicalize().unwrap();
        assert_eq!(place_in(&dir, &full).as_deref(), Some("co/a.mp4"));
        assert_eq!(place_in(&dir, &base.join("b.mp4")), None);
    }
}
