//! The cloud backup's settings as kept ([`CLOUD_FILE`]), the plan they make ([`Planned`])
//! and each machine's folder in the remote ([`folder_for`]).

use super::*;

/// The settings' file in the Site Manager's folder.
pub(super) const CLOUD_FILE: &str = "cloud-backup.json";
/// What is asked of a person when the kept sign-in can't be opened here.
pub(super) const SIGN_IN_AGAIN: &str = "the sign-in can't be opened here: set the remote again";
/// Refused with no remote set.
pub(super) const NO_REMOTE: &str =
    "no remote set (cloud_backup's remote, or a Google Drive sign-in)";

/// The settings as kept.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Settings {
    pub on: bool,
    /// The remote's sign-in sealed ([`Sealed`]); "" none yet.
    pub sealed: String,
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
            sealed: String::new(),
            rules: Rules::default(),
            parts: Parts::default(),
            overdue_days: watch::OVERDUE_DAYS,
            machines: BTreeMap::new(),
        }
    }
}

impl Settings {
    fn to_json(&self) -> Value {
        let mut v = json!({"on": self.on, "sealed": self.sealed,
            "overdue_days": self.overdue_days, "machines": self.machines});
        self.rules.put(&mut v);
        self.parts.put(&mut v);
        v
    }

    pub(super) fn from_json(v: &Value) -> Settings {
        Settings {
            on: v["on"] == true,
            sealed: v["sealed"].as_str().unwrap_or("").to_owned(),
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

    /// The plan for the machine whose folder is `machine`, its `remote` opened (no jobs).
    pub(super) fn plan(&self, remote: Remote, machine: String) -> Plan {
        Plan::of(&self.rules, remote, machine)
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
    /// On, but the remote's sign-in can't be opened here, and why: nothing can be copied
    /// from here nor a plan sent, and none is taken back either.
    Broken(String),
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
            Planned::Broken(why) => Some(why),
            _ => None,
        }
    }
}

/// A sign-in as last opened: what it was opened from (its sealed text, and when the key's
/// file was written) and what came of it.
type OpenedAs = (
    String,
    Option<std::time::SystemTime>,
    Result<Remote, String>,
);

/// The last sign-in opened: opened again only once it, or the key, changes (the machines
/// are looked at every few seconds).
#[derive(Default)]
pub(super) struct Opened(Mutex<Option<OpenedAs>>);

impl Opened {
    fn open(&self, dir: &Path, sealed: &str) -> Result<Remote, String> {
        let key = std::fs::metadata(dir.join(idn_cloud::sealed::KEY_FILE))
            .and_then(|m| m.modified())
            .ok();
        let mut last = self.0.lock_ok();
        if let Some((s, k, r)) = last.as_ref()
            && s == sealed
            && *k == key
        {
            return r.clone();
        }
        let r = Sealed::new(dir)
            .map_err(|e| format!("this machine's key: {e}"))
            .and_then(|s| s.open(sealed).map_err(|e| e.to_string()))
            .and_then(|plain| {
                let v: Value = serde_json::from_slice(&plain)
                    .map_err(|_| "its sealed part isn't a remote".to_owned())?;
                Remote::from_json(&v)
            });
        *last = Some((sealed.to_owned(), key, r.clone()));
        r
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

    /// The remote, its sign-in opened; `None` when none is set.
    pub(super) fn remote_of(&self, s: &Settings) -> Result<Option<Remote>, String> {
        if s.sealed.is_empty() {
            return Ok(None);
        }
        self.cloud.opened.open(&self.dir, &s.sealed).map(Some)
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
        match self.remote_of(s) {
            Ok(Some(remote)) => Planned::On(Box::new(s.plan(remote, self.own_folder(s)))),
            Ok(None) => Planned::Broken("no remote is set".into()),
            Err(e) => Planned::Broken(e),
        }
    }

    /// The fields of `v` changed in `s`, checked ([`State::cloud_backup`]).
    pub(super) fn cloud_change(&self, s: &mut Settings, v: &Value) -> Result<(), String> {
        if !v["remote"].is_null() {
            let r = Remote::from_json(&v["remote"])?;
            if let Remote::Folder { path, .. } = &r
                && !Path::new(path).is_absolute()
            {
                return Err("remote: a folder's full path".into());
            }
            s.sealed = Sealed::new(&self.dir)
                .map_err(|e| format!("this machine's key: {e}"))?
                .seal(r.to_json().to_string().as_bytes());
        }
        s.rules.change(v)?;
        s.parts.change(v)?;
        if let Some(d) = idn_cloud::rules::number(v, "overdue_days", 0, watch::OVERDUE_DAYS_MOST)? {
            s.overdue_days = d;
        }
        match &v["on"] {
            Value::Null => {}
            Value::Bool(on) => {
                if *on && s.sealed.is_empty() {
                    return Err("where to first (remote, or a Google Drive sign-in)".into());
                }
                s.on = *on;
            }
            _ => return Err("on: true or false".into()),
        }
        // (A plan the machines will be sent: its sign-in opens here.)
        if s.on && self.plan_of(s).plan().is_none() {
            return Err(SIGN_IN_AGAIN.into());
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
            sealed: "x".into(),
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

    /// A sign-in is opened once, and again when it or this machine's key changes.
    #[test]
    fn a_sign_in_is_opened_again_when_its_key_changes() {
        let d = idn_common::testing::TempDir::new("idn-sm-cloud-opened");
        let remote = json!({"kind": "folder", "path": "/mnt/nas"});
        let sealed = Sealed::new(d.path())
            .unwrap()
            .seal(remote.to_string().as_bytes());
        let o = Opened::default();
        for _ in 0..2 {
            assert_eq!(
                o.open(d.path(), &sealed).unwrap().to_json()["path"],
                "/mnt/nas"
            );
        }
        std::fs::remove_file(d.join(idn_cloud::sealed::KEY_FILE)).unwrap();
        assert!(o.open(d.path(), &sealed).is_err());
        assert!(o.open(d.path(), &sealed).is_err());
    }
}
