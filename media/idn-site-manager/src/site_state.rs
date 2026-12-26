//! The Site Manager's own small state in the site's one store:
//! what were JSON files beside the store. The link's settings (`settings.json`), the
//! pinned machines (`updates.json`) and the DDNS updater's last address (`ddns.json`) are
//! rows of the `site_state` table under the name their file had, each the same JSON; the
//! releases offered over the link (`update-offers.json`) are rows of `update_offers`, one
//! per machine. In the store they are written in transactions, carried by its backups
//! and snapshots with the rest of its tables, and on Postgres in the application's
//! database as rows rather than as copies of files.
//!
//! A file from before (a Site Manager from before 2026-12-09, or a backup from then put
//! back) is moved in once at the start and removed; a file there while the store already
//! has its row is not read, and said. What a file that is there but can't be read does
//! is each file's old rule ([`Damaged`]). The DDNS and tunnel tokens stay a file of their
//! own, readable by the service only (`remote-tokens.json`, §SM.17.2).

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io;
use std::path::Path;

use idn_store::{Store, Table};

/// The Site Manager's own small state: a file's old name (`settings.json`, …) to its
/// JSON.
pub(crate) const SITE_STATE: Table<str, [u8]> = Table::new("site_state");

/// The release last offered to each machine over the link (§SM.9.3): its fingerprint to
/// `{"product", "version", "until_ms"}` (were all in `update-offers.json`).
pub(crate) const UPDATE_OFFERS: Table<str, [u8]> = Table::new("update_offers");

/// What a file from before that doesn't read as what it holds does to its move: its old
/// rule, kept. (One that can't be read at all is always an error, left where it is: gone on
/// without, the store's row made meanwhile would hide it for good.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Damaged {
    /// Set aside (`NAME.bad-…`, as `fsutil::load_json` sets a saved file aside) and said;
    /// the site goes on without it.
    SetAside,
    /// An error, the file left where it is: nothing goes on as if there were none.
    Error,
}

/// Moves file `name` of the Site Manager's folder `dir` into row `name` of
/// [`SITE_STATE`], once: written as it is when `parses` takes it, then removed. Whether it
/// was moved. A row already there is the store's: the file is not read, left, and said.
/// A file that `parses` refuses (saying why): as `damaged` says. One that can't be read now:
/// an error ([`idn_common::code::Code::Busy`]), left in place.
/// Never inside a write transaction. Its log lines after `log_name` (the link server's
/// `Config::log_name`) when there is one.
pub(crate) fn move_file(
    store: &Store,
    dir: &Path,
    name: &str,
    damaged: Damaged,
    parses: impl Fn(&[u8]) -> Result<(), String>,
    log_name: Option<&str>,
) -> io::Result<bool> {
    let say = |msg: &str| crate::link::server::log_as(log_name, msg);
    let path = dir.join(name);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return Ok(false);
    }
    store.write(|w| w.create_table(SITE_STATE))?;
    if store.read(|r| r.get(SITE_STATE, name))?.is_some() {
        say(&format!(
            "site manager: {} is not read: the site's store keeps it now",
            path.display()
        ));
        return Ok(false);
    }
    let bytes = match damaged {
        Damaged::SetAside => {
            let read = idn_common::fsutil::read_or_busy(
                &path,
                |why| say(&format!("site manager: {why}")),
                |b| parses(b).ok().map(|()| b.to_vec()),
            )?;
            match read {
                Some(b) => b,
                None => return Ok(false),
            }
        }
        Damaged::Error => {
            let b = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => {
                    return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
                }
            };
            if let Err(why) = parses(&b) {
                return Err(idn_common::err::invalid_data(format!(
                    "{}: can't be read: {why}",
                    path.display()
                )));
            }
            b
        }
    };
    // (Looked at again in the transaction: a row written meanwhile stands.)
    let moved = store.write(|w| {
        if w.get(SITE_STATE, name)?.is_some() {
            return Ok(false);
        }
        w.insert(SITE_STATE, name, bytes.as_slice())?;
        Ok(true)
    })?;
    if moved {
        // (Left behind by a failure here, it is found again at the next start, the store
        // then having the row: said below.)
        let _ = std::fs::remove_file(&path);
        say(&format!("site manager: {name} moved into the site's store"));
    } else {
        say(&format!(
            "site manager: {} is not read: the site's store keeps it now",
            path.display()
        ));
    }
    Ok(moved)
}

