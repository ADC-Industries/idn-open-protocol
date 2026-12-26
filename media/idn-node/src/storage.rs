//! This machine's named storage locations ([`NodeStorage`], [`idn_storage`]).
//!
//! In a site they are the site's: its Site Manager sends the ones this machine uses, with
//! their sign-ins ([`idn_storage::LINK_STORAGE`]; each answer says which its features name,
//! and one named here comes within a minute, one no longer named goes), and they are kept sealed with this
//! machine's key until it says otherwise, the machine leaves the site, or the site revokes
//! it. On a machine in no site the list is its own, set through the local API
//! (`crate::link::local_api`). Its own ones stay when it joins a site, beside the site's.

use crate::refused::{Code, Refusal};
use idn_common::err::{invalid_input, other};
use idn_common::sync::LockOk as _;
use idn_storage::{Allowed, LiveRule, Location, Order, State, Storage, THIS_MACHINE};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// A site, and the ids of its locations not taken: a location of this machine's own had them.
type Clashes = (String, Vec<String>);

/// A Node's storage locations (this module's docs).
pub struct NodeStorage {
    here: Arc<Storage>,
    /// Held while what a site sent is taken in, and while a site's are forgotten: an item
    /// under way as the machine leaves its site leaves nothing of it here.
    clashes: Mutex<Clashes>,
}

/// A change refused because the list is the site's.
fn the_sites() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        Code::InSite
            .why("this machine is in a site: its storage locations are set at the Site Manager"),
    )
}

impl NodeStorage {
    /// Those kept in the Node's state folder `state`: the same for the Node's core and its
    /// link, while either holds it.
    pub fn at(state: &Path) -> Arc<NodeStorage> {
        static ALL: OnceLock<Mutex<HashMap<PathBuf, Weak<NodeStorage>>>> = OnceLock::new();
        let mut all = ALL.get_or_init(Mutex::default).lock_ok();
        all.retain(|_, s| s.strong_count() > 0);
        if let Some(s) = all.get(state).and_then(Weak::upgrade) {
            return s;
        }
        let s = NodeStorage::of(Storage::at(state));
        all.insert(state.to_owned(), Arc::downgrade(&s));
        s
    }

    fn of(here: Arc<Storage>) -> Arc<NodeStorage> {
        Arc::new(NodeStorage {
            here,
            clashes: Mutex::default(),
        })
    }

    /// What this machine's features open their locations with.
    pub fn locations(&self) -> &Arc<Storage> {
        &self.here
    }

    /// The Node stops: what it runs for the locations ended.
    pub fn stop(&self) {
        self.here.stop();
    }

    // -----------------------------------------------------------------------------------
    // The site's.

    /// The Site Manager's item `body` ([`idn_storage::LINK_STORAGE`]); `site` says which site
    /// the machine is in now (its CA's fingerprint): the locations kept, an order for transfers
    /// followed, one location tested; the answer says how all of them do here, which ones this
    /// machine's features name, those it hasn't been given too (`wants`), and which weren't
    /// taken as this machine has one of its own with that id (`clashes`: not among the
    /// answer's `locations`).
    pub fn handle(&self, body: &[u8], site: impl Fn() -> Option<String>) -> Result<Value, Refusal> {
        // (What a parser says of it may repeat a sign-in: only where it stopped.)
        let v: Value = serde_json::from_slice(body)
            .map_err(|e| format!("not JSON (line {}, column {})", e.line(), e.column()))?;
        let mut clashes = self.clashes.lock_ok();
        // (Asked with that held: the machine's leaving, which forgets them, comes before this
        // or after all of it.)
        let site = site().ok_or_else(|| Code::NoSite.why("this machine is in no site"))?;
        if let Some(given) = v["locations"].as_array() {
            let given = given
                .iter()
                .map(Location::from_json)
                .collect::<Result<Vec<_>, _>>()?;
            let keep: Vec<String> = v["keep"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|k| k.as_str().map(str::to_owned))
                .collect();
            let taken = self.here.locations().take_site(&site, given, &keep);
            *clashes = (site.clone(), taken?.own);
        }
        if let Some(live) = v.get("live") {
            let order = match live {
                Value::Null => None,
                o => Some(Order::from_json(o)?),
            };
            self.here.follow_live(order)?;
        }
        // (Not one whose own has been removed since.)
        let own = |id: &&String| {
            let l = self.here.locations().listed(id);
            l.is_some_and(|l| l.site.is_none())
        };
        let clash: Vec<String> = match clashes.0 == site {
            true => clashes.1.iter().filter(own).cloned().collect(),
            false => Vec::new(),
        };
        // (A test may take a minute.)
        drop(clashes);
        if let Some(id) = v["test"].as_str() {
            if clash.iter().any(|c| c == id) {
                return Err(Code::InUse.why(format!(
                    "{id}: this machine has a storage location of its own with that id"
                )));
            }
            self.here.test(id)?;
        }
        let mut answer = self.here.list_json();
        if let Some(all) = answer["locations"].as_array_mut() {
            all.retain(|l| !clash.iter().any(|c| l["id"] == c.as_str()));
            // (The Site Manager has the rest.)
            for l in all {
                *l = json!({"id": l["id"], "health": l["health"]});
            }
        }
        answer["clashes"] = json!(clash);
        answer["wants"] = json!(self.here.wants());
        Ok(answer)
    }

