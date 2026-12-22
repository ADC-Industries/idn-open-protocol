//! A remote offered as an S3 store on this machine (`rclone serve s3`), so the parts of
//! IDN that keep files in a bucket ([`idn_s3`]) can keep them in a Google Drive or on an
//! SMB share instead: the files land there under their own names, in a folder named as
//! the bucket, readable without IDN. (A folder is reached without rclone:
//! [`crate::FolderStore`].)
//!
//! rclone listens on this machine only (`127.0.0.1`), behind an access key and a secret
//! made for this run. They, and the remote's sign-in, are given in its environment, not
//! on its command line (which other users of the machine can read). It is kept running
//! ([`idn_common::supervisor::Keeper`]): while it is down, a call to the store fails and
//! the caller tries again, as with any bucket that can't be reached.

use crate::Remote;
use idn_common::supervisor::{ChildSpec, Keeper};
use idn_common::sync::LockOk as _;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a start waits for the store to answer.
const START_WAIT: Duration = Duration::from_secs(20);
/// The name the remote has in rclone's environment.
const NAME: &str = "IDNSTORE";

/// A remote being served as an S3 store.
pub struct ServeS3 {
    /// `None` once stopped ([`ServeS3::halt`]).
    keeper: Mutex<Option<Keeper>>,
    settings: idn_s3::Settings,
    /// The store's client with this run's keys, for making the bucket.
    client: idn_s3::Client,
    /// How often rclone had been started again when the bucket was last made (or found).
    made_at: Mutex<u32>,
}

/// The destination as rclone's environment names a remote, and the place in it. A
/// sign-in is given there only, never on a command line (so a free rclone string, which
/// would stand on one, isn't served).
fn in_environment(remote: &Remote) -> io::Result<(Vec<(String, String)>, String)> {
    let var = |k: &str| format!("RCLONE_CONFIG_{NAME}_{k}");
    match remote {
        Remote::Drive {
            token,
            service_account,
            client_id,
            client_secret,
            folder,
            shared_drive,
        } => {
            let mut env = vec![(var("TYPE"), "drive".to_owned())];
            if service_account.is_empty() {
                env.push((var("SCOPE"), "drive.file".to_owned()));
                env.push((var("TOKEN"), token.clone()));
                if !client_id.is_empty() {
                    env.push((var("CLIENT_ID"), client_id.clone()));
                    env.push((var("CLIENT_SECRET"), client_secret.clone()));
                }
            } else {
                // (It sees only what is shared with it: the whole Drive's scope.)
                env.push((var("SCOPE"), "drive".to_owned()));
                env.push((var("SERVICE_ACCOUNT_CREDENTIALS"), service_account.clone()));
            }
            if !shared_drive.is_empty() {
                env.push((var("TEAM_DRIVE"), shared_drive.clone()));
            }
            Ok((env, folder.trim_matches('/').to_owned()))
        }
        Remote::Smb {
            host,
            port,
            user,
            pass,
            domain,
            share,
            path,
        } => {
            let mut env = vec![
                (var("TYPE"), "smb".to_owned()),
                (var("HOST"), host.clone()),
                (var("USER"), user.clone()),
            ];
            if *port != 0 {
                env.push((var("PORT"), port.to_string()));
            }
            if !domain.is_empty() {
                env.push((var("DOMAIN"), domain.clone()));
            }
            if !pass.is_empty() {
                env.push((var("PASS"), crate::obscure::obscured(pass)));
            }
            let path = path.trim_matches(['/', '\\']);
            let place = if path.is_empty() {
                share.clone()
            } else {
                format!("{share}/{path}")
            };
            Ok((env, place))
        }
        Remote::S3 { .. } => Err(idn_common::err::invalid_input(
            "an S3 store is reached directly, not served again",
        )),
        Remote::Folder { .. } => Err(idn_common::err::invalid_input(
            "a folder is reached directly (FolderStore), not served",
        )),
        Remote::Rclone { .. } => Err(idn_common::err::invalid_input(
            "served as S3: a Google Drive or an SMB share",
        )),
    }
}

