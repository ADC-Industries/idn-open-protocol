//! Where copies go: a cloud store or a folder, as rclone reaches it (a folder is also
//! reached without rclone, [`crate::FolderPlace`]). Each is given to rclone whole in each
//! call (an rclone "connection string", `:s3,provider=…:bucket/path`), so no sign-in is
//! ever written to rclone's own config.

use crate::path::join;
use serde_json::{Value, json};
use std::io;
use std::path::{Component, Path, PathBuf};

/// A place copies go to, with its sign-in (never part of its `Debug` form).
#[derive(Clone, PartialEq, Eq)]
pub enum Remote {
    /// A folder on this machine or a share mounted on it (two buildings on one network,
    /// no cloud account).
    Folder {
        path: String,
        /// The mounted share the folder is on (an NFS or other mount; the folder is
        /// inside it), if it is on one: nothing is written or read while that share
        /// isn't mounted ([`crate::mount`]).
        mount: Option<String>,
        /// The folder made when it isn't there, at the first write (after its mount, when
        /// it names one, was found mounted: never on the disk under a share that isn't).
        /// Not set: a folder that isn't there is an error, as a disk that was taken out.
        create: bool,
    },
    /// A share of an SMB server (a Windows share, a NAS), reached by rclone itself:
    /// nothing is mounted on this machine.
    Smb {
        /// The server's name or address.
        host: String,
        /// 0: the usual one (445).
        port: u16,
        /// (A server that takes guests: `guest`, with no password.)
        user: String,
        pass: String,
        /// Empty: the server's default (`WORKGROUP`).
        domain: String,
        share: String,
        /// A folder in the share ("" its top).
        path: String,
    },
    /// An S3-compatible store (AWS, Backblaze B2, Wasabi, MinIO…).
    S3 {
        /// rclone's name for it: `AWS`, `Wasabi`, `Minio`, `Other`…
        provider: String,
        /// Its address (empty: the provider's own).
        endpoint: String,
        region: String,
        access_key: String,
        secret_key: String,
        bucket: String,
        /// A folder in the bucket ("" its top).
        path: String,
        /// How the bucket is named to the store: `true` in the address's path, `false` in
        /// its host name. `None`: in the path when an `endpoint` is given, as the stores
        /// people run themselves take it, else in the host name, as Amazon asks.
        path_style: Option<bool>,
        /// A file (PEM) of the certificate authority the store's certificate is checked
        /// with, on the machine that reaches it, for a store with one of its own. (Used by
        /// IDN's own client; rclone checks with the system's.)
        ca: Option<String>,
    },
    /// Google Drive, signed in as a person ([`crate::drive`]: only what IDN made is
    /// reachable) or as a service account (what is shared with that account).
    Drive {
        /// A person's sign-in rclone gave (JSON); empty with a service account.
        token: String,
        /// A Google service account's key (the key file's JSON text); empty: a person's
        /// sign-in (`token`). One of the two is given, never both.
        service_account: String,
        /// A church's own Google client (better limits); empty: rclone's. (Not used with
        /// a service account.)
        client_id: String,
        client_secret: String,
        /// The folder in the Drive copies go to.
        folder: String,
        /// Empty: the signed-in person's own Drive; else the ID of a shared drive the
        /// folder is in (rclone's `team_drive`): letters, digits, `-` and `_`.
        shared_drive: String,
    },
    /// Any other rclone remote, as rclone writes it (`:sftp,host=…,user=…:path`), for what the
    /// others don't cover. One that names a folder of this machine, starts a program or sets
    /// rclone's own options is refused ([`Remote::check`]).
    Rclone { fs: String },
}

/// Which places a caller may name ([`Remote::allowed`]): for a way in that is open to others
/// than the machine's administrators.
#[derive(Debug, Clone, Copy)]
pub struct Allowed<'a> {
    /// Whether a raw rclone remote ([`Remote::Rclone`]) may be named.
    pub raw_rclone: bool,
    /// The folders a [`Remote::Folder`], and the `ca` file of a [`Remote::S3`], must be, or be
    /// in; `None`: any.
    pub folders: Option<&'a [PathBuf]>,
    /// What the host's settings for `folders` and for `raw_rclone` are called, for a refusal
    /// to name them; `None`: it says only that it can't be.
    pub settings: Option<[&'static str; 2]>,
}

impl Allowed<'static> {
    /// Every place whose settings can be used.
    pub const ANY: Allowed<'static> = Allowed {
        raw_rclone: true,
        folders: None,
        settings: None,
    };
    /// Every place but a raw rclone remote.
    pub const NO_RAW: Allowed<'static> = Allowed {
        raw_rclone: false,
        folders: None,
        settings: None,
    };
}

/// `p` with every link and `..` in the part of it that is there followed. `None`: a link in
/// it leads nowhere, a part of it can't be looked at (what is behind that isn't known), or the
/// part still to be made has a `..`.
fn followed(p: &Path) -> Option<PathBuf> {
    for up in p.ancestors() {
        match up.canonicalize() {
            Ok(real) => {
                let rest = p.strip_prefix(up).ok()?;
                let plain = rest.components().all(|c| matches!(c, Component::Normal(_)));
                return plain.then(|| real.join(rest));
            }
            // (A link that leads nowhere yet is there too.)
            Err(e) if e.kind() == io::ErrorKind::NotFound && up.symlink_metadata().is_err() => {}
            Err(_) => return None,
        }
    }
    None
}

