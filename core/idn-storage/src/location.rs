//! One storage location ([`Location`]): a place files go under a name, with its sign-in.

use idn_rclone::Remote;
use serde_json::{Value, json};
use std::io;

/// The Site Manager's own machine, as a location's machine ([`Scope::Machine`]): a machine
/// of the site goes by its key's fingerprint.
pub const SITE_MANAGER: &str = "site-manager";
/// This machine, as a location's machine on one that is in no site.
pub const THIS_MACHINE: &str = "this-machine";

/// Who uses a location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every machine of the site.
    Site,
    /// One machine: its fingerprint, [`SITE_MANAGER`] or [`THIS_MACHINE`]. (A folder is
    /// always one machine's: the same path on another is another folder.)
    Machine(String),
}

/// A place files go, set up once under a name. Its sign-in is never in its `Debug` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// Its own for good, whatever it is renamed to ([`Location::new`] makes it).
    pub id: String,
    pub name: String,
    /// What it is and how it is signed in to.
    pub remote: Remote,
    pub scope: Scope,
    /// The most all transfers of one machine take to and from it, as rclone writes a limit
    /// (`5M`, `1M:off` for up and down; empty: no limit).
    pub limit: String,
}

/// The longest name.
const NAME_MOST: usize = 80;

/// Whether `id` can be a location's (it names a folder of work files too).
pub(crate) fn id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A new id: random.
fn new_id() -> String {
    format!("loc-{}", idn_open_protocol::random::token_hex(16))
}

impl Location {
    /// A new one, with an id of its own. The error says which of its settings can't be used.
    pub fn new(name: &str, remote: Remote, scope: Scope, limit: &str) -> io::Result<Location> {
        let l = Location {
            id: new_id(),
            name: name.trim().to_owned(),
            remote,
            scope,
            limit: limit.trim().to_owned(),
        };
        l.check()?;
        Ok(l)
    }

    /// Whether its settings can be used (nothing is reached).
    pub fn check(&self) -> io::Result<()> {
        let bad = |what: &str| Err(idn_common::err::invalid_input(what));
        if !id_ok(&self.id) {
            return bad("id: letters a to z, digits and -");
        }
        if self.name.is_empty()
            || self.name.chars().count() > NAME_MOST
            || self.name.contains(char::is_control)
        {
            return bad("name: needed, at most 80 characters");
        }
        if !idn_rclone::rc::limit_ok(&self.limit) {
            return bad("limit: as 5M, 500k or 1M:off (up and down), or empty for none");
        }
        match &self.scope {
            Scope::Site if self.remote.kind() == "folder" => {
                return bad("scope: a folder belongs to one machine (scope machine)");
            }
            Scope::Machine(m) if m.is_empty() => return bad("machine: needed"),
            _ => {}
        }
        self.remote.check()
    }

    /// Whether the machine `machine` uses it.
    pub fn is_for(&self, machine: &str) -> bool {
        match &self.scope {
            Scope::Site => true,
            Scope::Machine(m) => m == machine,
        }
    }

    /// Whether something secret is kept with it.
    pub fn has_sign_in(&self) -> bool {
        self.remote.secrets().iter().any(|s| !s.is_empty())
    }

    fn json(&self, remote: Value) -> Value {
        let mut v = json!({"id": self.id, "name": self.name, "remote": remote,
            "limit": self.limit});
        set_scope(&mut v, &self.scope);
        v
    }

    /// All of it, the sign-in too: only to be sealed, or sent to the machine that needs it
    /// over the link. `{"id", "name", "remote": Remote::to_json, "scope": "site" |
    /// "machine", "machine"?, "limit"}`.
    pub fn to_json(&self) -> Value {
        self.json(self.remote.to_json())
    }

    /// What may be shown: [`Location::to_json`] without the sign-in, `has_sign_in` said.
    pub fn public_json(&self) -> Value {
        let mut v = self.json(self.remote.public_json());
        v["has_sign_in"] = json!(self.has_sign_in());
        v
    }

    /// From [`Location::to_json`]'s form; an error says what is missing.
    pub fn from_json(v: &Value) -> Result<Location, String> {
        Location::read(v, None)
    }

