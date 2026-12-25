//! The list of storage locations a program keeps ([`Locations`]), in one file of its state
//! folder ([`FILE`]). What may be shown stands in it as it is; the settings with the sign-in
//! are sealed with this machine's key ([`crate::Sealed`]), so the file is of no use on
//! another machine (a recovery file is, [`crate::recovery`]).

use crate::location::{Location, is_guest, overlaid, remote_changed, set_scope};
use crate::{Scope, Sealed};
use idn_common::code::Code;
use idn_common::fsutil::{Saved, read_saved};
use idn_common::sync::LockOk as _;
use idn_rclone::Allowed;
use idn_rclone::place::{Trouble, told};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The list's file.
pub const FILE: &str = "storage-locations.json";

/// A location of the list, as it can be listed even when its sign-in can't be opened.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub id: String,
    pub name: String,
    pub scope: Scope,
    /// Its kind's name (`folder`, `s3`…).
    pub kind: String,
    /// [`Location::public_json`].
    pub public: Value,
    /// The site that gave it to this machine; `None`: this machine's own.
    pub site: Option<String>,
    /// It whole, or why its sign-in can't be opened here (the list was copied from another
    /// machine, or this one's key is gone): it is entered again then.
    pub location: Result<Location, String>,
}

impl Listed {
    /// The settings of its place ([`idn_rclone::Remote::to_json`]), sign-in too, once `change`
    /// is made to it ([`Location::changed`]). Of one whose sign-in can't be opened here, only
    /// what is known of it and what `change` gives is there.
    pub fn remote_after(&self, change: &Value) -> Result<Value, String> {
        match &self.location {
            Ok(old) => Ok(old.changed(change)?.remote.to_json()),
            Err(_) => remote_changed(&known(self), &self.public["remote"], &change["remote"]),
        }
    }
}

/// What became of the locations a site gave ([`Locations::take_site`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Taken {
    /// Whether the list changed.
    pub changed: bool,
    /// The ids of those not taken: a location of this machine's own has that id, and stays.
    pub own: Vec<String>,
}

type Changed = Arc<dyn Fn() + Send + Sync>;

/// The list, kept in its file at every change.
pub struct Locations {
    dir: PathBuf,
    state: Mutex<State>,
    changed: Mutex<Vec<Changed>>,
}

struct State {
    list: Vec<Listed>,
    generation: u64,
    /// The file is there and couldn't be read, when last tried: the list isn't known (empty
    /// here), and nothing is saved over it.
    unread: Option<Instant>,
}

/// How long after a file that couldn't be read a look at the list tries it again.
const READ_AGAIN: Duration = Duration::from_secs(5);

/// The list in the state folder `dir`; a damaged file is set aside, and none known. The
/// error: the file can't be read now, and stays as it is.
fn read_list(dir: &Path) -> Result<Vec<Listed>, String> {
    let path = dir.join(FILE);
    let saved = match read_saved(&path, |b| serde_json::from_slice::<Value>(b).ok()) {
        Saved::Read(v) => v.unwrap_or_default(),
        Saved::Unread(e) => return Err(e),
        Saved::Damaged(e) => {
            idn_open_protocol::log::log(&format!("storage locations: {e}: none known"));
            Value::Null
        }
    };
    let entries = saved["locations"].as_array().cloned().unwrap_or_default();
    // (The key is made by the first sealing, not by a look at an empty list.)
    let key = match entries.is_empty() {
        true => Err(String::new()),
        false => Sealed::new(dir).map_err(|e| e.to_string()),
    };
    Ok(entries.iter().filter_map(|v| read_entry(v, &key)).collect())
}

impl State {
    /// The file that couldn't be read tried again, its list taken up when it can.
    fn read_again(&mut self, dir: &Path) -> Result<(), String> {
        if self.unread.is_none() {
            return Ok(());
        }
        match read_list(dir) {
            Ok(list) => {
                self.list = list;
                self.generation += 1;
                self.unread = None;
                Ok(())
            }
            Err(e) => {
                self.unread = Some(Instant::now());
                Err(e)
            }
        }
    }
}

