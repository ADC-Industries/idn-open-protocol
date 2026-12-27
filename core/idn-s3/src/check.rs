//! An object checked against the file it was put from, by the hashes the store keeps.

use super::*;
use crate::parts::part_size;
use std::fs::File;
use std::io::Read;
use std::path::Path;

impl Client {
    /// Whether the object at `key` is the file at `path`, of `size` bytes and with the SHA-256
    /// `sha256` (hex): by its size, then by the SHA-256 the store keeps of it
    /// ([`Client::put_file_checked`]), else by its tag where that is the MD5 of an object, or
    /// of its parts. The file is read for what of these can't be told by `sha256`, `go_on`
    /// asked meanwhile: `false` from it stops the check (an error of kind `Interrupted`).
    pub fn check_file(
        &self,
        key: &str,
        path: &Path,
        size: u64,
        sha256: &str,
        go_on: &mut dyn FnMut() -> bool,
    ) -> io::Result<Stored> {
        let mode = [("x-amz-checksum-mode", "ENABLED")];
        let mut a = self.send("HEAD", key, &[], &mode, None, 1 << 16)?;
        if matches!(a.status, 400 | 403 | 501) {
            // (A store that refuses to be asked for it so.)
            a = self.send("HEAD", key, &[], &[], None, 1 << 16)?;
        }
        if a.status == 404 {
            return Ok(Stored::NotThere);
        }
        let a = Self::ok(a)?;
        let head = head_of(&a)?;
        if head.size != size {
            return Ok(Stored::Other);
        }
        let part = part_size(self.set.part_mb, size);
        let parts = size.div_ceil(part).max(1);
        // What a store says of an object sent in parts: a hash of its parts' hashes, and how
        // many they are.
        let in_parts = |said: &str| {
            let (hash, n) = said.rsplit_once('-')?;
            (n.parse::<u64>().ok() == Some(parts)).then(|| hash.to_owned())
        };
        if let Some(said) = a.header(CHECKSUM).map(str::trim) {
            let same = if said.contains('-') {
                match in_parts(said) {
                    Some(want) => {
                        let h = hash_of(Hash::sha256(), path, size, Some(part), go_on)?;
                        Some(idn_common::text::base64(h) == want)
                    }
                    None => None,
                }
            } else {
                let had = idn_common::text::unbase64(said).map(|b| idn_common::hex::hex(&b));
                had.map(|h| h.eq_ignore_ascii_case(sha256))
            };
            match same {
                Some(true) => return Ok(Stored::Same("sha256")),
                Some(false) => return Ok(Stored::Other),
                // (Sent in parts of another size: not to be worked out here.)
                None => {}
            }
        }
        let tag = head.etag.to_ascii_lowercase();
        let hex = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let want = if hex(&tag) {
            Some((tag, None))
        } else {
            in_parts(&tag).filter(|t| hex(t)).map(|t| (t, Some(part)))
        };
        if let Some((want, part)) = want {
            let h = hash_of(Hash::md5(), path, size, part, go_on)?;
            if idn_common::hex::hex(&h) == want {
                return Ok(Stored::Same("md5"));
            }
        }
        // (A tag that is no MD5 of it says nothing: a store that encrypts gives others.)
        Ok(Stored::SameSize)
    }
}

/// A hash being worked out.
#[derive(Clone)]
enum Hash {
    Sha256(ring::digest::Context),
    Md5(md5::Md5),
}

impl Hash {
    fn sha256() -> Hash {
        Hash::Sha256(ring::digest::Context::new(&ring::digest::SHA256))
    }

    fn md5() -> Hash {
        Hash::Md5(<md5::Md5 as md5::Digest>::new())
    }

    fn update(&mut self, b: &[u8]) {
        match self {
            Hash::Sha256(h) => h.update(b),
            Hash::Md5(h) => md5::Digest::update(h, b),
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Hash::Sha256(h) => h.finish().as_ref().to_vec(),
            Hash::Md5(h) => md5::Digest::finalize(h).to_vec(),
        }
    }
}

/// The hash (`new`: begun) of the first `size` bytes of the file at `path`; with `part` the
/// hash of the hashes of its parts of that many bytes. `go_on` is asked as it is read.
/// A file that can't be read is an error of kind `InvalidData`: nothing of the store's.
fn hash_of(
    new: Hash,
    path: &Path,
    size: u64,
    part: Option<u64>,
    more: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    let here = |e: io::Error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the file that was sent: {e}"),
        )
    };
    let mut file = File::open(path).map_err(here)?;
    let mut buf = vec![0u8; 256 << 10];
    let mut all = new.clone();
    let mut left = size;
    while left > 0 {
        let mut one = new.clone();
        let mut rest = left.min(part.unwrap_or(u64::MAX));
        left -= rest;
        while rest > 0 {
            go_on(more(), "check")?;
            let n = rest.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..n]).map_err(here)?;
            one.update(&buf[..n]);
            rest -= n as u64;
        }
        if part.is_none() {
            return Ok(one.finish());
        }
        all.update(&one.finish());
    }
    Ok(all.finish())
}
