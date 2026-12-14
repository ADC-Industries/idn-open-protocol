//! Backup to the cloud (idn-site-manager.md §SM.8.2): set up once here for the whole site,
//! each machine doing its part through rclone (`idn_cloud`): this Site Manager copies its
//! scheduled site backups' folder (§N.42); each machine that holds the media library or
//! recordings is sent the plan ([`idn_cloud::LINK_CLOUD`]) and copies those. Copies are
//! readable without IDN (files under their names; site backups as the `.idnsite` files
//! they are).
//!
//! Kept in [`CLOUD_FILE`]: where (its sign-in sealed with this machine's key,
//! [`idn_cloud::Sealed`], the key in [`idn_cloud::sealed::KEY_FILE`], which site backups
//! leave out: a restore to another machine signs in again), when, how fast, and what.

use super::*;
use idn_cloud::{Backup, Job, Plan, Remote, Sealed};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The settings' file in the Site Manager's folder.
pub(super) const CLOUD_FILE: &str = "cloud-backup.json";
/// rclone's working folder (its config and cache), left out of site backups.
pub(super) const CLOUD_WORK: &str = "cloud";
/// A machine is told the plan again, and asked how its copy is doing, this often.
const ASK_EVERY: u64 = 300;
/// How long a machine is waited for.
const MACHINE_WAIT: Duration = Duration::from_secs(10);
/// A Google sign-in not finished in this long is let go of.
const SIGN_IN_LIFE: Duration = Duration::from_secs(15 * 60);

/// What runs: the site backups' copy, a sign-in under way, what each machine said.
#[derive(Default)]
pub(super) struct Running {
    backup: Option<(String, Backup)>,
    sign_in: Option<(std::time::Instant, idn_cloud::drive::SignIn)>,
    /// Machine → (the plan it was sent, when, its answer).
    machines: BTreeMap<String, (String, u64, Value)>,
}

/// The settings as kept.
#[derive(Debug, Clone, Default, PartialEq)]
struct Settings {
    on: bool,
    /// The remote's sign-in sealed ([`Sealed`]); "" none yet.
    sealed: String,
    /// The plan's other parts ([`Plan::to_json`] but `remote`).
    folder: String,
    from_hour: u8,
    to_hour: u8,
    limit: String,
    keep_days: u32,
    site: bool,
    library: bool,
    recordings: bool,
}

impl Settings {
    fn to_json(&self) -> Value {
        json!({"on": self.on, "sealed": self.sealed, "folder": self.folder,
            "from_hour": self.from_hour, "to_hour": self.to_hour, "limit": self.limit,
            "keep_days": self.keep_days, "site": self.site, "library": self.library,
            "recordings": self.recordings})
    }

    fn from_json(v: &Value) -> Settings {
        Settings {
            on: v["on"] == true,
            sealed: v["sealed"].as_str().unwrap_or("").to_owned(),
            folder: v["folder"].as_str().unwrap_or("IDN").to_owned(),
            from_hour: v["from_hour"].as_u64().filter(|h| *h < 24).unwrap_or(1) as u8,
            to_hour: v["to_hour"].as_u64().filter(|h| *h < 24).unwrap_or(5) as u8,
            limit: v["limit"].as_str().unwrap_or("").to_owned(),
            keep_days: v["keep_days"].as_u64().unwrap_or(30).clamp(1, 3650) as u32,
            site: v["site"].as_bool().unwrap_or(true),
            library: v["library"].as_bool().unwrap_or(true),
            recordings: v["recordings"].as_bool().unwrap_or(true),
        }
    }
}

fn load(dir: &Path) -> Settings {
    let v: Option<Value> =
        idn_common::fsutil::load_json(&dir.join(CLOUD_FILE)).unwrap_or_else(|e| {
            idn_open_protocol::log::log(&format!("cloud backup: {e}"));
            None
        });
    Settings::from_json(&v.unwrap_or_else(|| json!({})))
}

fn store(dir: &Path, s: &Settings) -> io::Result<()> {
    idn_common::fsutil::write_private(
        &dir.join(CLOUD_FILE),
        serde_json::to_vec_pretty(&s.to_json())
            .map_err(io::Error::other)?
            .as_slice(),
    )?;
    crate::files::changed(dir);
    Ok(())
}

impl State {
    fn sealed(&self) -> Result<Sealed, String> {
        Sealed::new(&self.dir).map_err(|e| format!("this machine's key: {e}"))
    }