impl Locations {
    /// The list kept in the state folder `dir` (empty when there is none yet: nothing is
    /// made there before the first is added). A file that can't be read now stays as it is:
    /// none are known until it can (looks at the list try it again), and a change is refused.
    pub fn load(dir: &Path) -> Locations {
        let (list, unread) = match read_list(dir) {
            Ok(list) => (list, None),
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "storage locations: {e}: none known until it can be read"
                ));
                (Vec::new(), Some(Instant::now()))
            }
        };
        Locations {
            dir: dir.to_owned(),
            state: Mutex::new(State {
                list,
                generation: 0,
                unread,
            }),
            changed: Mutex::new(Vec::new()),
        }
    }

    /// The list to look at; a file that couldn't be read is tried again now and then, and
    /// its list, taken up, told of as a change.
    fn look(&self) -> MutexGuard<'_, State> {
        let mut st = self.state.lock_ok();
        // (A failure was said when it was loaded.)
        if st.unread.is_some_and(|t| t.elapsed() >= READ_AGAIN) && st.read_again(&self.dir).is_ok()
        {
            // (Not on this thread: who only looks may hold what a callback waits for.)
            let told = self.changed.lock_ok().clone();
            let started = std::thread::Builder::new()
                .name("idn-storage-told".into())
                .spawn(move || told.iter().for_each(|f| f()));
            if let Err(e) = started {
                idn_open_protocol::log::log(&format!(
                    "storage locations: read again, but nobody could be told: {e}"
                ));
            }
        }
        st
    }

    /// All of them, in the order they were added.
    pub fn list(&self) -> Vec<Listed> {
        self.look().list.clone()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.look().list.is_empty()
    }

    /// The one with id `id`, listed.
    pub fn listed(&self, id: &str) -> Option<Listed> {
        self.look().list.iter().find(|l| l.id == id).cloned()
    }

    /// The location `id` with its sign-in. The error: there is none
    /// ([`io::ErrorKind::NotFound`]), or its sign-in can't be opened
    /// ([`Trouble::Refused`]).
    pub fn get(&self, id: &str) -> io::Result<Location> {
        let l = self.listed(id).ok_or_else(|| none(id))?;
        l.location
            .map_err(|e| told(Trouble::Refused, format!("{}: {e}", l.name)))
    }

    /// Counts the changes of the list: a user that kept the number it opened with sees that
    /// it is to open again ([`crate::Opened::stale`] looks at its own location only).
    pub fn generation(&self) -> u64 {
        self.look().generation
    }

    /// `f` called after every change of the list, with nothing of it locked: on the thread
    /// that made the change, or on one of its own when a list that couldn't be read is known
    /// again.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.changed.lock_ok().push(Arc::new(f));
    }

    /// `location` added. The error: its settings can't be used, or its name or its id is
    /// another's.
    pub fn add(&self, location: Location) -> io::Result<()> {
        location.check()?;
        self.edit(|list| {
            if list.iter().any(|l| l.id == location.id) {
                return Err(taken("id: already in the list"));
            }
            free_name(list, &location.name, &location.id)?;
            list.push(whole(location, None));
            Ok(true)
        })
    }

    /// `location` added, or put in the place of the one with its id: for one read from a
    /// recovery file, which the settings naming it know by its id. (Never of one a site gave.)
    pub fn put(&self, location: Location) -> io::Result<()> {
        location.check()?;
        self.edit(|list| {
            let new = whole(location, None);
            match list.iter_mut().find(|l| l.id == new.id) {
                Some(l) if *l == new => return Ok(false),
                Some(l) if l.site.is_some() => {
                    return Err(Code::Conflict.io_as(
                        io::ErrorKind::PermissionDenied,
                        "it is the site's: set at the Site Manager",
                    ));
                }
                Some(l) => *l = new,
                None => list.push(new),
            }
            Ok(true)
        })
    }

    /// The location `id` changed as [`Location::changed`] does. One whose sign-in can't be
    /// opened here needs it given again. The location as it is now.
    pub fn change(&self, id: &str, change: &Value) -> io::Result<Location> {
        self.change_allowed(id, change, &Allowed::ANY)
    }

    /// [`Locations::change`] for a caller that may name only the places `by` allows: a change
    /// of where the location is to another place is refused.
    pub fn change_allowed(
        &self,
        id: &str,
        change: &Value,
        by: &Allowed<'_>,
    ) -> io::Result<Location> {
        let mut now = None;
        self.edit(|list| {
            let l = list.iter().find(|l| l.id == id).ok_or_else(|| none(id))?;
            let new = match &l.location {
                Ok(old) => old.changed(change),
                Err(_) => without_sign_in(l, change),
            }
            .map_err(idn_common::err::invalid_input)?;
            if !l.location.as_ref().is_ok_and(|o| o.remote == new.remote) {
                new.remote.allowed(by)?;
            }
            free_name(list, &new.name, id)?;
            now = Some(new.clone());
            for l in list.iter_mut().filter(|l| l.id == id) {
                *l = whole(new.clone(), l.site.clone());
            }
            Ok(true)
        })?;
        now.ok_or_else(|| none(id))
    }

    /// The location `id` removed from the list (nothing in the place it names is touched),
    /// refused while `used_by` names anybody: the error says who.
    pub fn remove(&self, id: &str, used_by: &[String]) -> io::Result<()> {
        self.edit(|list| {
            let at = list
                .iter()
                .position(|l| l.id == id)
                .ok_or_else(|| none(id))?;
            if !used_by.is_empty() {
                return Err(taken(format!(
                    "{} is in use by: {}",
                    list[at].name,
                    used_by.join(", ")
                )));
            }
            list.remove(at);
            Ok(true)
        })
    }

    /// The site `site` gives this machine `given`, and says it keeps those with an id in
    /// `keep` as it has them: any other a site gave is gone. This machine's own stay, also
    /// where one given has the id of one: that one isn't taken ([`Taken::own`]).
    pub fn take_site(
        &self,
        site: &str,
        given: Vec<Location>,
        keep: &[String],
    ) -> io::Result<Taken> {
        for l in &given {
            l.check()?;
        }
        let mut taken = Taken::default();
        self.edit(|list| {
            let before = list.clone();
            list.retain(|l| {
                l.site.is_none()
                    || given.iter().any(|g| g.id == l.id)
                    || (l.site.as_deref() == Some(site) && keep.contains(&l.id))
            });
            for g in given {
                let new = whole(g, Some(site.to_owned()));
                match list.iter_mut().find(|l| l.id == new.id) {
                    Some(l) if l.site.is_none() => taken.own.push(new.id),
                    Some(l) => *l = new,
                    None => list.push(new),
                }
            }
            taken.changed = *list != before;
            Ok(taken.changed)
        })?;
        Ok(taken)
    }

    /// Every location a site gave gone (the machine left it).
    pub fn forget_site(&self) -> io::Result<()> {
        self.edit(|list| {
            let n = list.len();
            list.retain(|l| l.site.is_none());
            Ok(list.len() != n)
        })
    }

    /// The list changed by `f` (`false` from it: not after all), saved, then told of. On an
    /// error it is as it was.
    fn edit(&self, f: impl FnOnce(&mut Vec<Listed>) -> io::Result<bool>) -> io::Result<()> {
        let (taken_up, edited) = {
            let mut st = self.state.lock_ok();
            let unread = st.unread.is_some();
            st.read_again(&self.dir).map_err(|e| {
                Code::Busy.io(format_args!(
                    "the storage locations can't be read now, so nothing is changed: {e}"
                ))
            })?;
            (unread, self.edit_in(&mut st, f))
        };
        // (Known again is a change too, whatever became of this one.)
        if taken_up || matches!(edited, Ok(true)) {
            let told: Vec<Changed> = self.changed.lock_ok().clone();
            for f in told {
                f();
            }
        }
        edited.map(|_| ())
    }

    /// The list of `st` changed by `f` and saved; whether it was.
    fn edit_in(
        &self,
        st: &mut State,
        f: impl FnOnce(&mut Vec<Listed>) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let mut list = st.list.clone();
        if !f(&mut list)? {
            return Ok(false);
        }
        self.save(&list, &st.list)?;
        st.list = list;
        st.generation += 1;
        Ok(true)
    }

    /// `list` written; one that can't be opened keeps the sealed text the file has for it.
    fn save(&self, list: &[Listed], before: &[Listed]) -> io::Result<()> {
        let path = self.dir.join(FILE);
        let old: Value = match before.iter().any(|l| l.location.is_err()) {
            true => serde_json::from_slice(&std::fs::read(&path)?)
                .map_err(|e| idn_common::err::invalid_data(format!("{}: {e}", path.display())))?,
            false => Value::Null,
        };
        let key = Sealed::new(&self.dir)?;
        let entries: Vec<Value> = list
            .iter()
            .map(|l| {
                let sealed = match &l.location {
                    Ok(l) => json!(key.seal(l.remote.to_json().to_string().as_bytes())),
                    Err(_) => old["locations"]
                        .as_array()
                        .and_then(|a| a.iter().find(|o| o["id"] == l.id.as_str()))
                        .map_or(Value::Null, |o| o["sealed"].clone()),
                };
                let mut v = l.public.clone();
                v["sealed"] = sealed;
                if let Some(s) = &l.site {
                    v["site"] = json!(s);
                }
                v
            })
            .collect();
        std::fs::create_dir_all(&self.dir)?;
        let text = serde_json::to_vec_pretty(&json!({ "locations": entries }))
            .map_err(idn_common::err::other)?;
        idn_common::fsutil::write_private(&path, &text)
    }
}

