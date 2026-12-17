//! Where copies go: a cloud store or a folder, as rclone reaches it. Each is given to
//! rclone whole in each call (an rclone "connection string", `:s3,provider=…:bucket/path`),
//! so no sign-in is ever written to rclone's own config.

use serde_json::{Value, json};

/// A place copies go to, with its sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// A folder on this machine or a share mounted on it (two buildings on one network,
    /// no cloud account).
    Folder { path: String },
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
    },
    /// Google Drive, signed in ([`crate::drive`]): only what IDN made is reachable.
    Drive {
        /// The sign-in rclone gave (JSON).
        token: String,
        /// A church's own Google client (better limits); empty: rclone's.
        client_id: String,
        client_secret: String,
        /// The folder in the Drive copies go to.
        folder: String,
    },
    /// Any rclone remote, as rclone writes it (`sftp,host=…:path`), for what the others
    /// don't cover.
    Rclone { fs: String },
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

/// `a/b` joined with `c` (either may be empty).
fn join(a: &str, c: &str) -> String {
    let a = a.trim_matches('/');
    let c = c.trim_matches('/');
    match (a.is_empty(), c.is_empty()) {
        (true, _) => c.to_owned(),
        (_, true) => a.to_owned(),
        _ => format!("{a}/{c}"),
    }
}

impl Remote {
    /// Its kind's name, as in its JSON: `folder`, `s3`, `drive`, `rclone`.
    pub fn kind(&self) -> &'static str {
        match self {
            Remote::Folder { .. } => "folder",
            Remote::S3 { .. } => "s3",
            Remote::Drive { .. } => "drive",
            Remote::Rclone { .. } => "rclone",
        }
    }

    /// `text` (an error about it) without its secrets: each of them, wherever it stands
    /// (as it is, or as its connection string quotes it), is [`crate::rc::HIDDEN`]; then
    /// [`crate::rc::hidden`]. For an error that repeats a key on its own, as a store's
    /// answer may.
    pub fn hide(&self, text: &str) -> String {
        let secrets: Vec<String> = match self {
            Remote::Folder { .. } => Vec::new(),
            // (Whatever its connection string names as one.)
            Remote::Rclone { fs } => crate::rc::secrets_in(fs),
            Remote::S3 {
                access_key,
                secret_key,
                ..
            } => vec![secret_key.clone(), access_key.clone()],
            Remote::Drive {
                token,
                client_secret,
                ..
            } => vec![token.clone(), client_secret.clone()],
        };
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

    /// The place `sub` (`library/current`) in it, as rclone takes it.
    pub fn fs(&self, sub: &str) -> String {
        match self {
            Remote::Folder { path } => {
                let base = path.trim_end_matches(['/', '\\']);
                if sub.is_empty() {
                    base.to_owned()
                } else {
                    format!("{base}/{}", sub.trim_matches('/'))
                }
            }
            Remote::S3 {
                provider,
                endpoint,
                region,
                access_key,
                secret_key,
                bucket,
                path,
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
                format!("{o}:{}", join(bucket, &join(path, sub)))
            }
            Remote::Drive {
                token,
                client_id,
                client_secret,
                folder,
            } => {
                let mut o = format!(":drive,scope=drive.file,token={}", quoted(token));
                if !client_id.is_empty() {
                    o.push_str(&format!(
                        ",client_id={},client_secret={}",
                        quoted(client_id),
                        quoted(client_secret)
                    ));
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
    /// characters, [`masked`]).
    pub fn public_json(&self) -> Value {
        match self {
            Remote::Folder { path } => json!({"kind": "folder", "path": path}),
            Remote::S3 {
                provider,
                endpoint,
                region,
                access_key,
                bucket,
                path,
                ..
            } => json!({"kind": "s3", "provider": provider, "endpoint": endpoint,
                "region": region, "access_key": masked(access_key), "bucket": bucket,
                "path": path, "signed_in": true}),
            Remote::Drive {
                client_id, folder, ..
            } => json!({"kind": "drive", "client_id": client_id, "folder": folder,
                "signed_in": true}),
            // (Its string may hold a password: only its kind and place shown.)
            Remote::Rclone { fs } => json!({"kind": "rclone",
                "fs": fs.split(',').next().unwrap_or("")}),
        }
    }

    /// All of it, the sign-in too (kept sealed, [`crate::Sealed`]).
    pub fn to_json(&self) -> Value {
        match self {
            Remote::Folder { path } => json!({"kind": "folder", "path": path}),
            Remote::S3 {
                provider,
                endpoint,
                region,
                access_key,
                secret_key,
                bucket,
                path,
            } => json!({"kind": "s3", "provider": provider, "endpoint": endpoint,
                "region": region, "access_key": access_key, "secret_key": secret_key,
                "bucket": bucket, "path": path}),
            Remote::Drive {
                token,
                client_id,
                client_secret,
                folder,
            } => json!({"kind": "drive", "token": token, "client_id": client_id,
                "client_secret": client_secret, "folder": folder}),
            Remote::Rclone { fs } => json!({"kind": "rclone", "fs": fs}),
        }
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
        Ok(match v["kind"].as_str().unwrap_or("") {
            "folder" => Remote::Folder {
                path: need("path")?,
            },
            "s3" => Remote::S3 {
                provider: s("provider"),
                endpoint: s("endpoint"),
                region: s("region"),
                access_key: need("access_key")?,
                secret_key: need("secret_key")?,
                bucket: need("bucket")?,
                path: s("path"),
            },
            "drive" => Remote::Drive {
                token: need("token")?,
                client_id: s("client_id"),
                client_secret: s("client_secret"),
                folder: if s("folder").is_empty() {
                    "IDN".to_owned()
                } else {
                    s("folder")
                },
            },
            "rclone" => Remote::Rclone { fs: need("fs")? },
            other => return Err(format!("kind {other:?}: folder, s3, drive or rclone")),
        })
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
            Remote::Folder { path: "/a".into() }.hide("no such folder /a"),
            "no such folder /a"
        );
    }

    #[test]
    fn places_as_rclone_takes_them() {
        let f = Remote::Folder {
            path: "/mnt/nas/idn/".into(),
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
        };
        assert_eq!(
            s.fs("site/current"),
            ":s3,provider=Minio,access_key_id=AK,secret_access_key='s,e:c''r',endpoint='http://10.0.0.5:9000':church/idn/site/current"
        );
        let d = Remote::Drive {
            token: r#"{"access_token":"x","expiry":"2026"}"#.into(),
            client_id: String::new(),
            client_secret: String::new(),
            folder: "IDN".into(),
        };
        assert_eq!(
            d.fs("library"),
            r#":drive,scope=drive.file,token='{"access_token":"x","expiry":"2026"}':IDN/library"#
        );
        assert_eq!(Remote::Rclone { fs: "nas:".into() }.fs("a/b"), "nas:a/b");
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
        };
        assert_eq!(k.public_json()["access_key"], "…1a2b");
        assert!(!k.public_json().to_string().contains("GK31c2"));
        assert_eq!(Remote::from_json(&s.to_json()).unwrap(), s);
        assert!(Remote::from_json(&json!({"kind": "s3"})).is_err());
    }
}