    /// The remote, its sign-in opened; `None` when none is set.
    fn remote_of(&self, s: &Settings) -> Result<Option<Remote>, String> {
        if s.sealed.is_empty() {
            return Ok(None);
        }
        let plain = self.sealed()?.open(&s.sealed).map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_slice(&plain).map_err(|e| e.to_string())?;
        Remote::from_json(&v).map(Some)
    }

    /// The whole plan (no jobs), when on with a remote.
    fn plan_of(&self, s: &Settings) -> Option<Plan> {
        if !s.on {
            return None;
        }
        let remote = self.remote_of(s).ok().flatten()?;
        Some(Plan {
            remote,
            folder: s.folder.clone(),
            jobs: Vec::new(),
            from_hour: s.from_hour,
            to_hour: s.to_hour,
            limit: s.limit.clone(),
            keep_days: s.keep_days,
        })
    }

    /// `cloud_backup {on?, remote?, folder?, from_hour?, to_hour?, limit?, keep_days?,
    /// site?, library?, recordings?}` (admins): the fields given. `remote`: `{"kind":
    /// "folder"|"s3"|"rclone", …}` with its sign-in (Google Drive: [`State::cloud_drive_finish`]).
    pub(super) fn cloud_backup(&self, v: &Value) -> Result<(), String> {
        let mut s = load(&self.dir);
        if !v["remote"].is_null() {
            let r = Remote::from_json(&v["remote"])?;
            if let Remote::Folder { path } = &r
                && !Path::new(path).is_absolute()
            {
                return Err("remote: a folder's full path".into());
            }
            s.sealed = self.sealed()?.seal(r.to_json().to_string().as_bytes());
        }
        if let Some(f) = v["folder"].as_str() {
            let f = f.trim().trim_matches('/');
            if f.contains("..") || f.contains(':') {
                return Err("folder: a plain folder name in the remote".into());
            }
            s.folder = f.to_owned();
        }
        for (k, h) in [("from_hour", &mut s.from_hour), ("to_hour", &mut s.to_hour)] {
            if let Some(x) = v[k].as_u64() {
                if x > 23 {
                    return Err(format!("{k}: 0 to 23"));
                }
                *h = x as u8;
            }
        }
        if let Some(l) = v["limit"].as_str() {
            s.limit = l.trim().to_owned();
        }
        if let Some(d) = v["keep_days"].as_u64() {
            if !(1..=3650).contains(&d) {
                return Err("keep_days: 1 to 3650".into());
            }
            s.keep_days = d as u32;
        }
        for (k, b) in [
            ("site", &mut s.site),
            ("library", &mut s.library),
            ("recordings", &mut s.recordings),
        ] {
            if let Some(x) = v[k].as_bool() {
                *b = x;
            }
        }
        if let Some(on) = v["on"].as_bool() {
            if on && s.sealed.is_empty() {
                return Err("where to first (remote, or a Google Drive sign-in)".into());
            }
            s.on = on;
        }
        // (Checked as a machine will take it.)
        if s.on {
            let mut whole = self
                .plan_of(&s)
                .ok_or("the sign-in can't be opened here: set the remote again")?
                .to_json();
            whole["limit"] = json!(s.limit);
            Plan::from_json(&whole)?;
        }
        store(&self.dir, &s).map_err(|e| e.to_string())?;
        self.log(&format!(
            "cloud backup: {} ({}–{} h{})",
            if s.on { "on" } else { "off" },
            s.from_hour,
            s.to_hour,
            if s.limit.is_empty() {
                String::new()
            } else {
                format!(", at most {}/s", s.limit)
            }
        ));
        // Followed at once: the copy here, and every machine told again.
        self.cloud.lock_ok().machines.clear();
        self.cloud_tick();
        Ok(())
    }

    /// Copies now, outside the hours too: here, and on every machine.
    pub(super) fn cloud_backup_now(&self) -> Result<(), String> {
        let s = load(&self.dir);
        if !s.on {
            return Err("cloud backup is off".into());
        }
        self.cloud_tick();
        if let Some((_, b)) = &self.cloud.lock_ok().backup {
            b.run_now();
        }
        let link = self.link_side.lock_ok().clone();
        if let Some(link) = link {
            for d in self.authority.devices() {
                if !d.revoked && link.online(&d.fingerprint) {
                    let _ = link.request(
                        &d.fingerprint,
                        idn_cloud::LINK_CLOUD,
                        br#"{"now": true}"#.to_vec(),
                        MACHINE_WAIT,
                    );
                }
            }
        }
        Ok(())
    }