fn none(id: &str) -> io::Error {
    Code::NotFound.io(format_args!("no storage location {id:?}"))
}

/// A name or an id that is another's, or a location something uses.
fn taken(why: impl std::fmt::Display) -> io::Error {
    Code::InUse.io_as(io::ErrorKind::InvalidInput, why)
}

/// An error when another location than `id` has the name `name`.
fn free_name(list: &[Listed], name: &str, id: &str) -> io::Result<()> {
    let same = |l: &&Listed| l.id != id && l.name.to_lowercase() == name.to_lowercase();
    match list.iter().find(same) {
        Some(l) => Err(taken(format!(
            "name: another storage location is called {}",
            l.name
        ))),
        None => Ok(()),
    }
}

fn whole(l: Location, site: Option<String>) -> Listed {
    Listed {
        id: l.id.clone(),
        name: l.name.clone(),
        scope: l.scope.clone(),
        kind: l.remote.kind().to_owned(),
        public: l.public_json(),
        site,
        location: Ok(l),
    }
}

/// An entry of the file; `None` for what is no location at all.
fn read_entry(v: &Value, key: &Result<Sealed, String>) -> Option<Listed> {
    let mut public = v.clone();
    let m = public.as_object_mut()?;
    let sealed = m.remove("sealed").unwrap_or_default();
    let site = m.remove("site").and_then(|s| s.as_str().map(str::to_owned));
    let opened = || -> Result<Location, String> {
        let key = key.as_ref().map_err(String::clone)?;
        let plain = key
            .open(sealed.as_str().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        let mut full = public.clone();
        full["remote"] = serde_json::from_slice(&plain).map_err(|_| "not a sign-in".to_owned())?;
        Location::from_json(&full)
    };
    // (A folder has no sign-in to lose: all of it is shown.)
    let location = match public["remote"]["kind"] == "folder" {
        true => Location::from_json(&public),
        false => opened(),
    };
    Some(Listed {
        id: public["id"].as_str().filter(|i| !i.is_empty())?.to_owned(),
        name: public["name"].as_str().unwrap_or("").to_owned(),
        scope: match public["machine"].as_str() {
            Some(m) => Scope::Machine(m.to_owned()),
            None => Scope::Site,
        },
        kind: public["remote"]["kind"].as_str().unwrap_or("").to_owned(),
        site,
        location,
        public,
    })
}

/// What is known of the place's settings of `l`, whose sign-in can't be opened here.
fn known(l: &Listed) -> Value {
    let mut remote = l.public["remote"].clone();
    if let Some(r) = remote.as_object_mut() {
        // (Cut short or only said to be there: no value of theirs.)
        for k in ["access_key", "service_account", "signed_in", "client_email"] {
            r.remove(k);
        }
        if l.kind == "rclone" {
            r.remove("fs");
        }
    }
    remote
}

/// The location `l`, whose sign-in can't be opened, with `change`'s fields: what is shown of
/// it is all there is to start from, so the change brings the sign-in.
fn without_sign_in(l: &Listed, change: &Value) -> Result<Location, String> {
    let new = &change["remote"];
    let same_kind = new["kind"].is_null() || new["kind"] == l.kind.as_str();
    let guest = new["user"].as_str().is_some_and(is_guest);
    if l.kind == "smb" && same_kind && new["pass"].is_null() && !guest {
        return Err("remote: pass: needed again (it can't be opened on this machine)".into());
    }
    let mut full = l.public.clone();
    full["remote"] = known(l);
    set_scope(&mut full, &l.scope);
    overlaid(&full, &l.public, change)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SITE_MANAGER;
    use idn_common::testing::TempDir;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn store(name: &str) -> Location {
        Location::from_call(
            &json!({"name": name, "remote": {"kind": "s3", "endpoint": "https://s3.lan",
                "access_key": "AKIDEXAMPLE1234", "secret_key": "the-secret-key",
                "bucket": "idn"}}),
            SITE_MANAGER,
        )
        .unwrap()
    }

    #[test]
    fn kept_sealed_and_read_back() {
        let d = TempDir::new("locations");
        let l = Locations::load(&d);
        assert!(l.is_empty());
        assert!(
            std::fs::read_dir(d.path()).unwrap().next().is_none(),
            "nothing made by a look"
        );
        let n = Arc::new(AtomicUsize::new(0));
        let seen = n.clone();
        l.on_change(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        });
        let a = store("Store");
        l.add(a.clone()).unwrap();
        let e = l.add(a.clone()).unwrap_err();
        assert_eq!(crate::code_of(&e), Code::InUse, "the same id: {e}");
        let e = l.add(store("STORE")).unwrap_err();
        assert_eq!(crate::code_of(&e), Code::InUse, "the same name: {e}");
        let e = l.get("loc-none").unwrap_err();
        assert_eq!(crate::code_of(&e), Code::NotFound);
        let e = told(Trouble::NotReached, "no route");
        assert_eq!(crate::code_of(&e), Code::OutsideFailed);
        assert_eq!((l.generation(), n.load(Ordering::SeqCst)), (1, 1));
        let text = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!text.contains("the-secret-key") && !text.contains("AKIDEXAMPLE1234"));
        let again = Locations::load(&d);
        assert_eq!(again.get(&a.id).unwrap(), a);
        assert_eq!(again.list(), l.list());
        // Changed, its sign-in left out; refused while in use; removed.
        again.change(&a.id, &json!({"limit": "2M"})).unwrap();
        let b = Locations::load(&d).get(&a.id).unwrap();
        assert_eq!((b.limit.as_str(), b.remote), ("2M", a.remote));
        let e = again
            .remove(&a.id, &["media library".into(), "cloud copy".into()])
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("media library") && e.contains("cloud copy"),
            "{e}"
        );
        again.remove(&a.id, &[]).unwrap();
        assert_eq!(
            again.get(&a.id).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(Locations::load(&d).is_empty());
    }

    /// A list that can't be read (a folder where its file is) is not saved over, and is
    /// taken up once it can be.
    #[test]
    fn a_list_that_cant_be_read_is_not_saved_over() {
        let d = TempDir::new("locations-unread");
        let (a, b) = (store("Store"), store("Other"));
        Locations::load(&d).add(a.clone()).unwrap();
        let (file, away) = (d.join(FILE), d.join("away"));
        std::fs::rename(&file, &away).unwrap();
        std::fs::create_dir(&file).unwrap();
        let l = Locations::load(&d);
        assert!(l.is_empty());
        let e = l.add(b.clone()).unwrap_err();
        assert_eq!(crate::code_of(&e), Code::Busy, "{e}");
        assert!(file.is_dir());
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&away, &file).unwrap();
        l.add(b.clone()).unwrap();
        let l = Locations::load(&d);
        assert!(l.get(&a.id).is_ok() && l.get(&b.id).is_ok());
    }

    /// A list that couldn't be read and can be again is told of like a change: found so by a
    /// look (its caller holding what the callback waits for), or by a change that is refused.
    #[test]
    fn a_list_that_can_be_read_again_is_told_of() {
        let d = TempDir::new("locations-read-again");
        let a = store("Store");
        Locations::load(&d).add(a.clone()).unwrap();
        let (file, away) = (d.join(FILE), d.join("away"));
        for by_look in [true, false] {
            std::fs::rename(&file, &away).unwrap();
            std::fs::create_dir(&file).unwrap();
            let l = Locations::load(&d);
            let held = Arc::new(Mutex::new(0));
            let n = held.clone();
            l.on_change(move || *n.lock_ok() += 1);
            std::fs::remove_dir(&file).unwrap();
            std::fs::rename(&away, &file).unwrap();
            if by_look {
                let n = held.lock_ok();
                l.state.lock_ok().unread = Instant::now().checked_sub(READ_AGAIN);
                assert!(l.get(&a.id).is_ok());
                assert_eq!(*n, 0);
            } else {
                let e = l.remove("loc-none", &[]).unwrap_err();
                assert_eq!(crate::code_of(&e), Code::NotFound, "{e}");
                assert_eq!(*held.lock_ok(), 1);
            }
            idn_common::testing::wait_for("the callback", Duration::from_secs(20), || {
                *held.lock_ok() == 1
            });
            assert_eq!((l.generation(), l.list().len()), (1, 1));
        }
    }

    #[test]
    fn on_another_machine_it_is_listed_and_signed_in_to_again() {
        let d = TempDir::new("locations-moved");
        let l = Locations::load(&d);
        let (a, b) = (store("Store"), store("Other"));
        l.add(a.clone()).unwrap();
        l.add(b.clone()).unwrap();
        std::fs::remove_file(d.join(crate::sealed::KEY_FILE)).unwrap();
        let l = Locations::load(&d);
        let listed = l.listed(&a.id).unwrap();
        assert!(listed.location.is_err() && listed.public["remote"]["bucket"] == "idn");
        let e = l.get(&a.id).unwrap_err();
        assert_eq!(idn_rclone::place::trouble(&e), Trouble::Refused);
        // (A name alone doesn't bring the sign-in back.)
        assert!(l.change(&a.id, &json!({"name": "New"})).is_err());
        l.change(
            &a.id,
            &json!({"remote": {"access_key": "AKIDEXAMPLE1234", "secret_key": "the-secret-key"}}),
        )
        .unwrap();
        assert_eq!(l.get(&a.id).unwrap(), a);
        // The other one is still listed, its sealed text as it was.
        let again = Locations::load(&d);
        assert!(again.get(&a.id).is_ok() && again.get(&b.id).is_err());
        let text = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!text.contains("\"sealed\": null"), "{text}");
    }

    /// Its password can't be opened: a guest needs none, any other user gives one.
    #[test]
    fn a_share_whose_sign_in_is_lost_can_be_a_guests() {
        let d = TempDir::new("locations-lost-guest");
        let nas = Location::from_call(
            &json!({"name": "NAS", "remote": {"kind": "smb", "host": "nas", "user": "idn",
                "pass": "hunter2hunter2", "share": "media"}}),
            SITE_MANAGER,
        )
        .unwrap();
        Locations::load(&d).add(nas.clone()).unwrap();
        std::fs::remove_file(d.join(crate::sealed::KEY_FILE)).unwrap();
        let l = Locations::load(&d);
        for bad in [json!({"share": "other"}), json!({"user": "v"})] {
            assert!(l.change(&nas.id, &json!({ "remote": bad })).is_err());
        }
        let c = l
            .change(&nas.id, &json!({"remote": {"user": "guest"}}))
            .unwrap();
        assert!(!c.has_sign_in());
        assert_eq!(l.listed(&nas.id).unwrap().public["has_sign_in"], false);
    }

    #[test]
    fn what_a_site_gives_comes_and_goes_and_ones_own_stays() {
        let d = TempDir::new("locations-site");
        let l = Locations::load(&d);
        let own = store("Own");
        l.add(own.clone()).unwrap();
        let (a, b) = (store("A"), store("B"));
        let both = || vec![a.clone(), b.clone()];
        assert!(l.take_site("s1", both(), &[]).unwrap().changed);
        assert!(!l.take_site("s1", both(), &[]).unwrap().changed);
        assert_eq!(l.generation(), 2, "nothing new, nobody told");
        // One it can't send now is kept, one it doesn't name is gone.
        assert!(
            !l.take_site("s1", vec![a.clone()], std::slice::from_ref(&b.id))
                .unwrap()
                .changed
        );
        assert!(l.take_site("s1", vec![a.clone()], &[]).unwrap().changed);
        assert!(l.get(&b.id).is_err() && l.get(&own.id).is_ok());
        // (Its sealed sign-in too: nothing of it is left in the file.)
        let text = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(text.contains(&a.id) && !text.contains(&b.id), "{text}");
        assert_eq!(text.matches("\"sealed\"").count(), 2);
        assert_eq!(l.listed(&a.id).unwrap().site.as_deref(), Some("s1"));
        assert_eq!(
            Locations::load(&d).listed(&a.id).unwrap().site.as_deref(),
            Some("s1")
        );
        // Another site's keep nothing of this one's.
        assert!(
            l.take_site("s2", vec![], std::slice::from_ref(&a.id))
                .unwrap()
                .changed
        );
        assert_eq!(l.list().len(), 1);
        l.take_site("s2", vec![a], &[]).unwrap();
        l.forget_site().unwrap();
        assert_eq!(l.list().len(), 1);
    }

    #[test]
    fn ones_own_isnt_replaced_by_a_sites_of_the_same_id() {
        let d = TempDir::new("locations-clash");
        let l = Locations::load(&d);
        let (own, other) = (store("Own"), store("Other"));
        l.add(own.clone()).unwrap();
        let sites = Location {
            name: "The site's".into(),
            ..own.clone()
        };
        let t = l
            .take_site("s1", vec![sites.clone(), other.clone()], &[])
            .unwrap();
        assert_eq!((t.changed, &t.own), (true, &vec![own.id.clone()]));
        assert_eq!(l.get(&own.id).unwrap(), own);
        assert_eq!(l.listed(&own.id).unwrap().site, None);
        // Said again each time it is given, though nothing changes.
        let t = l.take_site("s1", vec![sites, other.clone()], &[]).unwrap();
        assert_eq!((t.changed, t.own.len()), (false, 1));
        // A recovery file's doesn't take the place of a site's either.
        let e = l.put(store_as(&other, "Mine")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        l.forget_site().unwrap();
        assert_eq!(l.list().len(), 1);
        assert_eq!(Locations::load(&d).get(&own.id).unwrap(), own);
    }

    fn store_as(l: &Location, name: &str) -> Location {
        Location {
            name: name.into(),
            ..l.clone()
        }
    }

    #[test]
    fn a_change_is_kept_to_the_places_a_caller_may_name() {
        let d = TempDir::new("locations-allowed");
        let l = Locations::load(&d);
        let a = store("Store");
        l.add(a.clone()).unwrap();
        let raw = json!({"remote": {"kind": "rclone", "fs": ":sftp,host=h,user=u:x"}});
        let e = l.change_allowed(&a.id, &raw, &Allowed::NO_RAW).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(l.get(&a.id).unwrap(), a);
        l.change(&a.id, &raw).unwrap();
        // (What it is stays as it is: only its name.)
        l.change_allowed(&a.id, &json!({"name": "New"}), &Allowed::NO_RAW)
            .unwrap();
    }

    #[test]
    fn a_damaged_file_is_set_aside() {
        let d = TempDir::new("locations-bad");
        std::fs::write(d.join(FILE), b"{\"locations\": [").unwrap();
        let l = Locations::load(&d);
        assert!(l.is_empty());
        l.add(store("A")).unwrap();
        assert_eq!(Locations::load(&d).list().len(), 1);
    }
}