impl ServeS3 {
    /// `remote` served as an S3 store whose one bucket is `bucket` (a folder of that name
    /// in the destination's place, made if missing), once it answers. rclone is the
    /// pinned one ([`crate::rclone_path`], checked); its cache is in `work` (made if
    /// missing). Only a Google Drive or an SMB share is served.
    pub fn start(work: &Path, remote: &Remote, bucket: &str) -> io::Result<ServeS3> {
        remote.check()?;
        let (remote_env, place) = in_environment(remote)?;
        let prog = crate::rclone_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, crate::NOT_INSTALLED))?;
        crate::checked(&prog)?;
        std::fs::create_dir_all(work.join("cache"))?;
        let config = work.join("rclone.conf");
        if !config.exists() {
            idn_common::fsutil::write_private(&config, b"")?;
        }
        let port = crate::rc::free_port()?;
        let access = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<10>());
        let secret = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<20>());
        let settings = idn_s3::Settings {
            endpoint: format!("http://127.0.0.1:{port}"),
            bucket: bucket.to_owned(),
            access_key: access.clone(),
            secret_key: secret.clone(),
            path_style: true,
            // (A Drive answers slowly at times; parts are held in rclone as they come.)
            timeout: Duration::from_secs(120),
            ..Default::default()
        };
        // (Checked before anything is started.)
        let client = idn_s3::Client::new(settings.clone())?;
        let mut secrets: BTreeSet<String> = remote
            .secrets()
            .into_iter()
            .filter(|v| v.chars().count() >= 6)
            .collect();
        secrets.insert(secret.clone());
        let known = Arc::new(Mutex::new(secrets));
        let mut spec = ChildSpec::new(prog)
            .args(vec![
                "serve".to_owned(),
                "s3".to_owned(),
                format!("{NAME}:{place}"),
                format!("--addr=127.0.0.1:{port}"),
                format!("--config={}", config.display()),
                format!("--cache-dir={}", work.join("cache").display()),
                "--log-level=NOTICE".to_owned(),
            ])
            .foreign()
            // (rclone reads a list from the environment as CSV, so the pair, which holds
            // the comma itself, is one quoted field; neither key holds a quote.)
            .env("RCLONE_AUTH_KEY", &format!("\"{access},{secret}\""))
            .log_as("rclone")
            .mask(move |t| crate::rc::hide_with(&known, t));
        for (k, v) in &remote_env {
            spec = spec.env(k, v);
        }
        let s = ServeS3 {
            keeper: Mutex::new(Some(Keeper::start(spec))),
            settings,
            client,
            made_at: Mutex::new(0),
        };
        // Ready once the bucket can be made (or is there) with this run's keys: another
        // program on the port doesn't know them.
        let end = Instant::now() + START_WAIT;
        loop {
            match s.client.create_bucket().and_then(|()| s.client.check()) {
                Ok(()) => {
                    let now = s.restarts();
                    *s.made_at.lock_ok() = now;
                    return Ok(s);
                }
                Err(e) if Instant::now() >= end => {
                    let line = s.state_line();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("rclone's S3 store didn't start ({e}){line}"),
                    ));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }

    /// Its last line, as `: LINE` (or nothing).
    fn state_line(&self) -> String {
        self.keeper
            .lock_ok()
            .as_ref()
            .map(|k| k.state().line)
            .filter(|l| !l.is_empty())
            .map(|l| format!(": {l}"))
            .unwrap_or_default()
    }

    /// The store's settings for [`idn_s3::Client`]: this machine's address, this run's
    /// keys, the one bucket.
    pub fn settings(&self) -> &idn_s3::Settings {
        &self.settings
    }

    /// To call before each use of the store: the bucket is made again after rclone was
    /// started again (rclone learns its buckets when it starts, and a share that came
    /// back empty, or whose folder was deleted, had none for it, so every write was
    /// refused from then on).
    pub fn ready(&self) -> io::Result<()> {
        let now = self.restarts();
        let mut made = self.made_at.lock_ok();
        if *made != now {
            self.client.create_bucket()?;
            *made = now;
        }
        Ok(())
    }

    /// How often rclone was started again so far.
    fn restarts(&self) -> u32 {
        self.keeper
            .lock_ok()
            .as_ref()
            .map_or(0, |k| k.state().restarts)
    }

    /// Whether it is running now.
    pub fn running(&self) -> bool {
        self.keeper.lock_ok().as_ref().is_some_and(|k| k.state().up)
    }

    /// Whether it stopped too often and isn't started again.
    pub fn gave_up(&self) -> bool {
        self.keeper
            .lock_ok()
            .as_ref()
            .is_none_or(|k| k.state().gave_up)
    }

    /// Stops it and waits for its end: every call to the store after fails.
    pub fn halt(&self) {
        let k = self.keeper.lock_ok().take();
        if let Some(k) = k {
            k.stop();
        }
    }
}