    /// `cloud_drive_start {client_id?, client_secret?}` → `{"url"}`: Google's consent page
    /// for a Drive sign-in, to open in the person's browser.
    pub(super) fn cloud_drive_start(&self, v: &Value) -> Result<Value, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        // (One at a time: rclone waits on one port for it.)
        self.cloud.lock_ok().sign_in = None;
        let si = idn_cloud::drive::SignIn::start(&s("client_id"), &s("client_secret"))
            .map_err(|e| e.to_string())?;
        let url = si.consent_url().to_owned();
        self.cloud.lock_ok().sign_in = Some((std::time::Instant::now(), si));
        Ok(json!({ "url": url }))
    }

    /// `cloud_drive_finish {url, folder?, client_id?, client_secret?}`: the address the
    /// browser went to after agreeing, pasted back: the Drive becomes where copies go.
    pub(super) fn cloud_drive_finish(&self, v: &Value) -> Result<(), String> {
        let si = self
            .cloud
            .lock_ok()
            .sign_in
            .take()
            .filter(|(at, _)| at.elapsed() < SIGN_IN_LIFE)
            .map(|(_, si)| si)
            .ok_or("no sign-in under way (start it again)")?;
        let token = si
            .finish(v["url"].as_str().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let r = Remote::Drive {
            token,
            client_id: s("client_id"),
            client_secret: s("client_secret"),
            folder: if s("folder").is_empty() {
                "IDN".into()
            } else {
                s("folder")
            },
        };
        self.cloud_backup(&json!({ "remote": r.to_json() }))
    }

    /// Once a minute: the copy here as the settings say, and each online machine told the
    /// plan (again every few minutes, which also asks how its copy is doing).
    pub(super) fn cloud_tick(&self) {
        let s = load(&self.dir);
        let plan = self.plan_of(&s);
        // Here: the site backups' folder.
        let here = plan.clone().filter(|_| s.site).map(|mut p| {
            p.jobs.push(Job {
                name: "site".into(),
                source: self.backups_folder(),
                exclude: Vec::new(),
            });
            p
        });
        let key = here
            .as_ref()
            .map(|p| format!("{:?}", (p.to_json(), &p.jobs)))
            .unwrap_or_default();
        {
            let mut c = self.cloud.lock_ok();
            if c.backup.as_ref().map(|(k, _)| k.as_str()) != Some(key.as_str()) {
                c.backup = here.map(|p| (key.clone(), Backup::start(self.dir.join(CLOUD_WORK), p)));
            }
        }
        // The machines.
        let Some(link) = self.link_side.lock_ok().clone() else {
            return;
        };
        let msg = json!({"plan": plan.as_ref().map(Plan::to_json), "library": s.library,
            "recordings": s.recordings})
        .to_string();
        let now = idn_common::epoch::secs();
        for d in self.authority.devices() {
            let fp = d.fingerprint;
            if d.revoked || !link.online(&fp) {
                continue;
            }
            let due = self
                .cloud
                .lock_ok()
                .machines
                .get(&fp)
                .is_none_or(|(sent, at, _)| *sent != msg || now.saturating_sub(*at) >= ASK_EVERY);
            if !due {
                continue;
            }
            let answer = match link.request(
                &fp,
                idn_cloud::LINK_CLOUD,
                msg.clone().into_bytes(),
                MACHINE_WAIT,
            ) {
                Ok((st, body)) if st == idn_link::wire::ST_OK => {
                    serde_json::from_slice(&body).unwrap_or(Value::Null)
                }
                Ok((_, body)) => json!({ "error": String::from_utf8_lossy(&body) }),
                Err(e) => json!({ "error": e.to_string() }),
            };
            self.cloud
                .lock_ok()
                .machines
                .insert(fp, (msg.clone(), now, answer));
        }
    }

    /// For the status: the settings (never the sign-in), the copy here, each machine's.
    pub(super) fn cloud_state(&self) -> Value {
        let s = load(&self.dir);
        let remote = self
            .remote_of(&s)
            .map(|r| r.map(|r| r.public_json()))
            .unwrap_or_else(|e| Some(json!({ "error": e })));
        let c = self.cloud.lock_ok();
        let machines: serde_json::Map<String, Value> = c
            .machines
            .iter()
            .map(|(fp, (_, at, a))| (fp.clone(), json!({"at": at, "answer": a})))
            .collect();
        json!({
            "on": s.on, "remote": remote, "folder": s.folder, "from_hour": s.from_hour,
            "to_hour": s.to_hour, "limit": s.limit, "keep_days": s.keep_days,
            "site": s.site, "library": s.library, "recordings": s.recordings,
            "here": c.backup.as_ref().map(|(_, b)| b.status()),
            "signing_in": c.sign_in.is_some(),
            "machines": machines,
            "rclone": idn_cloud::RCLONE_VERSION,
        })
    }
}
