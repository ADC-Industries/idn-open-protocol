//! The recovery file: a program's storage locations with their sign-ins, encrypted with a
//! passphrase of the person's ([`export`]), for a machine that takes the place of this one
//! ([`open`]). It is the only way a sign-in leaves a machine other than over the link, and
//! is of the same make as a site's backup, whose rules for the passphrase it has.

use crate::{Location, Locations};
use idn_common::code::Code;
use idn_common::err::invalid_input;
use serde_json::{Value, json};
use std::io;

/// What the file says it is.
pub const KIND: &str = "storage-recovery";
/// The list in it.
const LIST: &str = "locations.json";

/// The recovery file of `locations`: all of them, sealed with `passphrase` (at least
/// [`idn_open_protocol::backup::MIN_PASSPHRASE`] characters). An error names a location whose
/// sign-in can't be opened here: a file without it would be found wanting only when it is
/// needed.
pub fn export(locations: &Locations, passphrase: &str) -> io::Result<Vec<u8>> {
    let mut all = Vec::new();
    for l in locations.list() {
        match l.location {
            Ok(l) => all.push(l),
            Err(e) => {
                return Err(Code::OutsideFailed.io_as(
                    io::ErrorKind::InvalidInput,
                    format_args!(
                        "{}: {e}: enter its sign-in again, or remove it, first",
                        l.name
                    ),
                ));
            }
        }
    }
    seal(&all, passphrase)
}

/// The recovery file of the locations `all`.
pub fn seal(all: &[Location], passphrase: &str) -> io::Result<Vec<u8>> {
    if all.is_empty() {
        return Err(invalid_input("no storage locations to keep"));
    }
    let list: Vec<Value> = all.iter().map(Location::to_json).collect();
    let list = json!({ "locations": list }).to_string().into_bytes();
    // (The sealing takes a folder's files and those given beside them: here an empty one,
    // so no sign-in is ever written down in the open.)
    let empty = Empty::new()?;
    idn_open_protocol::backup::make_with(
        &empty.0,
        KIND,
        &[],
        &[(LIST.to_owned(), list)],
        passphrase,
    )
}

/// The locations in the recovery file `bytes`. The error: another passphrase, not such a
/// file, or damaged.
pub fn open(bytes: &[u8], passphrase: &str) -> io::Result<Vec<Location>> {
    let (manifest, files) = idn_open_protocol::backup::open(bytes, passphrase)?;
    if manifest.kind != KIND {
        return Err(invalid_data(format!(
            "not a recovery file of storage locations ({})",
            manifest.kind
        )));
    }
    let list = files
        .iter()
        .find(|(name, _)| name == LIST)
        .ok_or_else(|| invalid_data("the recovery file holds no list"))?;
    // (What a parser says of it may repeat what it holds.)
    let v: Value = serde_json::from_slice(&list.1)
        .map_err(|_| invalid_data("the recovery file's list can't be read"))?;
    v["locations"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| Location::from_json(l).map_err(invalid_data))
        .collect()
}

/// What is wrong with the file given.
fn invalid_data(why: impl std::fmt::Display) -> io::Error {
    Code::BadRequest.io_as(io::ErrorKind::InvalidData, why)
}

/// An empty folder, removed when done.
struct Empty(std::path::PathBuf);

impl Empty {
    fn new() -> io::Result<Empty> {
        let name = format!("idn-recovery-{}", idn_open_protocol::random::token_hex(16));
        let d = std::env::temp_dir().join(name);
        std::fs::create_dir(&d)?;
        Ok(Empty(d))
    }
}

impl Drop for Empty {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    #[test]
    fn the_locations_on_another_machine_with_their_sign_ins() {
        let d = TempDir::new("storage-recovery");
        let l = Locations::load(&d);
        assert!(export(&l, "a long passphrase").is_err(), "none to keep");
        let smb = Location::from_call(
            &json!({"name": "NAS", "remote": {"kind": "smb", "host": "nas", "user": "idn",
                "pass": "hunter2hunter2", "share": "media"}}),
            "x",
        )
        .unwrap();
        let disk = Location::from_call(
            &json!({"name": "Disk", "remote": {"kind": "folder", "path": "/srv/idn"}}),
            "x",
        )
        .unwrap();
        l.add(smb.clone()).unwrap();
        l.add(disk.clone()).unwrap();
        assert!(export(&l, "short").is_err());
        let b = export(&l, "a long passphrase").unwrap();
        let secret = b"hunter2hunter2";
        assert!(!b.windows(secret.len()).any(|w| w == secret));
        assert_eq!(open(&b, "a long passphrase").unwrap(), [smb.clone(), disk]);
        assert!(open(&b, "another passphrase").is_err());
        assert!(open(b"something else", "a long passphrase").is_err());
        // On the new machine: under the same ids.
        let n = TempDir::new("storage-recovery-new");
        let new = Locations::load(&n);
        for l in open(&b, "a long passphrase").unwrap() {
            new.put(l).unwrap();
        }
        assert_eq!(new.get(&smb.id).unwrap(), smb);
        // Another file of the same make isn't one.
        let other = idn_open_protocol::backup::make(&n, "site-manager", &[], "a long passphrase");
        assert!(open(&other.unwrap(), "a long passphrase").is_err());
        // One that can't be opened here is said, not left out.
        std::fs::remove_file(d.join(crate::sealed::KEY_FILE)).unwrap();
        let e = export(&Locations::load(&d), "a long passphrase").unwrap_err();
        assert!(e.to_string().contains("NAS"), "{e}");
    }
}