impl Drop for ServeS3 {
    fn drop(&mut self) {
        self.halt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_goes_in_the_environment_or_is_refused() {
        let drive = Remote::Drive {
            token: "{\"access_token\":\"tttttttt\"}".into(),
            service_account: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            folder: "/IDN/clips/".into(),
            shared_drive: String::new(),
        };
        let (env, place) = in_environment(&drive).unwrap();
        assert_eq!(place, "IDN/clips");
        assert!(env.contains(&("RCLONE_CONFIG_IDNSTORE_TYPE".into(), "drive".into())));
        assert!(env.contains(&("RCLONE_CONFIG_IDNSTORE_SCOPE".into(), "drive.file".into())));
        assert!(!env.iter().any(|(k, _)| k.ends_with("CLIENT_ID")));
        assert!(!env.iter().any(|(k, _)| k.ends_with("TEAM_DRIVE")));
        // A shared drive: its ID as rclone's setting for one.
        let mut shared = drive.clone();
        if let Remote::Drive { shared_drive, .. } = &mut shared {
            *shared_drive = "0ABcd-ef_12".into();
        }
        let (env, _) = in_environment(&shared).unwrap();
        assert!(env.contains(&(
            "RCLONE_CONFIG_IDNSTORE_TEAM_DRIVE".into(),
            "0ABcd-ef_12".into()
        )));
        // A service account: its key as rclone's credentials, the whole Drive's scope, no
        // token or client; a shared drive as before.
        let key = r#"{"type":"service_account","client_email":"c@p.iam.gserviceaccount.com","private_key":"-----BEGIN TEST KEY-----\nsssssss\n-----END TEST KEY-----\n"}"#;
        let sa = Remote::Drive {
            token: String::new(),
            service_account: key.into(),
            client_id: "id.apps.googleusercontent.com".into(),
            client_secret: "client-secret".into(),
            folder: "IDN".into(),
            shared_drive: "0ABcd-ef_12".into(),
        };
        let (env, place) = in_environment(&sa).unwrap();
        assert_eq!(place, "IDN");
        assert!(env.contains(&(
            "RCLONE_CONFIG_IDNSTORE_SERVICE_ACCOUNT_CREDENTIALS".into(),
            key.into()
        )));
        assert!(env.contains(&("RCLONE_CONFIG_IDNSTORE_SCOPE".into(), "drive".into())));
        assert!(env.contains(&(
            "RCLONE_CONFIG_IDNSTORE_TEAM_DRIVE".into(),
            "0ABcd-ef_12".into()
        )));
        for k in ["_TOKEN", "_CLIENT_ID", "_CLIENT_SECRET"] {
            assert!(!env.iter().any(|(n, _)| n.ends_with(k)), "{k}");
        }
        assert!(sa.secrets().iter().any(|s| s == key));
        let smb = Remote::Smb {
            host: "nas.local".into(),
            port: 4450,
            user: "idn".into(),
            pass: "hunter2hunter2".into(),
            domain: "CHURCH".into(),
            share: "media".into(),
            path: "/voice/".into(),
        };
        let (env, place) = in_environment(&smb).unwrap();
        assert_eq!(place, "media/voice");
        assert!(env.contains(&("RCLONE_CONFIG_IDNSTORE_PORT".into(), "4450".into())));
        assert!(env.contains(&("RCLONE_CONFIG_IDNSTORE_DOMAIN".into(), "CHURCH".into())));
        let pass = env.iter().find(|(k, _)| k.ends_with("_PASS")).unwrap();
        assert!(!pass.1.contains("hunter2"));
        // A folder is reached without rclone.
        assert!(
            in_environment(&Remote::Folder {
                path: "/srv/store".into(),
                mount: None,
                create: false,
            })
            .is_err()
        );
        assert!(
            in_environment(&Remote::Rclone {
                fs: "sftp,host=h,pass=p:".into()
            })
            .is_err()
        );
    }
}
