//! The cloud backup's settings as kept ([`CLOUD_FILE`]), the plan they make ([`Planned`])
//! and each machine's folder in the storage location ([`folder_for`]).

use super::*;

/// The settings' file in the Site Manager's folder.
pub(super) const CLOUD_FILE: &str = "cloud-backup.json";
/// Refused with no location set.
pub(super) const NO_LOCATION: &str =
    "no storage location set (cloud_backup's location: one of storage.locations)";

/// [`NO_LOCATION`] as a refusal.
pub(super) fn no_location() -> SiteError {
    Code::Conflict.why(NO_LOCATION)
}

/// The settings as kept.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Settings {
    pub on: bool,
    /// The storage location copies go to, by its id; "" none yet.
    pub location: String,
    /// The plan's other parts but whose it is.
    pub rules: Rules,
    /// What is copied, here and on the machines.
    pub parts: Parts,
    /// Days a copy may go without finishing before it is said overdue ([`watch`]); 0: not
    /// looked at.
    pub overdue_days: u32,
    /// Each machine's folder (fingerprint → name), this Site Manager's under the site's
    /// fingerprint ([`folder_for`]).
    pub machines: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            on: false,
            location: String::new(),
            rules: Rules::default(),
            parts: Parts::default(),
            overdue_days: watch::OVERDUE_DAYS,
            machines: BTreeMap::new(),
        }
    }
}

impl Settings {
    fn to_json(&self) -> Value {
        let mut v = json!({"on": self.on, "location": self.location,
            "overdue_days": self.overdue_days, "machines": self.machines});
        self.rules.put(&mut v);
        self.parts.put(&mut v);
        v
    }

    pub(super) fn from_json(v: &Value) -> Settings {
        Settings {
            on: v["on"] == true,
            location: v["location"].as_str().unwrap_or("").to_owned(),
            rules: Rules::kept(v),
            parts: Parts::kept(v),
            overdue_days: idn_cloud::rules::number(v, "overdue_days", 0, watch::OVERDUE_DAYS_MOST)
                .ok()
                .flatten()
                .unwrap_or(watch::OVERDUE_DAYS),
            machines: v["machines"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, f)| Some((k.clone(), f.as_str()?.to_owned())))
                        .filter(|(_, f)| idn_cloud::backup::folder_name_ok(f))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// The plan for the machine whose folder is `machine`, to `location` (no jobs).
    pub(super) fn plan(&self, location: Location, machine: String) -> Plan {
        Plan::of(&self.rules, location, machine)
    }
}

/// The settings kept in `dir`; a file that can't be read said after `log_name` when there
/// is one.
pub(super) fn load(dir: &Path, log_name: Option<&str>) -> Settings {
    let v: Option<Value> =
        idn_common::fsutil::load_json(&dir.join(CLOUD_FILE)).unwrap_or_else(|e| {
            crate::link::server::log_as(log_name, &format!("cloud backup: {e}"));
            None
        });
    Settings::from_json(&v.unwrap_or_else(|| json!({})))
}

pub(super) fn store(dir: &Path, s: &Settings) -> io::Result<()> {
    idn_common::fsutil::write_private(
        &dir.join(CLOUD_FILE),
        serde_json::to_vec_pretty(&s.to_json())
            .map_err(io::Error::other)?
            .as_slice(),
    )?;
    crate::files::changed(dir);
    Ok(())
}

/// The folder of machine `fp` (named `name`): the one it was given, else one made
/// ([`idn_cloud::backup::machine_folder`]) and kept in `s`, with more of the fingerprint
/// where it would meet another machine's (letter case aside). `true` with it when made.
pub(super) fn folder_for(s: &mut Settings, fp: &str, name: &str) -> (String, bool) {
    if let Some(f) = s.machines.get(fp) {
        return (f.clone(), false);
    }
    let mut digits = 6;
    let f = loop {
        let f = idn_cloud::backup::machine_folder(name, fp, digits);
        let taken = s.machines.values().any(|g| g.eq_ignore_ascii_case(&f));
        if !taken || digits >= fp.len() {
            break f;
        }
        digits += 2;
    };
    s.machines.insert(fp.to_owned(), f.clone());
    (f, true)
}

/// The plan the settings make.
pub(super) enum Planned {
    /// The backup is off.
    Off,
    On(Box<Plan>),
    /// On, but its storage location can't be used here (gone from the list, or its sign-in
    /// can't be opened), and why: nothing can be copied from here nor a plan sent, and none
    /// is taken back either.
    Broken(SiteError),
}

impl Planned {
    pub(super) fn plan(&self) -> Option<&Plan> {
        match self {
            Planned::On(p) => Some(p),
            _ => None,
        }
    }

    pub(super) fn broken(&self) -> Option<&str> {
        match self {
            Planned::Broken(why) => Some(&why.text),
            _ => None,
        }
    }
}

impl State {
    /// The settings as kept now.
    pub(super) fn cloud_settings(&self) -> Settings {
        load(&self.dir, self.log_name.as_deref())
    }