/// Whether `path` is one of `folders` or in one, wherever the links in it lead. (One of
/// `folders` may be still to be made.)
fn is_in(path: &Path, folders: &[PathBuf]) -> bool {
    // (A network path is refused before it is looked at: looking signs in to that computer.)
    if !path.is_absolute() || idn_common::fsutil::on_network(path) {
        return false;
    }
    let Some(real) = followed(path) else {
        return false;
    };
    folders
        .iter()
        .filter_map(|f| followed(f))
        .any(|f| real.starts_with(f))
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Remote({})", self.public_json())
    }
}

/// A value in a connection string: as is when plain, else quoted (`'` doubled inside).
fn quoted(v: &str) -> String {
    if v.is_empty()
        || v.chars()
            .any(|c| matches!(c, ',' | ':' | '\'' | '"' | '=') || c.is_whitespace())
    {
        format!("'{}'", v.replace('\'', "''"))
    } else {
        v.to_owned()
    }
}

/// The `client_email` of a service account's key (`text`, the key file's JSON), once the
/// key is one: its `type` is `service_account` and it has a `client_email` and a
/// `private_key`. The error says what is missing, never what the text holds.
fn service_account_email(text: &str) -> Result<String, &'static str> {
    let v: Value = serde_json::from_str(text)
        .map_err(|_| "service_account: not JSON (the key file's text is needed)")?;
    if v["type"].as_str() != Some("service_account") {
        return Err(
            "service_account: not a service account's key (its type isn't service_account)",
        );
    }
    let email = v["client_email"].as_str().unwrap_or("").trim();
    if email.is_empty() {
        return Err("service_account: the key has no client_email");
    }
    if v["private_key"].as_str().unwrap_or("").trim().is_empty() {
        return Err("service_account: the key has no private_key");
    }
    Ok(email.to_owned())
}

/// A key as it may be shown: its last 4 characters (`…1a2b`), enough to tell keys apart;
/// nothing for a key shorter than 8.
fn masked(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 8 {
        return String::new();
    }
    let last: String = chars[chars.len() - 4..].iter().collect();
    format!("…{last}")
}

/// An S3 store's JSON `v` with the two settings most stores don't need, each only when set.
fn with_s3_extras(mut v: Value, path_style: Option<bool>, ca: Option<&str>) -> Value {
    if let Some(p) = path_style {
        v["path_style"] = json!(p);
    }
    if let Some(c) = ca {
        v["ca"] = json!(c);
    }
    v
}