    /// Out of the site (left, or revoked): its locations gone from here with their
    /// sign-ins, and an order of its for transfers with them.
    pub fn forget_site(&self) {
        self.forget(&mut self.clashes.lock_ok());
    }

    /// [`NodeStorage::forget_site`] with [`NodeStorage`]'s `clashes` held.
    fn forget(&self, clashes: &mut Clashes) {
        *clashes = Clashes::default();
        let had = self
            .here
            .locations()
            .list()
            .iter()
            .any(|l| l.site.is_some());
        if had {
            match self.here.locations().forget_site() {
                Ok(()) => idn_open_protocol::log::log(
                    "storage locations: the site's deleted (out of the site)",
                ),
                Err(e) => idn_open_protocol::log::log(&format!("storage locations: {e}")),
            }
        }
        if let Err(e) = self.here.follow_live(None) {
            idn_open_protocol::log::log(&format!("storage locations: {e}"));
        }
    }

    /// The active site is `site` now: what another site gave is forgotten.
    pub fn site_changed(&self, site: Option<&str>) {
        let mut clashes = self.clashes.lock_ok();
        let others = |l: &idn_storage::Listed| l.site.is_some() && l.site.as_deref() != site;
        if self.here.locations().list().iter().any(others) {
            self.forget(&mut clashes);
        }
    }

    // -----------------------------------------------------------------------------------
    // The local API's.

    /// A location of this machine's own added ([`Location::from_call`]): `{"id",
    /// "location"}`.
    pub fn add(&self, v: &Value, in_site: bool) -> io::Result<Value> {
        if in_site {
            return Err(the_sites());
        }
        let l = Location::from_call(v, THIS_MACHINE).map_err(invalid_input)?;
        let answer = json!({"id": l.id, "location": l.public_json()});
        // (Its id another's: said as that, not as a field that is wrong.)
        if self.here.locations().listed(&l.id).is_some() {
            return Err(Code::InUse.io("id: already in the list"));
        }
        self.here.locations().add(l)?;
        Ok(answer)
    }

    /// One of this machine's own changed ([`Location::changed`]): `{"location"}`. To another
    /// place while a feature uses it: refused unless `moved` is true (its files were moved
    /// there, or may be left behind). (What is in the old place was not found any more.)
    pub fn change(&self, id: &str, v: &Value, in_site: bool) -> io::Result<Value> {
        if in_site {
            return Err(the_sites());
        }
        let l = self.here.change(id, v, &Allowed::ANY, &[])?;
        Ok(json!({"location": l.public_json()}))
    }

    /// One of this machine's own removed, in a site too; refused while a feature uses it.
    pub fn remove(&self, id: &str) -> io::Result<Value> {
        if self.here.locations().known(id)?.site.is_some() {
            return Err(the_sites());
        }
        self.here.remove(id, &[])?;
        Ok(json!({"ok": true}))
    }

    /// A location tested here: `{"ok", "health"}`.
    pub fn test(&self, id: &str) -> io::Result<Value> {
        let h = self.here.test(id)?;
        Ok(json!({"ok": h.state == State::Ok, "health": h.to_json()}))
    }

    /// The recovery file of the locations here, encrypted with `passphrase`: `{"data"}`
    /// (base64). Not in a site: the site's sign-ins are its administrators' to take away.
    pub fn recovery_export(&self, v: &Value, in_site: bool) -> io::Result<Value> {
        if in_site {
            return Err(the_sites());
        }
        let pass = v["passphrase"].as_str().unwrap_or("");
        let b = idn_storage::recovery::export(self.here.locations(), pass)?;
        Ok(json!({"data": idn_common::text::base64(b)}))
    }