    /// The settings, each of `machines` (fingerprint, name) given its folder and kept with
    /// it while the backup is on.
    pub(super) fn cloud_settings_with(&self, machines: &[(String, String)]) -> Settings {
        let s = self.cloud_settings();
        if !s.on || machines.iter().all(|(fp, _)| s.machines.contains_key(fp)) {
            return s;
        }
        let _one = self.cloud.edit.lock_ok();
        // (As it is now: changed, perhaps, before the lock.)
        let mut s = self.cloud_settings();
        let mut made = false;
        if s.on {
            for (fp, name) in machines {
                made |= folder_for(&mut s, fp, name).1;
            }
        }
        if made && let Err(e) = store(&self.dir, &s) {
            self.log_named(&format!("cloud backup: {e}"));
        }
        s
    }

    /// The storage location copies go to, with its sign-in; `None` when none is set.
    pub(super) fn location_of(&self, s: &Settings) -> Result<Option<Location>, SiteError> {
        if s.location.is_empty() {
            return Ok(None);
        }
        let all = self.storage.here.locations();
        all.get(&s.location)
            .map(Some)
            .map_err(|e| crate::storage::place_error(&e, ""))
    }

    /// Whether machine `fp` copies to the location of `s`: one location is every machine's,
    /// another one's own (a folder of its disk). This Site Manager goes by the site's
    /// fingerprint here.
    pub(super) fn copies_to(&self, s: &Settings, fp: &str) -> bool {
        let machine = match fp == self.authority.ca_fingerprint() {
            true => SITE_MANAGER,
            false => fp,
        };
        let listed = self.storage.here.locations().listed(&s.location);
        listed.is_none_or(|l| match &l.scope {
            Scope::Site => true,
            Scope::Machine(m) => m == machine,
        })
    }

    /// The location the settings name said to be in use ([`idn_storage::Storage::set_use`]),
    /// also while the backup is off: it is what they would copy to.
    pub(super) fn cloud_uses(&self, s: &Settings) {
        self.storage.here.set_use(USE, Some(&s.location));
    }

    /// This Site Manager's own folder: kept under the site's fingerprint, else made from
    /// this machine's name.
    pub(super) fn own_folder(&self, s: &Settings) -> String {
        let fp = self.authority.ca_fingerprint();
        s.machines.get(&fp).cloned().unwrap_or_else(|| {
            idn_cloud::backup::machine_folder(&idn_open_protocol::discovery::hostname(), &fp, 6)
        })
    }

    /// The whole plan (no jobs; this Site Manager's folder), when on.
    pub(super) fn plan_of(&self, s: &Settings) -> Planned {
        if !s.on {
            return Planned::Off;
        }
        match self.location_of(s) {
            Ok(Some(l)) => Planned::On(Box::new(s.plan(l, self.own_folder(s)))),
            Ok(None) => Planned::Broken(no_location()),
            Err(e) => Planned::Broken(e),
        }
    }

    /// The fields of `v` changed in `s`, checked ([`State::cloud_backup`]).
    pub(super) fn cloud_change(&self, s: &mut Settings, v: &Value) -> Result<(), SiteError> {
        if !v["location"].is_null() {
            let id = v["location"].as_str().ok_or("location: its id")?.trim();
            if !id.is_empty() {
                let known = self.storage.here.locations().get(id);
                known.map_err(|e| crate::storage::place_error(&e, "location: "))?;
            }
            s.location = id.to_owned();
            if id.is_empty() && s.on && v["on"].is_null() {
                return Err("location: needed while the backup is on".into());
            }
        }
        s.rules.change(v)?;
        s.parts.change(v)?;
        if let Some(d) = idn_cloud::rules::number(v, "overdue_days", 0, watch::OVERDUE_DAYS_MOST)? {
            s.overdue_days = d;
        }
        match &v["on"] {
            Value::Null => {}
            Value::Bool(on) => {
                if *on && s.location.is_empty() {
                    return Err(no_location());
                }
                s.on = *on;
            }
            _ => return Err("on: true or false".into()),
        }
        // (A plan the machines will be sent: its location can be used here.)
        if s.on
            && let Planned::Broken(why) = self.plan_of(s)
        {
            return Err(why.code.why(format!("location: {why}")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_machine_keeps_a_folder_of_its_own() {
        let mut s = Settings::default();
        let (a, made) = folder_for(&mut s, "3fa9c1aa", "Stage PC");
        assert_eq!((a.as_str(), made), ("Stage PC (3fa9c1)", true));
        // Kept: renamed, it goes on in its folder.
        assert_eq!(
            folder_for(&mut s, "3fa9c1aa", "Lobby").0,
            "Stage PC (3fa9c1)"
        );
        // One of the same name whose fingerprint starts alike: more of it.
        let (b, _) = folder_for(&mut s, "3FA9C1bb", "stage pc");
        assert_eq!(b, "stage pc (3fa9c1bb)");
        assert_ne!(a, b);
        // Kept with the settings.
        let back = Settings::from_json(&s.to_json());
        assert_eq!(back.machines, s.machines);
    }

    #[test]
    fn settings_are_read_back_as_kept() {
        assert_eq!(Settings::from_json(&json!({})), Settings::default());
        let s = Settings {
            on: true,
            location: "loc-1".into(),
            rules: Rules {
                hold_back_percent: 0,
                keep_days: 7,
                ..Default::default()
            },
            parts: Parts {
                recordings: false,
                settings: true,
                ..Default::default()
            },
            overdue_days: 0,
            machines: [("ab".to_owned(), "Stage PC (ab)".to_owned())].into(),
        };
        assert_eq!(Settings::from_json(&s.to_json()), s);
    }
}