    /// A new one from a call's fields: [`Location::to_json`]'s form, with an `id` only for one
    /// entered again whose id settings still name (else it gets one of its own); without a
    /// `scope`, a folder is the machine `here`'s (as with no `machine`), another kind the
    /// site's.
    pub fn from_call(v: &Value, here: &str) -> Result<Location, String> {
        let mut v = v.clone();
        if !v.is_object() {
            return Err("name and remote: needed".into());
        }
        if v["id"].is_null() {
            v["id"] = json!(new_id());
        }
        Location::read(&v, Some(here))
    }

    fn read(v: &Value, here: Option<&str>) -> Result<Location, String> {
        let text = |k: &str| match &v[k] {
            Value::Null => Ok(String::new()),
            Value::String(s) => Ok(s.trim().to_owned()),
            _ => Err(format!("{k}: text")),
        };
        let remote = Remote::from_json(&v["remote"]).map_err(|e| format!("remote: {e}"))?;
        let machine = match (text("machine")?, here) {
            (m, Some(here)) if m.is_empty() => here.to_owned(),
            (m, _) => m,
        };
        let scope = match text("scope")?.as_str() {
            "site" => Scope::Site,
            "machine" => Scope::Machine(machine),
            "" if here.is_some() && remote.kind() == "folder" => Scope::Machine(machine),
            "" if here.is_some() && v["machine"].is_null() => Scope::Site,
            "" if here.is_some() => Scope::Machine(machine),
            _ => return Err("scope: site or machine".into()),
        };
        let l = Location {
            id: text("id")?,
            name: text("name")?,
            remote,
            scope,
            limit: text("limit")?,
        };
        l.check().map_err(|e| e.to_string())?;
        Ok(l)
    }

    /// It with the fields of `change` in the place of its own (`name`, `limit`, `scope`,
    /// `machine`, and in `remote` any of its settings); its id stays. A setting left out
    /// stays, the sign-in too: it is write-only, so what [`Location::public_json`] shows in
    /// its place, given back, is also no change. A `remote` of another `kind` is given whole,
    /// and one whose sign-in would go to another server (an SMB `host` or `port`, an S3
    /// `endpoint`) needs the sign-in given again in the same change.
    pub fn changed(&self, change: &Value) -> Result<Location, String> {
        overlaid(&self.to_json(), &self.public_json(), change)
    }
}

/// The scope's two fields in `v`.
pub(crate) fn set_scope(v: &mut Value, scope: &Scope) {
    match scope {
        Scope::Site => v["scope"] = json!("site"),
        Scope::Machine(m) => {
            v["scope"] = json!("machine");
            v["machine"] = json!(m);
        }
    }
}

/// The server the settings `r` ([`Remote::to_json`]) send their sign-in to: the same for two
/// that differ only in what they name there. (A Drive's is always Google's; a raw rclone
/// remote is one text, its sign-in in it.)
fn sent_to(r: &Value) -> [String; 2] {
    let text = |k: &str| r[k].as_str().unwrap_or("").trim().to_lowercase();
    match r["kind"].as_str().unwrap_or("") {
        "smb" => {
            let port = r["port"].as_u64().filter(|p| *p != 0).unwrap_or(445);
            [text("host"), port.to_string()]
        }
        "s3" => match text("endpoint").trim_end_matches('/') {
            // (The provider's own.)
            "" => [String::new(), text("provider")],
            at => [at.to_owned(), String::new()],
        },
        _ => Default::default(),
    }
}

/// The secret settings of the kind `kind` that go with [`sent_to`].
fn sign_in_of(kind: &Value) -> &'static [&'static str] {
    match kind.as_str().unwrap_or("") {
        "smb" => &["pass"],
        "s3" => &["access_key", "secret_key"],
        _ => &[],
    }
}

