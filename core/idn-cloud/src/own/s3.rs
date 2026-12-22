//! An S3 store as a copy's destination, through IDN's own S3 client ([`S3Place`]).

use super::{Entry, Place, join, path_ok};
use crate::Remote;
use std::io;
use std::path::Path;

/// What every file is put as: a copy keeps files under their names, whatever they hold.
const CONTENT_TYPE: &str = "application/octet-stream";

/// A [`Remote::S3`]: the bucket, and the folder in it everything goes under.
pub(crate) struct S3Place {
    client: idn_s3::Client,
    /// The folder in the bucket ("" its top), no `/` at either end.
    prefix: String,
}

/// The client's settings for the S3 destination `remote`.
/// - No address: Amazon's own for the region (`us-east-1` when none is named), the
///   bucket in the host name as Amazon asks.
/// - An address: used as given (`https://` when it names no scheme), the bucket in the
///   path, as the stores people run themselves take it.
pub(crate) fn settings(remote: &Remote) -> io::Result<(idn_s3::Settings, String)> {
    let Remote::S3 {
        endpoint,
        region,
        access_key,
        secret_key,
        bucket,
        path,
        ..
    } = remote
    else {
        return Err(idn_common::err::invalid_input("not an S3 destination"));
    };
    let region = match region.trim() {
        "" => "us-east-1",
        r => r,
    };
    let endpoint = endpoint.trim().trim_end_matches('/');
    let (endpoint, path_style) = if endpoint.is_empty() {
        (format!("https://s3.{region}.amazonaws.com"), false)
    } else if endpoint.contains("://") {
        (endpoint.to_owned(), true)
    } else {
        (format!("https://{endpoint}"), true)
    };
    Ok((
        idn_s3::Settings {
            endpoint,
            region: region.to_owned(),
            bucket: bucket.trim().to_owned(),
            access_key: access_key.clone(),
            secret_key: secret_key.clone(),
            path_style,
            ..Default::default()
        },
        path.trim_matches('/').to_owned(),
    ))
}

impl S3Place {
    /// The store `remote` names (only its settings are checked: nothing is asked of it
    /// yet).
    pub(crate) fn new(remote: &Remote) -> io::Result<S3Place> {
        let (settings, prefix) = settings(remote)?;
        Ok(S3Place {
            client: idn_s3::Client::new(settings)?,
            prefix,
        })
    }

    /// The key of the file at `path`.
    fn key(&self, path: &str) -> io::Result<String> {
        let path = path.trim_matches('/');
        if !path_ok(path) {
            return Err(idn_common::err::invalid_input(format!(
                "{path}: not a path in the destination"
            )));
        }
        Ok(join(&self.prefix, path))
    }

    /// What the keys under the folder `dir` begin with ("" for the bucket's top).
    fn under(&self, dir: &str) -> String {
        match join(&self.prefix, dir) {
            d if d.is_empty() => d,
            d => format!("{d}/"),
        }
    }
}

impl Place for S3Place {
    fn reach(&self, folder: &str) -> io::Result<()> {
        match self.client.check() {
            Ok(()) => Ok(()),
            // (A key allowed only under a prefix may be refused at the top though it
            // may list and write the plan's folder: that one is asked then, and the
            // top's refusal said only when it is refused too.)
            Err(e) if idn_s3::refusal(&e).is_some() && !self.under(folder).is_empty() => {
                match self.client.list_page(&self.under(folder), None, 1) {
                    Ok(_) => Ok(()),
                    Err(_) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let under = self.under(dir);
        self.client.list_all(&under, &mut |o| {
            match o.key.strip_prefix(&under) {
                // (A key ending in `/` is a folder's marker, not a file.)
                Some(path) if !path.is_empty() && !path.ends_with('/') => each(Entry {
                    path: path.to_owned(),
                    size: o.size,
                    modified: o.modified.unwrap_or(0),
                }),
                _ => Ok(()),
            }
        })
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut names = self.client.list_folders(&join(&self.prefix, dir))?;
        names.sort();
        Ok(names)
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        _modified: u64,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.client
            .put_file(&self.key(path)?, from, CONTENT_TYPE, moved)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (self.key(from)?, self.key(to)?);
        self.client.copy(&a, &b)?;
        self.client.delete(&a)
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.client.delete(&self.key(path)?)
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        if dir.trim_matches('/').is_empty() {
            return Err(idn_common::err::invalid_input(
                "the destination's top is never removed",
            ));
        }
        let mut keys = Vec::new();
        self.client.list_all(&self.under(dir), &mut |o| {
            keys.push(o.key);
            Ok(())
        })?;
        for k in keys {
            self.client.delete(&k)?;
        }
        Ok(())
    }

    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        self.client.get_stream(&self.key(path)?, sink)
    }

    fn keeps_times(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(endpoint: &str, region: &str, path: &str) -> Remote {
        Remote::S3 {
            provider: String::new(),
            endpoint: endpoint.into(),
            region: region.into(),
            access_key: "AKIAEXAMPLE".into(),
            secret_key: "a-secret-key".into(),
            bucket: "copies".into(),
            path: path.into(),
        }
    }

    #[test]
    fn no_address_is_amazons_for_the_region() {
        let (s, prefix) = settings(&remote("", "", "")).unwrap();
        assert_eq!(s.endpoint, "https://s3.us-east-1.amazonaws.com");
        assert_eq!(s.region, "us-east-1");
        assert!(!s.path_style);
        assert_eq!(prefix, "");
        let (s, _) = settings(&remote("", "eu-west-1", "")).unwrap();
        assert_eq!(s.endpoint, "https://s3.eu-west-1.amazonaws.com");
    }

    #[test]
    fn an_address_is_used_as_given_with_the_bucket_in_the_path() {
        let (s, prefix) = settings(&remote("http://store:3900/", "garage", "/idn/site/")).unwrap();
        assert_eq!(s.endpoint, "http://store:3900");
        assert_eq!(s.region, "garage");
        assert!(s.path_style);
        assert_eq!(s.bucket, "copies");
        assert_eq!(prefix, "idn/site");
        let (s, _) = settings(&remote("s3.example.com", "x", "")).unwrap();
        assert_eq!(s.endpoint, "https://s3.example.com");
    }

    #[test]
    fn keys_stand_under_the_destinations_folder() {
        let p = S3Place::new(&remote("http://store:3900", "garage", "idn")).unwrap();
        assert_eq!(p.key("a/b.txt").unwrap(), "idn/a/b.txt");
        assert_eq!(p.under("a"), "idn/a/");
        assert_eq!(p.under(""), "idn/");
        assert!(p.key("a/../b").is_err());
        let top = S3Place::new(&remote("http://store:3900", "garage", "")).unwrap();
        assert_eq!(top.key("a").unwrap(), "a");
        assert_eq!(top.under(""), "");
    }
}