/// Row `name` of [`SITE_STATE`] read as `T`; `None` when there is none. A row that doesn't
/// read as one (damaged, or another build's shape) is copied aside in the Site Manager's
/// folder `dir` (`NAME.bad-SECS`), taken out and said, and read as none: the rule its file
/// had ([`Damaged::SetAside`]), never read as none and then saved over unseen. Its log
/// line after `log_name` (the link server's `Config::log_name`) when there is one.
pub(crate) fn load<T: DeserializeOwned>(
    store: &Store,
    dir: &Path,
    name: &str,
    log_name: Option<&str>,
) -> io::Result<Option<T>> {
    let Some(b) = store.read(|r| r.get(SITE_STATE, name))? else {
        return Ok(None);
    };
    match serde_json::from_slice(&b) {
        Ok(t) => Ok(Some(t)),
        Err(e) => {
            let aside = dir.join(format!("{name}.bad-{}", idn_common::epoch::secs()));
            idn_common::fsutil::write_private(&aside, &b)?;
            store.write(|w| w.remove(SITE_STATE, name).map(drop))?;
            crate::link::server::log_as(
                log_name,
                &format!(
                    "site manager: the site's store's {name} can't be read ({e}); copied aside as {} (started without it)",
                    aside.display()
                ),
            );
            Ok(None)
        }
    }
}

/// Row `name` of [`SITE_STATE`] written as `v`'s JSON (as its file was written), in one
/// transaction. Never on the runtime's worker threads.
pub(crate) fn save<T: Serialize + ?Sized>(store: &Store, name: &str, v: &T) -> io::Result<()> {
    let b = serde_json::to_vec_pretty(v).map_err(idn_common::err::other)?;
    store.write(|w| w.insert(SITE_STATE, name, b.as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::code::Code;

    fn open(dir: &Path) -> Store {
        Store::open_redb(&dir.join("site.redb")).unwrap()
    }

    fn json(b: &[u8]) -> Result<(), String> {
        serde_json::from_slice::<serde_json::Value>(b)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// A file from before is moved in once and removed; a change lands in the store; the
    /// store opened again reads it back; a file that turns up beside the row is not read.
    #[test]
    fn a_file_moves_in_once_and_stays() {
        let dir = idn_common::testing::TempDir::new("idn-sm-site-state");
        std::fs::write(dir.join("x.json"), br#"{"a": 1}"#).unwrap();
        {
            let store = open(&dir);
            assert!(move_file(&store, &dir, "x.json", Damaged::SetAside, json, None).unwrap());
            assert!(!dir.join("x.json").exists());
            let v: serde_json::Value = load(&store, &dir, "x.json", None).unwrap().unwrap();
            assert_eq!(v["a"], 1);
            save(&store, "x.json", &serde_json::json!({ "a": 2 })).unwrap();
        }
        let store = open(&dir);
        let v: serde_json::Value = load(&store, &dir, "x.json", None).unwrap().unwrap();
        assert_eq!(v["a"], 2, "read back after a restart");
        // An old file again (an old backup's beside a newer store): the store's stands.
        std::fs::write(dir.join("x.json"), br#"{"a": 1}"#).unwrap();
        assert!(!move_file(&store, &dir, "x.json", Damaged::SetAside, json, None).unwrap());
        assert!(dir.join("x.json").exists(), "left, and said");
        let v: serde_json::Value = load(&store, &dir, "x.json", None).unwrap().unwrap();
        assert_eq!(v["a"], 2);
    }

    /// Each file's old rule for one that doesn't read: set aside and gone on without, or
    /// an error with the file left in place.
    #[test]
    fn a_damaged_file_keeps_its_old_rule() {
        let dir = idn_common::testing::TempDir::new("idn-sm-site-state-bad");
        let store = open(&dir);
        std::fs::write(dir.join("a.json"), b"{not json").unwrap();
        assert!(!move_file(&store, &dir, "a.json", Damaged::SetAside, json, None).unwrap());
        assert!(!dir.join("a.json").exists(), "set aside");
        assert!(
            load::<serde_json::Value>(&store, &dir, "a.json", None)
                .unwrap()
                .is_none()
        );
        // One that can't be read at all (a folder where it is): an error, left in place.
        std::fs::create_dir(dir.join("d.json")).unwrap();
        let e = move_file(&store, &dir, "d.json", Damaged::SetAside, json, None).unwrap_err();
        assert_eq!(idn_common::code::code_of(&e), Code::Busy);
        assert!(dir.join("d.json").is_dir());
        std::fs::write(dir.join("b.json"), b"{not json").unwrap();
        let e = move_file(&store, &dir, "b.json", Damaged::Error, json, None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(dir.join("b.json").exists(), "left in place");
        // A row that doesn't read: copied aside, taken out, none.
        store
            .write(|w| w.insert(SITE_STATE, "c.json", b"{oops".as_slice()))
            .unwrap();
        assert!(
            load::<serde_json::Value>(&store, &dir, "c.json", None)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read(|r| r.get(SITE_STATE, "c.json"))
                .unwrap()
                .is_none()
        );
        assert!(
            std::fs::read_dir(&*dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("c.json.bad-"))
        );
    }
}