    /// Transfers here paused, slowed or going on ([`LiveRule::from_json`]): `{"live"}`.
    pub fn live(&self, v: &Value, in_site: bool) -> io::Result<Value> {
        if in_site {
            return Err(the_sites());
        }
        let rule = LiveRule::from_json(v).map_err(invalid_input)?;
        self.here.set_live(rule).map_err(other)?;
        Ok(json!({"live": self.here.live().map(|l| l.to_json())}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;
    use idn_storage::{Live, Scope};

    fn node(d: &TempDir) -> Arc<NodeStorage> {
        NodeStorage::of(Storage::with(&d.join("state"), None, Live::new(), None))
    }

    /// A folder of this machine's (`fp`) as the Site Manager sends it.
    fn folder(d: &TempDir, fp: &str) -> Location {
        let at = d.join("disk");
        std::fs::create_dir_all(&at).unwrap();
        Location::from_call(
            &json!({"name": "Disk", "machine": fp, "remote": {"kind": "folder", "path": at}}),
            fp,
        )
        .unwrap()
    }

    #[test]
    fn what_the_site_sends_is_kept_tested_and_forgotten_with_the_site() {
        let d = TempDir::new("node-storage");
        let n = node(&d);
        let l = folder(&d, "ab");
        let send = |v: Value| n.handle(v.to_string().as_bytes(), || Some("site-1".into()));
        let a = send(json!({"locations": [l.to_json()], "keep": [], "live": null})).unwrap();
        assert_eq!(a["clashes"], json!([]));
        assert_eq!(a["locations"][0]["health"]["state"], "never_used");
        let a = send(json!({"test": l.id})).unwrap();
        assert_eq!(a["locations"][0]["health"]["state"], "ok");
        assert_eq!(n.locations().locations().get(&l.id).unwrap(), l);
        assert!(send(json!({"test": "loc-none"})).is_err());
        assert!(n.handle(b"{}", || None).is_err(), "in no site");
        // Paused, and told the same again; then going on.
        let order = json!({"id": "o1", "mode": "pause", "lift_after_s": 600});
        assert_eq!(
            send(json!({"live": order})).unwrap()["live"]["mode"],
            "pause"
        );
        assert_eq!(
            send(json!({"live": order})).unwrap()["live"]["mode"],
            "pause"
        );
        assert!(send(json!({"live": null})).unwrap()["live"].is_null());
        // The list is the site's: not changed here, nor its sign-ins taken away.
        let no = |r: io::Result<Value>| r.unwrap_err().kind() == io::ErrorKind::PermissionDenied;
        assert!(no(n.add(&json!({}), true)) && no(n.change(&l.id, &json!({}), true)));
        assert!(no(n.remove(&l.id)) && no(n.live(&json!({"mode": "pause"}), true)));
        assert!(no(n.recovery_export(
            &json!({"passphrase": "a long passphrase"}),
            true
        )));
        // The same site under a new certificate keeps it; another one doesn't.
        n.site_changed(Some("site-1"));
        assert_eq!(n.locations().locations().list().len(), 1);
        send(json!({"live": order})).unwrap();
        n.site_changed(Some("site-2"));
        assert!(n.locations().locations().is_empty() && n.locations().live().is_none());
    }

    /// What a feature here names is said before it is here; it comes, and goes with the next
    /// item once nothing here names it, its sign-in with it.
    #[test]
    fn what_a_feature_names_is_asked_for_and_goes_when_it_is_let_go_of() {
        let d = TempDir::new("node-storage-wants");
        let n = node(&d);
        let send = |v: Value| n.handle(v.to_string().as_bytes(), || Some("site-1".into()));
        assert_eq!(send(json!({})).unwrap()["wants"], json!([]));
        let l = Location::from_call(
            &json!({"id": "loc-nas", "name": "NAS", "remote": {"kind": "smb", "host": "nas",
                "user": "idn", "pass": "hunter2hunter2", "share": "media"}}),
            "site-manager",
        )
        .unwrap();
        n.locations().set_use("media library", Some(&l.id));
        let a = send(json!({"locations": [], "keep": []})).unwrap();
        assert_eq!(a["wants"], json!([l.id]));
        assert_eq!(a["locations"], json!([]));
        let a = send(json!({"locations": [l.to_json()], "keep": []})).unwrap();
        assert_eq!(a["locations"][0]["id"], l.id.as_str());
        assert!(!a.to_string().contains("hunter2"), "{a}");
        // (Asked only, or told to keep it: it stays.)
        send(json!({})).unwrap();
        send(json!({"locations": [], "keep": [l.id]})).unwrap();
        assert_eq!(n.locations().locations().get(&l.id).unwrap(), l);
        n.locations().set_use("media library", None);
        assert_eq!(send(json!({})).unwrap()["wants"], json!([]));
        send(json!({"locations": [], "keep": []})).unwrap();
        assert!(n.locations().locations().is_empty());
        let file = d.join("state").join(idn_storage::locations::FILE);
        let text = std::fs::read_to_string(file).unwrap();
        assert!(
            !text.contains("loc-nas") && !text.contains("sealed"),
            "{text}"
        );
    }

    /// An item under way as the machine leaves its site: it leaves nothing here.
    #[test]
    fn an_item_under_way_as_the_site_is_left_puts_nothing_back() {
        let d = TempDir::new("node-storage-leaving");
        let n = node(&d);
        let item = json!({"locations": [folder(&d, "ab").to_json()], "keep": [],
            "live": {"id": "o1", "mode": "pause", "lift_after_s": 600}});
        let item = item.to_string().into_bytes();
        // In the site as it is looked at, left before the item is taken in: forgotten after.
        let leaving = Mutex::new(None);
        n.handle(&item, || {
            let me = n.clone();
            *leaving.lock_ok() = Some(std::thread::spawn(move || me.forget_site()));
            std::thread::sleep(std::time::Duration::from_millis(100));
            Some("site-1".into())
        })
        .unwrap();
        leaving.lock_ok().take().unwrap().join().unwrap();
        assert!(n.locations().locations().is_empty() && n.locations().live().is_none());
        // Left by the time it is looked at: refused.
        assert!(n.handle(&item, || None).is_err());
        assert!(n.locations().locations().is_empty() && n.locations().live().is_none());
    }

    /// A site's location with the id of one of this machine's own isn't taken, and that is
    /// said.
    #[test]
    fn ones_own_stays_beside_a_sites_of_the_same_id() {
        let d = TempDir::new("node-storage-clash");
        let n = node(&d);
        let own = folder(&d, THIS_MACHINE);
        n.locations().locations().add(own.clone()).unwrap();
        let mut sites = folder(&d, "ab");
        sites.id = own.id.clone();
        let send = |v: Value| n.handle(v.to_string().as_bytes(), || Some("site-1".into()));
        let a = send(json!({"locations": [sites.to_json()], "keep": []})).unwrap();
        assert_eq!(a["clashes"], json!([own.id]));
        assert_eq!(a["locations"], json!([]));
        // Said until it is put right, also when only asked; the machine's own isn't tested
        // in its place.
        assert_eq!(send(json!({})).unwrap()["clashes"], json!([own.id]));
        assert!(send(json!({"test": own.id})).is_err());
        assert_eq!(n.locations().locations().get(&own.id).unwrap(), own);
        n.forget_site();
        assert_eq!(n.locations().locations().get(&own.id).unwrap(), own);
        // Its own removed: no clash any more, and the site's is taken.
        send(json!({"locations": [sites.to_json()], "keep": []})).unwrap();
        n.remove(&own.id).unwrap();
        assert_eq!(send(json!({})).unwrap()["clashes"], json!([]));
        let a = send(json!({"locations": [sites.to_json()], "keep": []})).unwrap();
        assert_eq!(a["locations"][0]["id"], own.id.as_str());
    }

    #[test]
    fn a_machine_in_no_site_has_its_own_list() {
        let d = TempDir::new("node-storage-own");
        let n = node(&d);
        let at = d.join("disk");
        std::fs::create_dir(&at).unwrap();
        let a = n
            .add(
                &json!({"name": "Disk", "remote": {"kind": "folder", "path": at}}),
                false,
            )
            .unwrap();
        let id = a["id"].as_str().unwrap();
        assert_eq!(a["location"]["machine"], THIS_MACHINE);
        let l = n.locations().locations().get(id).unwrap();
        assert_eq!(l.scope, Scope::Machine(THIS_MACHINE.into()));
        assert_eq!(n.test(id).unwrap()["ok"], true);
        n.change(id, &json!({"name": "Disk 2", "limit": "5M"}), false)
            .unwrap();
        let live = json!({"mode": "slow", "limit": "1M"});
        assert_eq!(n.live(&live, false).unwrap()["live"]["limit"], "1M");
        assert!(n.live(&json!({"mode": "resume"}), false).unwrap()["live"].is_null());
        let pass = json!({"passphrase": "a long passphrase"});
        assert!(n.recovery_export(&pass, false).unwrap()["data"].is_string());
        // Its own stays through a site's coming and going.
        n.handle(br#"{"locations": [], "live": null}"#, || Some("s".into()))
            .unwrap();
        n.forget_site();
        assert_eq!(n.locations().locations().list()[0].name, "Disk 2");
        n.locations().set_use("media library", Some(id));
        // In use: to another place only when that is said to be meant; a name is no place.
        let other = d.join("other disk");
        std::fs::create_dir(&other).unwrap();
        let to = |moved: Value| json!({"remote": {"path": other}, "moved": moved});
        for no in [Value::Null, json!(false)] {
            let e = n.change(id, &to(no), false).unwrap_err();
            assert_eq!(idn_common::code::code_of(&e), Code::InUse, "{e}");
        }
        assert!(n.change(id, &to(json!("yes")), false).is_err());
        assert!(n.test(id).unwrap()["ok"] == true);
        n.change(id, &json!({"name": "Disk 3"}), false).unwrap();
        n.change(id, &to(json!(true)), false).unwrap();
        assert!(n.remove(id).is_err());
        n.locations().set_use("media library", None);
        n.remove(id).unwrap();
        assert!(n.locations().locations().is_empty());
    }
}