/// `full` (a location's whole JSON) with `change`'s fields; `shown`: its public form.
pub(crate) fn overlaid(full: &Value, shown: &Value, change: &Value) -> Result<Location, String> {
    let mut v = full.clone();
    for k in ["name", "limit", "scope", "machine"] {
        if !change[k].is_null() {
            v[k] = change[k].clone();
        }
    }
    match &change["remote"] {
        Value::Null => {}
        Value::Object(new) => {
            let same = match &change["remote"]["kind"] {
                Value::Null => true,
                k => *k == full["remote"]["kind"],
            };
            if same {
                let (old, shown) = (&full["remote"], &shown["remote"]);
                let mut taken = Vec::new();
                for (k, x) in new {
                    // (As it was shown, a key cut to its end for one, isn't a new value; and
                    // what only the public form has isn't a setting.)
                    let as_shown = shown.get(k) == Some(x);
                    let setting = !matches!(k.as_str(), "signed_in" | "client_email");
                    if setting && !x.is_null() && !(as_shown && old.get(k) != Some(x)) {
                        v["remote"][k] = x.clone();
                        taken.push(k.as_str());
                    }
                }
                // (Else whoever may change it, but not see the sign-in, has it sent to a
                // server of their own.)
                if sent_to(old) != sent_to(&v["remote"]) {
                    let kept = |k: &&&str| {
                        old[**k].as_str().is_some_and(|s| !s.is_empty()) && !taken.contains(*k)
                    };
                    if let Some(k) = sign_in_of(&old["kind"]).iter().find(kept) {
                        return Err(format!(
                            "remote: {k}: give the sign-in again: it would go to another server"
                        ));
                    }
                }
                // (A Drive is signed in to one way: the new one takes the other's place.)
                let given = |k: &str| {
                    v["remote"][k] != old[k]
                        && v["remote"][k].as_str().is_none_or(|t| !t.is_empty())
                };
                if v["remote"]["kind"] == "drive" {
                    match (given("token"), given("service_account")) {
                        (true, false) => v["remote"]["service_account"] = json!(""),
                        (false, true) => v["remote"]["token"] = json!(""),
                        _ => {}
                    }
                }
            } else {
                v["remote"] = change["remote"].clone();
            }
        }
        _ => return Err("remote: its settings".into()),
    }
    Location::from_json(&v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Location {
        Location::from_call(
            &json!({"name": " Church store ", "limit": "5M", "remote": {"kind": "s3",
                "endpoint": "https://s3.lan", "access_key": "AKIDEXAMPLE1234",
                "secret_key": "the-secret-key", "bucket": "idn"}}),
            SITE_MANAGER,
        )
        .unwrap()
    }

    #[test]
    fn its_forms_and_no_secret_in_what_may_be_shown() {
        let l = store();
        assert!(l.id.starts_with("loc-") && l.id != store().id);
        let mut again = l.to_json();
        assert_eq!(Location::from_call(&again, SITE_MANAGER).unwrap(), l);
        again["id"] = json!("../x");
        assert!(Location::from_call(&again, SITE_MANAGER).is_err());
        assert_eq!((l.name.as_str(), &l.scope), ("Church store", &Scope::Site));
        assert_eq!(Location::from_json(&l.to_json()).unwrap(), l);
        let p = l.public_json();
        assert_eq!(p["has_sign_in"], true);
        assert_eq!(p["remote"]["bucket"], "idn");
        for shown in [p.to_string(), format!("{l:?}")] {
            assert!(!shown.contains("the-secret-key"), "{shown}");
            assert!(!shown.contains("AKIDEXAMPLE1234"), "{shown}");
        }
    }

    #[test]
    fn a_folder_is_one_machines() {
        let f = json!({"name": "Disk", "remote": {"kind": "folder", "path": "/srv/idn"}});
        let l = Location::from_call(&f, SITE_MANAGER).unwrap();
        assert_eq!(l.scope, Scope::Machine(SITE_MANAGER.into()));
        assert!(l.is_for(SITE_MANAGER) && !l.is_for("ab12"));
        assert!(!l.has_sign_in());
        let mut v = f.clone();
        v["scope"] = json!("site");
        assert!(Location::from_call(&v, SITE_MANAGER).is_err());
        let mut v = f;
        v["machine"] = json!("ab12");
        assert!(
            Location::from_call(&v, SITE_MANAGER)
                .unwrap()
                .is_for("ab12")
        );
    }

    #[test]
    fn a_change_keeps_the_sign_in_it_leaves_out() {
        let l = store();
        let c = l
            .changed(&json!({"name": "Store", "limit": "", "remote": {"bucket": "new"}}))
            .unwrap();
        assert_eq!(
            (c.id.as_str(), c.name.as_str(), c.limit.as_str()),
            (l.id.as_str(), "Store", "")
        );
        assert_eq!(c.remote.secrets(), l.remote.secrets());
        assert_eq!(c.remote.public_json()["bucket"], "new");
        // What was shown, sent back whole: no change.
        assert_eq!(l.changed(&l.public_json()).unwrap(), l);
        // A new key is taken.
        let c = l
            .changed(&json!({"remote": {"kind": "s3", "secret_key": "another"}}))
            .unwrap();
        assert!(c.remote.secrets().contains(&"another".to_owned()));
        // Another kind is given whole.
        assert!(
            l.changed(&json!({"remote": {"kind": "smb", "host": "nas"}}))
                .is_err()
        );
        for bad in [
            json!({"limit": "fast"}),
            json!({"name": ""}),
            json!({"remote": 5}),
            json!({"scope": "all"}),
        ] {
            assert!(l.changed(&bad).is_err(), "{bad}");
        }
    }

    /// A sign-in kept is never sent to another server: it is given again with the change.
    #[test]
    fn another_server_needs_the_sign_in_again() {
        let l = store();
        let to = |remote: Value| l.changed(&json!({ "remote": remote }));
        let shown = l.public_json()["remote"]["access_key"].clone();
        for bad in [
            json!({"endpoint": "https://s3.example"}),
            json!({"endpoint": ""}),
            json!({"endpoint": "http://s3.lan"}),
            json!({"endpoint": "https://s3.example", "secret_key": "the-secret-key"}),
            json!({"endpoint": "https://s3.example", "access_key": shown,
                "secret_key": "the-secret-key"}),
        ] {
            let e = to(bad.clone()).unwrap_err();
            assert!(e.contains("sign-in again"), "{bad}: {e}");
            assert!(!e.contains("the-secret-key"), "{e}");
        }
        let given = json!({"endpoint": "https://s3.example", "access_key": "AKIDEXAMPLE1234",
            "secret_key": "the-secret-key"});
        let c = to(given).unwrap();
        assert_eq!(c.remote.public_json()["endpoint"], "https://s3.example");
        // The same server, written so or with other things in it: kept.
        let same = json!({"endpoint": "https://S3.lan/", "bucket": "b", "region": "eu-1",
            "path": "x", "provider": "Minio"});
        assert_eq!(to(same).unwrap().remote.secrets(), l.remote.secrets());

        let nas = |v: Value| {
            let mut r = json!({"kind": "smb", "host": "nas", "user": "u", "share": "s",
                "pass": "hunter2"});
            for (k, x) in v.as_object().unwrap() {
                r[k] = x.clone();
            }
            Location::from_call(&json!({"name": "NAS", "remote": r}), SITE_MANAGER).unwrap()
        };
        let l = nas(json!({}));
        let to = |remote: Value| l.changed(&json!({ "remote": remote }));
        assert!(to(json!({"host": "other"})).is_err() && to(json!({"port": 4450})).is_err());
        assert!(to(json!({"host": "other", "pass": "hunter2"})).is_ok());
        for same in [
            json!({"host": "NAS", "port": 445}),
            json!({"share": "t", "path": "a", "user": "v"}),
        ] {
            assert_eq!(to(same).unwrap().remote.secrets(), ["hunter2"]);
        }
        // With no password there is none to be sent.
        let guest = nas(json!({"user": "guest", "pass": ""}));
        assert!(guest.changed(&json!({"remote": {"host": "other"}})).is_ok());
    }

    #[test]
    fn a_drive_changes_from_one_sign_in_to_the_other() {
        let key = json!({"type": "service_account", "client_email": "idn@x.example",
            "private_key": "PRIVATE"});
        let l = Location::from_call(
            &json!({"name": "Drive", "remote": {"kind": "drive", "token": "{\"a\":1}"}}),
            SITE_MANAGER,
        )
        .unwrap();
        let s = l
            .changed(&json!({"remote": {"service_account": key}}))
            .unwrap();
        assert_eq!(s.remote.public_json()["client_email"], "idn@x.example");
        assert_eq!(s.changed(&s.public_json()).unwrap(), s);
        assert_eq!(
            s.changed(&json!({"remote": {"folder": "Copies"}}))
                .unwrap()
                .remote
                .public_json()["folder"],
            "Copies"
        );
        let t = s
            .changed(&json!({"remote": {"token": "{\"b\":2}"}}))
            .unwrap();
        assert_eq!(t.remote.public_json()["service_account"], false);
    }
}