impl Remote {
    /// Its kind's name, as in its JSON: `folder`, `smb`, `s3`, `drive`, `rclone`.
    pub fn kind(&self) -> &'static str {
        match self {
            Remote::Folder { .. } => "folder",
            Remote::Smb { .. } => "smb",
            Remote::S3 { .. } => "s3",
            Remote::Drive { .. } => "drive",
            Remote::Rclone { .. } => "rclone",
        }
    }

    /// Whether its settings can be used (nothing is reached).
    pub fn check(&self) -> io::Result<()> {
        let bad = |what: &str| Err(idn_common::err::invalid_input(what));
        match self {
            Remote::Folder { path, mount, .. } => {
                if path.trim().is_empty() {
                    return bad("path: needed");
                }
                // (A relative one is under whatever folder the program was started in.)
                if !Path::new(path).is_absolute() {
                    return bad("path: a full path");
                }
                if mount
                    .as_deref()
                    .is_some_and(|m| !Path::new(m).is_absolute())
                {
                    return bad("mount: a full path");
                }
                if let Some(m) = mount
                    && !Path::new(path).starts_with(Path::new(m))
                {
                    return bad("mount: the folder must be inside it");
                }
                Ok(())
            }
            Remote::Smb {
                host,
                user,
                pass,
                share,
                ..
            } => {
                if host.is_empty() || host.contains(['/', '\\', ' ', ',', ':', '\'']) {
                    return bad("host: the server's name or address");
                }
                if share.is_empty() || share.contains(['/', '\\', ':']) {
                    return bad("share: the share's name");
                }
                if user.is_empty() {
                    return bad("user: needed (a server that takes guests: guest)");
                }
                if pass.contains(['\n', '\r']) {
                    return bad("pass: one line");
                }
                Ok(())
            }
            Remote::Drive {
                token,
                service_account,
                shared_drive,
                ..
            } => {
                match (token.is_empty(), service_account.is_empty()) {
                    (true, true) => {
                        return bad(
                            "token or service_account: one is needed (a person's sign-in, or a \
                             service account's key)",
                        );
                    }
                    (false, false) => {
                        return bad("token and service_account: one of them, not both");
                    }
                    (true, false) => {
                        service_account_email(service_account)
                            .map_err(idn_common::err::invalid_input)?;
                    }
                    (false, true) => {}
                }
                if !shared_drive
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                {
                    return bad("shared_drive: a shared drive's ID (letters, digits, - and _)");
                }
                Ok(())
            }
            Remote::S3 { region, .. } => {
                // (It stands in the address of a store with none of its own.)
                if !region
                    .trim()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                {
                    return bad("region: letters, digits, -, _ and .");
                }
                Ok(())
            }
            Remote::Rclone { fs } => crate::raw::check(fs).or_else(bad),
        }
    }

    /// Whether the caller that `by` stands for may name it. (Its settings are
    /// [`Remote::check`]'s.) The error: [`io::ErrorKind::PermissionDenied`].
    pub fn allowed(&self, by: &Allowed<'_>) -> io::Result<()> {
        let no = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        let outside = |path: &str| by.folders.is_some_and(|f| !is_in(Path::new(path), f));
        let not_in = |field: &str| match by.settings {
            Some([folders, _]) => format!(
                "{field}: not inside a folder this program lets storage locations be in \
                 ({folders})"
            ),
            None => format!("{field}: not in a folder that can be named here"),
        };
        match self {
            Remote::Folder { path, .. } if outside(path) => no(not_in("path")),
            Remote::S3 { ca: Some(ca), .. } if outside(ca) => no(not_in("ca")),
            Remote::Rclone { .. } if !by.raw_rclone => no(match by.settings {
                Some([_, raw]) => format!(
                    "kind: rclone remotes aren't taken here ({raw} is off); use another kind"
                ),
                None => "kind: a raw rclone remote can't be named here".into(),
            }),
            Remote::Folder { .. }
            | Remote::S3 { .. }
            | Remote::Smb { .. }
            | Remote::Drive { .. }
            | Remote::Rclone { .. } => Ok(()),
        }
    }

    /// An error while the folder's mount (if it names one) isn't mounted: to ask before
    /// each use, so nothing lands on the disk under a share that dropped.
    pub fn mounted(&self) -> io::Result<()> {
        match self {
            Remote::Folder { mount: Some(m), .. } => crate::mount::check(m),
            _ => Ok(()),
        }
    }

    /// Its secrets (each as it is).
    pub fn secrets(&self) -> Vec<String> {
        match self {
            Remote::Folder { .. } => Vec::new(),
            Remote::Smb { pass, .. } => vec![pass.clone()],
            // (Whatever its connection string names as one.)
            Remote::Rclone { fs } => crate::rc::secrets_in(fs),
            Remote::S3 {
                access_key,
                secret_key,
                ..
            } => vec![secret_key.clone(), access_key.clone()],
            Remote::Drive {
                token,
                service_account,
                client_secret,
                ..
            } => {
                let mut s = vec![
                    token.clone(),
                    service_account.clone(),
                    client_secret.clone(),
                ];
                // (Its key on its own too, as an error may repeat it.)
                if let Ok(v) = serde_json::from_str::<Value>(service_account)
                    && let Some(k) = v["private_key"].as_str()
                {
                    s.push(k.to_owned());
                }
                s
            }
        }
    }

    /// `text` (an error about it) without its secrets: each of them, wherever it stands
    /// (as it is, or as its connection string quotes it), is [`crate::rc::HIDDEN`]; then
    /// [`crate::rc::hidden`]. For an error that repeats a key on its own, as a store's
    /// answer may.
    pub fn hide(&self, text: &str) -> String {
        let secrets = self.secrets();
        let mut t = text.to_owned();
        for s in &secrets {
            // (Short ones are left: taking every "ab" out of a text hides nothing.)
            if s.chars().count() >= 6 {
                t = t.replace(&quoted(s), crate::rc::HIDDEN);
                t = t.replace(s.as_str(), crate::rc::HIDDEN);
            }
        }
        crate::rc::hidden(&t)
    }

    /// The folder `folder` in it as a destination of its own, with the same sign-in ("":
    /// itself). For a folder of this machine whose being there is to be asked for first,
    /// see [`crate::FolderPlace::under`].
    pub fn under(&self, folder: &str) -> Remote {
        let mut r = self.clone();
        if folder.trim_matches('/').is_empty() {
            return r;
        }
        match &mut r {
            Remote::Folder { path, .. } | Remote::Rclone { fs: path } => *path = self.fs(folder),
            Remote::Smb { path, .. } | Remote::S3 { path, .. } => *path = join(path, folder),
            Remote::Drive { folder: at, .. } => *at = join(at, folder),
        }
        r
    }

    /// The place `sub` (`library/current`) in it, as rclone takes it.
    pub fn fs(&self, sub: &str) -> String {
        match self {
            Remote::Folder { path, .. } => {
                let base = path.trim_end_matches(['/', '\\']);
                if sub.is_empty() {
                    base.to_owned()
                } else {
                    format!("{base}/{}", sub.trim_matches('/'))
                }
            }
            // (The password as rclone keeps one: it is never the password itself that
            // stands in a call. The same text for every place in it: rclone takes two
            // places for one store only when their sign-ins read the same.)
            Remote::Smb {
                host,
                port,
                user,
                pass,
                domain,
                share,
                path,
            } => {
                let mut o = format!(":smb,host={},user={}", quoted(host), quoted(user));
                if *port != 0 {
                    o.push_str(&format!(",port={port}"));
                }
                if !domain.is_empty() {
                    o.push_str(&format!(",domain={}", quoted(domain)));
                }
                if !pass.is_empty() {
                    o.push_str(&format!(",pass={}", crate::obscure::obscured_same(pass)));
                }
                format!("{o}:{}", join(share, &join(path, sub)))
            }
            Remote::S3 {
                provider,
                endpoint,
                region,
                access_key,
                secret_key,
                bucket,
                path,
                path_style,
                ca: _,
            } => {
                let mut o = format!(
                    ":s3,provider={},access_key_id={},secret_access_key={}",
                    quoted(if provider.is_empty() {
                        "Other"
                    } else {
                        provider
                    }),
                    quoted(access_key),
                    quoted(secret_key)
                );
                if !region.is_empty() {
                    o.push_str(&format!(",region={}", quoted(region)));
                }
                if !endpoint.is_empty() {
                    o.push_str(&format!(",endpoint={}", quoted(endpoint)));
                }
                if let Some(p) = path_style {
                    o.push_str(&format!(",force_path_style={p}"));
                }
                format!("{o}:{}", join(bucket, &join(path, sub)))
            }
            Remote::Drive {
                token,
                service_account,
                client_id,
                client_secret,
                folder,
                shared_drive,
            } => {
                // (A service account sees only what is shared with it: the whole Drive's
                // scope, which a person's sign-in never asks for.)
                let mut o = if service_account.is_empty() {
                    let mut o = format!(":drive,scope=drive.file,token={}", quoted(token));
                    if !client_id.is_empty() {
                        o.push_str(&format!(
                            ",client_id={},client_secret={}",
                            quoted(client_id),
                            quoted(client_secret)
                        ));
                    }
                    o
                } else {
                    format!(
                        ":drive,scope=drive,service_account_credentials={}",
                        quoted(service_account)
                    )
                };
                if !shared_drive.is_empty() {
                    o.push_str(&format!(",team_drive={shared_drive}"));
                }
                format!("{o}:{}", join(folder, sub))
            }
            Remote::Rclone { fs } => {
                if sub.is_empty() {
                    fs.clone()
                } else if fs.ends_with(':') {
                    format!("{fs}{}", sub.trim_matches('/'))
                } else {
                    format!("{}/{}", fs.trim_end_matches('/'), sub.trim_matches('/'))
                }
            }
        }
    }

    /// What may be shown: everything but the sign-in (an S3 access key only by its last
    /// characters, [`masked`]; of a service account's key, only its `client_email`).
    pub fn public_json(&self) -> Value {
        match self {
            Remote::Folder {
                path,
                mount,
                create,
            } => {
                json!({"kind": "folder", "path": path, "mount": mount, "create": create})
            }
            Remote::Smb {
                host,
                port,
                user,
                domain,
                share,
                path,
                ..
            } => json!({"kind": "smb", "host": host, "port": port, "user": user,
                "domain": domain, "share": share, "path": path, "signed_in": true}),
            Remote::S3 {
                provider,
                endpoint,
                region,
                access_key,
                bucket,
                path,
                path_style,
                ca,
                ..
            } => with_s3_extras(
                json!({"kind": "s3", "provider": provider, "endpoint": endpoint,
                    "region": region, "access_key": masked(access_key), "bucket": bucket,
                    "path": path, "signed_in": true}),
                *path_style,
                ca.as_deref(),
            ),
            Remote::Drive {
                service_account,
                client_id,
                folder,
                shared_drive,
                ..
            } => json!({"kind": "drive", "client_id": client_id, "folder": folder,
                "shared_drive": shared_drive, "signed_in": true,
                "service_account": !service_account.is_empty(),
                "client_email": service_account_email(service_account).unwrap_or_default()}),
            // (Its string may hold a password: only its kind and place shown.)
            Remote::Rclone { fs } => json!({"kind": "rclone",
                "fs": fs.split(',').next().unwrap_or("")}),
        }
    }

    /// All of it, the sign-in too (kept sealed, [`crate::Sealed`]).
    pub fn to_json(&self) -> Value {
        match self {
            Remote::Folder {
                path,
                mount,
                create,
            } => {
                json!({"kind": "folder", "path": path, "mount": mount, "create": create})
            }
            Remote::Smb {
                host,
                port,
                user,
                pass,
                domain,
                share,
                path,
            } => json!({"kind": "smb", "host": host, "port": port, "user": user,
                "pass": pass, "domain": domain, "share": share, "path": path}),
            Remote::S3 {
                provider,
                endpoint,
                region,
                access_key,
                secret_key,
                bucket,
                path,
                path_style,
                ca,
            } => with_s3_extras(
                json!({"kind": "s3", "provider": provider, "endpoint": endpoint,
                    "region": region, "access_key": access_key, "secret_key": secret_key,
                    "bucket": bucket, "path": path}),
                *path_style,
                ca.as_deref(),
            ),
            Remote::Drive {
                token,
                service_account,
                client_id,
                client_secret,
                folder,
                shared_drive,
            } => json!({"kind": "drive", "token": token, "service_account": service_account,
                "client_id": client_id, "client_secret": client_secret, "folder": folder,
                "shared_drive": shared_drive}),
            Remote::Rclone { fs } => json!({"kind": "rclone", "fs": fs}),
        }
    }

    /// [`Remote::from_json`] of a place a caller names: refused unless `by` allows it.
    pub fn from_json_allowed(v: &Value, by: &Allowed<'_>) -> Result<Remote, String> {
        let r = Remote::from_json(v)?;
        r.allowed(by).map_err(|e| e.to_string())?;
        Ok(r)
    }

    /// From [`Remote::to_json`]'s form; an error says what is missing.
    pub fn from_json(v: &Value) -> Result<Remote, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let need = |k: &str| {
            let x = s(k);
            if x.is_empty() {
                Err(format!("{k}: needed"))
            } else {
                Ok(x)
            }
        };
        let r = match v["kind"].as_str().unwrap_or("") {
            "folder" => Remote::Folder {
                path: need("path")?,
                mount: Some(s("mount")).filter(|m| !m.is_empty()),
                create: match &v["create"] {
                    Value::Null => false,
                    c => c.as_bool().ok_or("create: true or false")?,
                },
            },
            "smb" => Remote::Smb {
                host: need("host")?,
                port: match &v["port"] {
                    Value::Null => 0,
                    p => p
                        .as_u64()
                        .and_then(|p| u16::try_from(p).ok())
                        .ok_or("port: 1 to 65535, or left out")?,
                },
                user: need("user")?,
                // (As typed: a password may begin or end with a space.)
                pass: v["pass"].as_str().unwrap_or("").to_owned(),
                domain: s("domain"),
                share: need("share")?,
                path: s("path"),
            },
            "s3" => Remote::S3 {
                provider: s("provider"),
                endpoint: s("endpoint"),
                region: s("region"),
                access_key: need("access_key")?,
                secret_key: need("secret_key")?,
                bucket: need("bucket")?,
                path: s("path"),
                path_style: match &v["path_style"] {
                    Value::Null => None,
                    p => Some(p.as_bool().ok_or("path_style: true, false, or left out")?),
                },
                ca: Some(s("ca")).filter(|c| !c.is_empty()),
            },
            "drive" => Remote::Drive {
                token: s("token"),
                // (The key file's text, or the key as JSON itself; kept on one line, as
                // it stands in what rclone is given.)
                service_account: match &v["service_account"] {
                    Value::Null => String::new(),
                    Value::String(t) => match serde_json::from_str::<Value>(t) {
                        Ok(k) => k.to_string(),
                        Err(_) => t.trim().to_owned(),
                    },
                    k @ Value::Object(_) => k.to_string(),
                    _ => return Err("service_account: the key file's JSON text".into()),
                },
                client_id: s("client_id"),
                client_secret: s("client_secret"),
                folder: if s("folder").is_empty() {
                    "IDN".to_owned()
                } else {
                    s("folder")
                },
                shared_drive: s("shared_drive"),
            },
            "rclone" => Remote::Rclone { fs: need("fs")? },
            other => return Err(format!("kind {other:?}: folder, smb, s3, drive or rclone")),
        };
        r.check().map_err(|e| e.to_string())?;
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_about_a_remote_shows_no_key_of_it() {
        let r = Remote::S3 {
            provider: "Minio".into(),
            endpoint: String::new(),
            region: String::new(),
            access_key: "AKIDEXAMPLE1".into(),
            secret_key: "wJalr/K7MDENG,bPx".into(),
            bucket: "b".into(),
            path: String::new(),
            path_style: None,
            ca: None,
        };
        let e = format!(
            "{}: AccessDenied (AWSAccessKeyId AKIDEXAMPLE1, wJalr/K7MDENG,bPx)",
            r.fs("x")
        );
        let h = r.hide(&e);
        assert!(!h.contains("AKIDEXAMPLE1") && !h.contains("K7MDENG"), "{h}");
        assert!(h.contains("AccessDenied") && h.contains(":b/x"), "{h}");
        // A free connection string's keys, standing alone in a store's answer.
        let r = Remote::Rclone {
            fs: ":s3,provider=Other,access_key_id=GK31c2f218a2e44f48,secret_access_key=b0b1b2b3:b"
                .into(),
        };
        let h = r.hide(
            "CreateBucket: AccessDenied: Forbidden: Access key GK31c2f218a2e44f48 is not \
             allowed to create buckets",
        );
        assert_eq!(
            h,
            "CreateBucket: AccessDenied: Forbidden: Access key *** is not allowed to create \
             buckets"
        );
        assert_eq!(
            Remote::Folder {
                path: "/a".into(),
                mount: None,
                create: false,
            }
            .hide("no such folder /a"),
            "no such folder /a"
        );
    }

    #[test]
    fn a_folder_is_given_by_its_full_path() {
        let of = |path: &str, mount: Value| {
            Remote::from_json(&json!({"kind": "folder", "path": path, "mount": mount}))
        };
        assert!(of("/srv/idn", Value::Null).is_ok() && of("/srv/idn", json!("/srv")).is_ok());
        for path in ["copies", "./copies", "../srv/idn"] {
            assert!(of(path, Value::Null).is_err(), "{path}");
        }
    }

    #[test]
    fn a_raw_remote_is_checked_and_may_be_refused_whole() {
        let v = json!({"kind": "rclone", "fs": ":sftp,host=h,user=u:backups"});
        assert!(Remote::from_json(&v).is_ok());
        assert!(Remote::from_json_allowed(&v, &Allowed::ANY).is_ok());
        assert!(Remote::from_json_allowed(&v, &Allowed::NO_RAW).is_err());
        for bad in [":sftp,ssh=x:", ":local:/etc", "/etc"] {
            assert!(Remote::from_json(&json!({"kind": "rclone", "fs": bad})).is_err());
        }
        let folder = json!({"kind": "folder", "path": "/srv/idn"});
        assert!(Remote::from_json_allowed(&folder, &Allowed::NO_RAW).is_ok());
    }

    #[test]
    fn a_folder_is_kept_to_those_that_may_be_named() {
        let d = idn_common::testing::TempDir::new("rclone-allowed");
        let own = d.join("own");
        std::fs::create_dir_all(own.join("a")).unwrap();
        std::fs::create_dir_all(d.join("other")).unwrap();
        let folders = [own.clone()];
        let by = Allowed {
            raw_rclone: false,
            folders: Some(&folders),
            settings: None,
        };
        let may = |p: PathBuf| {
            let v = json!({"kind": "folder", "path": p.to_string_lossy()});
            Remote::from_json_allowed(&v, &by).is_ok()
        };
        assert!(may(own.clone()) && may(own.join("a")) && may(own.join("new/one")));
        assert!(!may(d.join("other")) && !may(own.join("../other")) && !may("own".into()));
        assert!(!may(d.join("own2")));
        // A `..` in what is there is followed; in what is still to be made there is none.
        assert!(may(own.join("a/../a")));
        for p in ["..", "a/../../other", "new/../../other"] {
            assert!(!may(own.join(p)), "{p}");
        }
        #[cfg(unix)]
        {
            assert!(!may(own.join("new/../a")));
            // Behind a file: nothing there can be looked at.
            std::fs::write(own.join("file"), b"").unwrap();
            assert!(!may(own.join("file/x")));
            use std::os::unix::fs::symlink;
            symlink(d.join("other"), own.join("out")).unwrap();
            symlink(d.join("none"), own.join("nowhere")).unwrap();
            assert!(!may(own.join("out")) && !may(own.join("out/x")));
            assert!(!may(own.join("nowhere")) && !may(own.join("nowhere/new")));
        }
        // An S3 store's `ca` file too.
        let store = |ca: PathBuf| {
            let v = json!({"kind": "s3", "endpoint": "https://s3.lan", "bucket": "b",
                "access_key": "AKIDEXAMPLE1234", "secret_key": "s", "ca": ca});
            Remote::from_json_allowed(&v, &by)
        };
        assert!(store(own.join("ca.pem")).is_ok() && store(PathBuf::new()).is_ok());
        assert!(store(d.join("other/ca.pem")).is_err());
        // One of the folders still to be made is one all the same; none named: no folder.
        let later = [d.join("later")];
        let with = |folders: &[PathBuf], p: PathBuf| {
            let by = Allowed {
                folders: Some(folders),
                ..Allowed::NO_RAW
            };
            let v = json!({"kind": "folder", "path": p});
            Remote::from_json_allowed(&v, &by).is_ok()
        };
        assert!(with(&later, d.join("later/a")) && !with(&later, d.join("other")));
        assert!(!with(&[], own.clone()));
    }

    /// What a folder that can't be searched holds isn't known: a link in it may lead anywhere.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cant_be_searched_holds_no_place() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let d = idn_common::testing::TempDir::new("rclone-allowed-shut");
        let shut = d.join("own/shut");
        std::fs::create_dir_all(&shut).unwrap();
        std::fs::create_dir_all(d.join("other")).unwrap();
        symlink(d.join("other"), shut.join("out")).unwrap();
        let mode = |m: u32| {
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(m)).unwrap();
        };
        mode(0);
        // (Root searches it all the same, and finds the link.)
        let taken = is_in(&shut.join("out/x"), &[d.join("own")]);
        mode(0o700);
        assert!(!taken);
    }

    /// Another computer's share, though a folder on the network is among those allowed.
    #[cfg(windows)]
    #[test]
    fn a_network_path_is_never_looked_at() {
        let folders = [PathBuf::from(r"\\nas\media")];
        for p in [r"\\other\share\x", r"\\nas\media\x"] {
            assert!(!is_in(Path::new(p), &folders), "{p}");
        }
    }

    #[test]
    fn a_refusal_names_the_hosts_settings() {
        let by = Allowed {
            folders: Some(&[]),
            settings: Some(["the_folders", "the_raw"]),
            ..Allowed::NO_RAW
        };
        let folder = json!({"kind": "folder", "path": "/srv/idn"});
        let raw = json!({"kind": "rclone", "fs": "nas:media"});
        for (v, says) in [(folder, "the_folders"), (raw, "the_raw")] {
            let e = Remote::from_json(&v).unwrap().allowed(&by).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert!(e.to_string().contains(says), "{e}");
        }
    }

    #[test]
    fn a_region_cant_change_the_address() {
        let with = |region: &str| {
            Remote::from_json(&json!({"kind": "s3", "region": region, "access_key": "AK",
                "secret_key": "S", "bucket": "b"}))
        };
        assert!(with("").is_ok() && with("eu-central-1").is_ok());
        for bad in ["x@example.com/", "example.com#", "a:b", "a?b", "a b"] {
            assert!(with(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn places_as_rclone_takes_them() {
        let f = Remote::Folder {
            path: "/mnt/nas/idn/".into(),
            mount: None,
            create: false,
        };
        assert_eq!(f.fs("library/current"), "/mnt/nas/idn/library/current");
        let s = Remote::S3 {
            provider: "Minio".into(),
            endpoint: "http://10.0.0.5:9000".into(),
            region: String::new(),
            access_key: "AK".into(),
            secret_key: "s,e:c'r".into(),
            bucket: "church".into(),
            path: "idn".into(),
            path_style: None,
            ca: None,
        };
        assert_eq!(
            s.fs("site/current"),
            ":s3,provider=Minio,access_key_id=AK,secret_access_key='s,e:c''r',endpoint='http://10.0.0.5:9000':church/idn/site/current"
        );
        let d = Remote::Drive {
            token: r#"{"access_token":"x","expiry":"2026"}"#.into(),
            service_account: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            folder: "IDN".into(),
            shared_drive: String::new(),
        };
        assert_eq!(
            d.fs("library"),
            r#":drive,scope=drive.file,token='{"access_token":"x","expiry":"2026"}':IDN/library"#
        );
        assert_eq!(Remote::Rclone { fs: "nas:".into() }.fs("a/b"), "nas:a/b");
    }

    #[test]
    fn an_s3_stores_own_address_form_and_authority() {
        let mut v = json!({"kind": "s3", "endpoint": "https://s3.lan:9000",
            "access_key": "AKIDEXAMPLE1", "secret_key": "SECRET", "bucket": "b"});
        let plain = Remote::from_json(&v).unwrap();
        // (Left out, they stand in nothing.)
        for j in [plain.to_json(), plain.public_json()] {
            assert!(
                j.get("path_style").is_none() && j.get("ca").is_none(),
                "{j}"
            );
        }
        assert!(!plain.fs("").contains("path_style"));
        v["path_style"] = json!(false);
        v["ca"] = json!("/etc/idn/store-ca.pem");
        let r = Remote::from_json(&v).unwrap();
        assert_eq!(Remote::from_json(&r.to_json()).unwrap(), r);
        assert_eq!(r.public_json()["path_style"], false);
        assert_eq!(r.public_json()["ca"], "/etc/idn/store-ca.pem");
        assert!(
            r.fs("").contains(",force_path_style=false:"),
            "{}",
            r.fs("")
        );
        v["path_style"] = json!("no");
        assert!(Remote::from_json(&v).is_err());
    }

    #[test]
    fn a_folder_of_a_destination_as_one_of_its_own() {
        let s = Remote::from_json(&json!({"kind": "s3", "access_key": "AK", "secret_key": "S",
            "bucket": "b", "path": "church"}))
        .unwrap();
        assert_eq!(s.under("IDN/site").fs("x"), s.fs("IDN/site/x"));
        assert_eq!(s.under(""), s);
        let nas = Remote::Rclone { fs: "nas:".into() };
        assert_eq!(nas.under("IDN").fs("x"), "nas:IDN/x");
        let d = Remote::from_json(&json!({"kind": "drive", "token": "{}"})).unwrap();
        assert_eq!(d.under("site").fs("x"), d.fs("site/x"));
        let smb = Remote::from_json(&json!({"kind": "smb", "host": "nas", "user": "u",
            "share": "media", "path": "a"}))
        .unwrap();
        assert_eq!(smb.under("/b/").fs(""), smb.fs("b"));
    }

    #[test]
    fn sign_ins_never_shown() {
        let s = Remote::S3 {
            provider: String::new(),
            endpoint: String::new(),
            region: String::new(),
            access_key: "AK".into(),
            secret_key: "SECRET".into(),
            bucket: "b".into(),
            path: String::new(),
            path_style: None,
            ca: None,
        };
        assert!(!s.public_json().to_string().contains("SECRET"));
        assert_eq!(s.public_json()["access_key"], "");
        let k = Remote::S3 {
            provider: String::new(),
            endpoint: String::new(),
            region: String::new(),
            access_key: "GK31c2f218a2e44f485b941a2b".into(),
            secret_key: "SECRET".into(),
            bucket: "b".into(),
            path: String::new(),
            path_style: None,
            ca: None,
        };
        assert_eq!(k.public_json()["access_key"], "…1a2b");
        assert!(!k.public_json().to_string().contains("GK31c2"));
        assert_eq!(Remote::from_json(&s.to_json()).unwrap(), s);
        assert!(Remote::from_json(&json!({"kind": "s3"})).is_err());
    }

    #[test]
    fn an_smb_share_and_a_folder_on_a_mount() {
        let v = json!({"kind": "smb", "host": "nas.local", "user": "idn",
            "pass": " hunter2hunter2", "share": "media", "path": "idn"});
        let r = Remote::from_json(&v).unwrap();
        assert_eq!(Remote::from_json(&r.to_json()).unwrap(), r);
        let fs = r.fs("site/current");
        assert!(fs.starts_with(":smb,host=nas.local,user=idn,pass="), "{fs}");
        assert!(fs.ends_with(":media/idn/site/current"), "{fs}");
        // (Another place in it: the same store to rclone, only the path differs.)
        let other = r.fs("site/removed/1");
        assert_eq!(
            fs.strip_suffix("current"),
            other.strip_suffix("removed/1"),
            "{other}"
        );
        assert!(!fs.contains("hunter2"));
        assert!(!r.public_json().to_string().contains("hunter2"));
        assert_eq!(
            r.hide("NT_STATUS_LOGON_FAILURE for  hunter2hunter2"),
            "NT_STATUS_LOGON_FAILURE for ***"
        );
        for bad in [
            json!({"kind": "smb", "host": "nas/x", "user": "u", "share": "s"}),
            json!({"kind": "smb", "host": "nas", "user": "u", "share": "s", "pass": "a\nb"}),
            json!({"kind": "smb", "host": "nas", "user": "u", "share": "s", "port": 70000}),
            json!({"kind": "smb", "host": "nas", "share": "s"}),
            json!({"kind": "folder", "path": "/srv/a", "mount": "/mnt/nas"}),
        ] {
            assert!(Remote::from_json(&bad).is_err(), "{bad}");
        }
        let f = Remote::from_json(&json!({"kind": "folder", "path": "/mnt/nas/idn",
            "mount": "/mnt/nas"}))
        .unwrap();
        assert_eq!(Remote::from_json(&f.to_json()).unwrap(), f);
        // (No share is mounted there.)
        assert!(f.mounted().is_err());
        assert!(
            Remote::Folder {
                path: "/mnt/nas/idn".into(),
                mount: None,
                create: false,
            }
            .mounted()
            .is_ok()
        );
    }

    #[test]
    fn a_shared_drive_is_kept_and_given_to_rclone() {
        let v = json!({"kind": "drive", "token": "{\"access_token\":\"tok-secret-1\"}",
            "folder": "Recordings", "shared_drive": "0ABcdEF-gh_IJk9PVA"});
        let d = Remote::from_json(&v).unwrap();
        assert_eq!(Remote::from_json(&d.to_json()).unwrap(), d);
        assert_eq!(d.to_json()["shared_drive"], "0ABcdEF-gh_IJk9PVA");
        assert_eq!(d.public_json()["shared_drive"], "0ABcdEF-gh_IJk9PVA");
        assert!(!d.public_json().to_string().contains("tok-secret-1"));
        assert!(
            d.fs("library")
                .ends_with(",team_drive=0ABcdEF-gh_IJk9PVA:Recordings/library"),
            "{}",
            d.fs("library")
        );
        // Left out: the person's own Drive.
        let own = Remote::from_json(&json!({"kind": "drive", "token": "t"})).unwrap();
        assert!(matches!(&own, Remote::Drive { shared_drive, .. } if shared_drive.is_empty()));
        assert!(!own.fs("").contains("team_drive"));
        assert_eq!(own.public_json()["shared_drive"], "");
        // An ID that would break the connection string: refused.
        for bad in ["a,b", "a:b", "a b", "a'b", "a=b", "a/b"] {
            let v = json!({"kind": "drive", "token": "t", "shared_drive": bad});
            assert!(Remote::from_json(&v).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_folder_made_when_missing_is_kept_and_shown() {
        let f = Remote::from_json(&json!({"kind": "folder", "path": "/srv/idn",
            "create": true}))
        .unwrap();
        assert!(matches!(&f, Remote::Folder { create: true, .. }));
        assert_eq!(Remote::from_json(&f.to_json()).unwrap(), f);
        assert_eq!(f.public_json()["create"], true);
        // Left out: not made, as before.
        let plain = Remote::from_json(&json!({"kind": "folder", "path": "/srv/idn"})).unwrap();
        assert!(matches!(&plain, Remote::Folder { create: false, .. }));
        assert_eq!(plain.public_json()["create"], false);
        assert!(plain.secrets().is_empty());
        let bad = json!({"kind": "folder", "path": "/srv/idn", "create": "yes"});
        assert!(Remote::from_json(&bad).is_err());
    }

    /// A service account's key, as Google's key file holds one (on several lines).
    fn service_key(private_key: &str) -> String {
        format!(
            "{{\n  \"type\": \"service_account\",\n  \"project_id\": \"p\",\n  \
             \"private_key_id\": \"0a1b2c3d4e5f\",\n  \"private_key\": \"{private_key}\",\n  \
             \"client_email\": \"copies@p.iam.gserviceaccount.com\",\n  \
             \"token_uri\": \"https://oauth2.googleapis.com/token\"\n}}\n"
        )
    }

    #[test]
    fn a_service_account_is_kept_given_to_rclone_and_never_shown() {
        let pem = "-----BEGIN TEST KEY-----\\nMIIEvQ-sa-secret-1\\n-----END TEST KEY-----\\n";
        let v = json!({"kind": "drive", "service_account": service_key(pem),
            "folder": "Recordings", "shared_drive": "0ABcdEF-gh_IJk9PVA"});
        let d = Remote::from_json(&v).unwrap();
        assert_eq!(Remote::from_json(&d.to_json()).unwrap(), d);
        let Remote::Drive {
            service_account,
            token,
            ..
        } = &d
        else {
            panic!("{d:?}");
        };
        assert!(token.is_empty());
        // Kept on one line, its fields as they were.
        assert!(!service_account.contains('\n'), "{service_account}");
        let k: Value = serde_json::from_str(service_account).unwrap();
        assert_eq!(k["client_email"], "copies@p.iam.gserviceaccount.com");
        assert!(k["private_key"].as_str().unwrap().contains("sa-secret-1"));
        // Given to rclone as its credentials, with the whole Drive's scope; no token or
        // client.
        let fs = d.fs("library");
        assert!(
            fs.starts_with(":drive,scope=drive,service_account_credentials='{"),
            "{fs}"
        );
        assert!(
            fs.ends_with("}',team_drive=0ABcdEF-gh_IJk9PVA:Recordings/library"),
            "{fs}"
        );
        assert!(!fs.contains("token=") && !fs.contains("client_id="), "{fs}");
        assert!(!fs.contains("drive.file"), "{fs}");
        // Shown only as one, by its address.
        let p = d.public_json();
        assert_eq!(p["service_account"], true);
        assert_eq!(p["client_email"], "copies@p.iam.gserviceaccount.com");
        for shown in [p.to_string(), format!("{d:?}")] {
            assert!(
                !shown.contains("sa-secret-1") && !shown.contains("private_key"),
                "{shown}"
            );
        }
        // An error that repeats the credentials, or only the key, shows neither.
        let h = d.hide(&format!("couldn't read {fs}"));
        assert!(!h.contains("sa-secret-1"), "{h}");
        let h = d.hide(&format!("bad key {}", k["private_key"].as_str().unwrap()));
        assert!(!h.contains("sa-secret-1"), "{h}");
        assert!(!crate::rc::hidden(&fs).contains("sa-secret-1"));
        // The key as JSON itself is taken too.
        let k2: Value = serde_json::from_str(&service_key(pem)).unwrap();
        let d2 = Remote::from_json(&json!({"kind": "drive", "service_account": k2})).unwrap();
        assert_eq!(
            d2.public_json()["client_email"],
            "copies@p.iam.gserviceaccount.com"
        );
        // A person's sign-in: no service account shown, its scope kept.
        let own = Remote::from_json(&json!({"kind": "drive", "token": "t"})).unwrap();
        assert_eq!(own.public_json()["service_account"], false);
        assert_eq!(own.public_json()["client_email"], "");
        assert!(own.fs("").starts_with(":drive,scope=drive.file,token="));
    }

    #[test]
    fn a_drive_takes_a_token_or_a_service_account_never_both() {
        let pem = "-----BEGIN TEST KEY-----\\nMIIEvQ-sa-secret-2\\n-----END TEST KEY-----\\n";
        let key = service_key(pem);
        let err = |v: Value| Remote::from_json(&v).unwrap_err();
        let e = err(json!({"kind": "drive", "folder": "IDN"}));
        assert!(e.contains("token or service_account"), "{e}");
        let e = err(json!({"kind": "drive", "token": "t", "service_account": key}));
        assert!(e.contains("not both"), "{e}");
        // A key that isn't one: refused saying what is missing, never what it holds.
        let swap = |from: &str, to: &str| key.replace(from, to);
        for (bad, says) in [
            ("not json sa-secret-2".to_owned(), "not JSON"),
            (
                swap("\"service_account\"", "\"authorized_user\""),
                "not a service account's key",
            ),
            (swap("client_email", "client_mail"), "no client_email"),
            (swap("\"private_key\"", "\"private_kee\""), "no private_key"),
        ] {
            let e = err(json!({"kind": "drive", "service_account": bad}));
            assert!(e.contains(says), "{e}");
            assert!(
                !e.contains("sa-secret-2") && !e.contains("gserviceaccount"),
                "{e}"
            );
        }
        assert!(Remote::from_json(&json!({"kind": "drive", "service_account": 5})).is_err());
    }
}
