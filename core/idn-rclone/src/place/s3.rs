//! A bucket of an S3-compatible store, or a folder in one, as a place ([`S3Place`]), through
//! IDN's own S3 client.

use super::{Entry, PassedOver, Place, PutAs, Trouble, told, top_kept};
use crate::Remote;
use crate::path::{is_path, join};
use std::io;
use std::path::Path;

/// A bucket, and the folder in it everything goes under.
#[derive(Debug, Clone)]
pub struct S3Place {
    client: idn_s3::Client,
    /// The folder in the bucket ("" its top), no `/` at either end.
    prefix: String,
}

/// The client's settings for the S3 destination `remote`, and the folder in its bucket.
/// - No address: Amazon's own for the region (`us-east-1` when none is named), the
///   bucket in the host name as Amazon asks.
/// - An address: used as given (`https://` when it names no scheme), the bucket in the
///   path, as the stores people run themselves take it.
fn settings(remote: &Remote) -> io::Result<(idn_s3::Settings, String)> {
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
    /// The store `remote` names (a [`Remote::S3`]). Only its settings are checked: nothing
    /// is asked of it yet.
    pub fn new(remote: &Remote) -> io::Result<S3Place> {
        let (settings, prefix) = settings(remote)?;
        Ok(S3Place::over(idn_s3::Client::new(settings)?, &prefix))
    }

    /// The folder `prefix` ("" the top) of the bucket `client` reaches.
    pub fn over(client: idn_s3::Client, prefix: &str) -> S3Place {
        S3Place {
            client,
            prefix: prefix.trim_matches('/').to_owned(),
        }
    }

    /// The key of the file at `path`.
    fn key(&self, path: &str) -> io::Result<String> {
        if !is_path(path) {
            return Err(told(
                Trouble::BadPath,
                format!("{path}: not a path in the destination"),
            ));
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
        let mut odd = PassedOver::default();
        let listed = self.client.list_all(&under, &mut |o| {
            match o.key.strip_prefix(&under) {
                Some(path) if is_path(path) => each(Entry {
                    path: path.to_owned(),
                    size: o.size,
                    modified: o.modified.unwrap_or(0),
                }),
                // (A key ending in `/` is a folder's marker, not a file.)
                Some(path) if !path.is_empty() && !path.ends_with('/') => {
                    odd.note(path);
                    Ok(())
                }
                _ => Ok(()),
            }
        });
        odd.say(&under);
        listed
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut names = self.client.list_folders(&join(&self.prefix, dir))?;
        names.sort();
        Ok(names)
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.client.head(&self.key(path)?)
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.client
            .put_file(&self.key(path)?, from, with.content_type, moved)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (self.key(from)?, self.key(to)?);
        self.client.copy(&a, &b)?;
        self.client.delete(&a)
    }

    fn rename_unless(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let (a, b) = (self.key(from)?, self.key(to)?);
        let mut cut = false;
        let copied = self.client.copy_unless(&a, &b, &mut || {
            cut = stop();
            cut
        });
        match copied {
            Err(_) if cut => Err(super::stopped()),
            Err(e) => Err(e),
            Ok(()) => self.client.delete(&a),
        }
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.client.delete(&self.key(path)?)
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        if dir.trim_matches('/').is_empty() {
            return Err(top_kept());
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

    fn read_range(&self, path: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        self.client.get_range(&self.key(path)?, start, len)
    }

    /// (A `.part` an earlier try left is carried on from where it stopped.)
    fn fetch(
        &self,
        path: &str,
        to: &Path,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        self.client.get_to_file(&self.key(path)?, to, moved)
    }
}

#[cfg(test)]
mod tests {
    use super::super::trouble;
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
        for bad in ["a/../b", "", "a//b", "/a", "a\\b"] {
            assert_eq!(trouble(&p.key(bad).unwrap_err()), Trouble::BadPath, "{bad}");
        }
        assert_eq!(trouble(&p.remove_all("/").unwrap_err()), Trouble::BadPath);
        let top = S3Place::new(&remote("http://store:3900", "garage", "")).unwrap();
        assert_eq!(top.key("a").unwrap(), "a");
        assert_eq!(top.under(""), "");
        // Its secret key is never shown.
        assert!(!format!("{p:?}").contains("a-secret-key"));
    }
}
