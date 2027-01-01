//! The one list of what lies in a Site Manager's state folder and in a media library's
//! own folder, and what each thing is: which copies it comes along in and which it never
//! does. A site's backup, a snapshot of the folder, the copy of its files kept in an
//! application's Postgres, a library's copy in a cloud store and a library's restore all
//! read what they leave out here, so a file added to the folder is decided about once.
//!
//! A file or folder new in a state folder gets a row in [`STATE`] (a test of the Site
//! Manager fails until it has one).

/// What a row says of its files ([`Row::marks`]), joined with `|`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Marks(u8);

impl Marks {
    /// Whether every mark of `m` is set.
    pub const fn has(self, m: Marks) -> bool {
        self.0 & m.0 == m.0
    }

    /// Whether any mark of `m` is set.
    pub const fn any(self, m: Marks) -> bool {
        self.0 & m.0 != 0
    }

    const fn and(self, m: Marks) -> Marks {
        Marks(self.0 | m.0)
    }
}

impl std::ops::BitOr for Marks {
    type Output = Marks;
    fn bitor(self, m: Marks) -> Marks {
        self.and(m)
    }
}

/// The state itself: comes along in every copy.
pub const KEPT: Marks = Marks(0);
/// Holds a secret (a key, a password's hash, tokens): a site's backup carries it sealed
/// by its passphrase; any other copy of it is readable by its owner only.
pub const SECRET: Marks = Marks(1);
/// Large, or history rather than state: left out of a site's backup.
pub const BULKY: Marks = Marks(2);
/// Being written, set aside, or made again by itself: in no copy.
pub const TEMPORARY: Marks = Marks(4);
/// This machine's own (its keys, what it sealed with them, its work folders): in no copy,
/// as it must not come to another machine.
pub const MACHINE_ONLY: Marks = Marks(8);
/// Not kept as files in an application's Postgres: a database (its tables are), large
/// files that stay on the disk, the start settings the operator gives.
pub const NOT_ROWS: Marks = Marks(16);
/// Left out of a site's backup, which may be restored onto another machine, but kept in a
/// snapshot and in an application's Postgres, which are this installation's own copies:
/// the key this installation seals its sign-ins with, and what must not leave with a
/// backup though it has to outlast a state folder made again.
pub const NOT_BACKUP: Marks = Marks(32);
/// Left out of a snapshot of the folder: copies of the state themselves, and logs.
pub const NOT_SNAPSHOT: Marks = Marks(64);

/// Which files a row is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    /// This path under the folder (with `/`), and all below it.
    Path(&'static str),
    /// A name at the top of the folder that starts so, and all below it.
    TopStarts(&'static str),
    /// A name in any folder that ends so.
    Ends(&'static str),
    /// A name in any folder that starts so.
    Starts(&'static str),
    /// A name in any folder with this in it.
    Holds(&'static str),
}

impl At {
    /// Whether the file or folder at `rel` (its path under the folder, with `/`) is one of
    /// these, or lies in one.
    pub fn is(&self, rel: &str) -> bool {
        match self {
            At::Path(p) => rel
                .strip_prefix(p)
                .is_some_and(|r| r.is_empty() || r.starts_with('/')),
            At::TopStarts(s) => rel.starts_with(s),
            At::Ends(s) => rel.split('/').any(|n| n.ends_with(s)),
            At::Starts(s) => rel.split('/').any(|n| n.starts_with(s)),
            At::Holds(s) => rel.split('/').any(|n| n.contains(s)),
        }
    }
}

/// One kind of file or folder in a state folder.
#[derive(Debug, Clone, Copy)]
pub struct Row {
    /// Where it is in the folder.
    pub at: At,
    /// What is true of it.
    pub marks: Marks,
    /// What it is.
    pub what: &'static str,
}

const fn row(at: At, marks: Marks, what: &'static str) -> Row {
    Row { at, marks, what }
}

use At::{Ends, Holds, Path, Starts, TopStarts};

/// A Site Manager's state folder.
pub const STATE: &[Row] = &[
    // Anywhere: files on their way, and set aside.
    row(Ends(".tmp"), TEMPORARY, "a file being written"),
    row(Starts(".tmp"), TEMPORARY, "a file being written"),
    row(Ends(".part"), TEMPORARY, "an upload or a copy half done"),
    row(Starts(".partial"), TEMPORARY, "a folder half written"),
    row(Holds(".bad-"), TEMPORARY, "a damaged file set aside"),
    row(
        Ends(".talk"),
        TEMPORARY,
        "whose recording a sound file is, until its entry is written",
    ),
    row(
        Ends(".redb.moved"),
        TEMPORARY,
        "a database moved into Postgres",
    ),
    row(Ends(".redb"), NOT_ROWS, "a database"),
    // The site: its keys, its members, its people.
    row(Path("ca.key"), SECRET, "the site CA's key"),
    row(
        Path("authority"),
        SECRET,
        "the site CA and its lists, kept in a folder of their own",
    ),
    row(
        Path("options.xml"),
        SECRET,
        "the site's options, as the authority keeps them",
    ),
    row(Path("join_codes.tsv"), SECRET, "join codes given out"),
    row(Path("devices.tsv"), KEPT, "the machines"),
    row(Path("denied.txt"), KEPT, "machines refused"),
    row(Path("relays.txt"), KEPT, "machines that may relay"),
    row(
        Path("passphrases-spent.txt"),
        KEPT,
        "passphrases removed machines may know, by key id",
    ),
    row(
        Path("revoked.tsv"),
        KEPT,
        "removed machines and certificates the revocation list names",
    ),
    row(Path("carrier-keys.txt"), KEPT, "the carrier's public keys"),
    row(Path("server.key"), SECRET, "the server's key"),
    row(Path("panel-p256.key"), SECRET, "the panel's own TLS key"),
    row(Path("panel-p256.crt"), KEPT, "the panel's own certificate"),
    row(
        Path("metrics-token"),
        SECRET,
        "the token the metrics are read with",
    ),
    row(Path("panel-password"), SECRET, "the site password's hash"),
    row(Path("users.json"), SECRET, "the users"),
    row(Path("api.key"), SECRET, "the API's key"),
    row(Path("api_keys.json"), SECRET, "the API keys"),
    row(
        Path("remote-tokens.json"),
        SECRET,
        "tokens of the remote control",
    ),
    row(
        Path("logins-off.pending"),
        KEPT,
        "logins to be turned off at the start",
    ),
    row(
        Path("tokens-revoke.pending"),
        KEPT,
        "tokens to be revoked at the start",
    ),
    row(
        Path("admin-tokens.choice"),
        TEMPORARY,
        "a password reset's choice for the administrator's tokens, for that one change",
    ),
    // Its options.
    row(
        Path("settings.env"),
        SECRET.and(NOT_ROWS),
        "the start settings the operator gives",
    ),
    row(Path("settings.json"), SECRET, "the site's options"),
    row(Path("mqtt.json"), SECRET, "the MQTT broker's settings"),
    row(Path("routing-presets.json"), KEPT, "routing presets"),
    row(Path("pool-routes.json"), KEPT, "the audio pool's routes"),
    row(Path("updates.json"), KEPT, "the updates' settings"),
    row(Path("update-offers.json"), KEPT, "the updates offered"),
    row(Path("ddns.json"), SECRET, "the site's name on the internet"),
    // The broker's sessions and retained messages: held open while it runs, and back by
    // themselves.
    row(
        Path("mqtt.redb"),
        SECRET.and(TEMPORARY),
        "the MQTT broker's store",
    ),
    // Backups.
    row(
        Path("backup-schedule.json"),
        KEPT,
        "the site backup's schedule",
    ),
    row(
        Path("backup-passphrase.sealed"),
        SECRET.and(NOT_BACKUP),
        "the site backup's passphrase, sealed with this installation's key",
    ),
    row(
        Path("backups"),
        BULKY.and(NOT_SNAPSHOT),
        "the site's backups",
    ),
    row(
        Path(crate::backup::STAGED),
        SECRET.and(TEMPORARY),
        "a restore waiting for the next start",
    ),
    row(
        TopStarts("restore-pending."),
        SECRET.and(TEMPORARY),
        "a restore set aside",
    ),
    row(
        Path("cloud-backup.json"),
        KEPT,
        "the cloud backup's settings",
    ),
    row(
        Path("cloud-backup-copies.json"),
        KEPT,
        "what is known of the machines' copies",
    ),
    row(
        Path("cloud-backup-restore.json"),
        KEPT,
        "the last restore from the cloud copy",
    ),
    row(
        Path("cloud-backup-verify.json"),
        KEPT,
        "the last check of the cloud copy",
    ),
    row(
        TopStarts("cloud-restore-owed."),
        MACHINE_ONLY,
        "files a restore still owes this machine",
    ),
    row(
        Path("storage-locations.json"),
        KEPT,
        "the storage locations (their sign-ins sealed with the machine's key)",
    ),
    row(
        Path("storage-machines.json"),
        KEPT,
        "which storage locations each machine last said it uses",
    ),
    row(
        Path("storage-orders.json"),
        KEPT,
        "the orders to pause or slow transfers",
    ),
    row(
        Path("storage-work.tmp"),
        TEMPORARY.and(MACHINE_ONLY),
        "the storage locations' health and rclone's work files",
    ),
    row(
        Path("cloud.key"),
        SECRET.and(NOT_BACKUP),
        "this installation's key its sign-ins are sealed with",
    ),
    row(
        Path("cloud"),
        SECRET.and(MACHINE_ONLY),
        "the cloud copy's work folder (what was sent)",
    ),
    // This machine in the site.
    row(
        Path("this-machine.txt"),
        MACHINE_ONLY,
        "the machine the Site Manager runs on",
    ),
    row(
        Path("own-services.txt"),
        MACHINE_ONLY,
        "the services this machine's host joined",
    ),
    row(
        Path(crate::backup::HOST_CA),
        MACHINE_ONLY,
        "the site CA waiting for this machine's Node",
    ),
    row(
        Path(crate::backup::HOST_CERT),
        MACHINE_ONLY,
        "this machine's certificate waiting for its Node",
    ),
    row(
        Path(crate::node::folders::HOST_FOLDERS),
        MACHINE_ONLY,
        "the folders of this machine's programs, from its Node",
    ),
    // Large, or history.
    row(Path("audit.jsonl"), BULKY, "the audit"),
    // (The journal itself is in the database; put back later it would tell old events anew.)
    row(
        Path("events-late.json"),
        TEMPORARY.and(MACHINE_ONLY),
        "events the database didn't take yet",
    ),
    row(Path("reports"), BULKY.and(NOT_SNAPSHOT), "crash reports"),
    row(
        Path("node-logs"),
        BULKY.and(NOT_SNAPSHOT),
        "the machines' logs",
    ),
    row(
        Path("authority/reports"),
        BULKY.and(NOT_SNAPSHOT),
        "crash reports, with the site CA in a folder of its own",
    ),
    row(
        Path("authority/node-logs"),
        BULKY.and(NOT_SNAPSHOT),
        "the machines' logs, with the site CA in a folder of its own",
    ),
    row(Path("releases"), BULKY, "releases offered to the machines"),
    row(
        Path("files"),
        BULKY.and(NOT_ROWS),
        "large files sent over the link",
    ),
    row(Path("models"), BULKY.and(NOT_ROWS), "speech models"),
    // Voice.
    row(Path("voice/rec"), BULKY, "Voice's recordings"),
    row(
        Path("voice/rec-store"),
        SECRET.and(MACHINE_ONLY),
        "work files of the store Voice's recordings go to",
    ),
    row(
        Path("voice/host.addr"),
        TEMPORARY,
        "where the Site Manager listens for its Voice server now",
    ),
    row(
        Path("voice/server.addr"),
        TEMPORARY,
        "where the Voice server listens for its Site Manager now",
    ),
    row(
        Path("voice/server.lock"),
        TEMPORARY,
        "held locked by the Voice server that runs on the folder",
    ),
    row(Path("voice"), SECRET, "Voice's state"),
    row(
        Path("voice-forget"),
        KEPT,
        "removed users Voice has still to forget",
    ),
    row(
        Path("voice-host"),
        SECRET,
        "the certificate the Voice server's calls are answered with",
    ),
    row(
        Path("voice-host.json"),
        KEPT,
        "the Voice server's key's SHA-256 and which of its records were taken",
    ),
    row(
        Path("voice-host-begun"),
        TEMPORARY,
        "the Voice server's record taken now",
    ),
    row(
        Path("voice-here.json"),
        KEPT,
        "where the Voice server last said it is",
    ),
];

/// Every mark of the rows that are about `rel` (its path under the state folder, with
/// `/`), together; `None`: no row is (a file nobody decided about).
pub fn marks_of(rel: &str) -> Option<Marks> {
    STATE
        .iter()
        .filter(|r| r.at.is(rel))
        .map(|r| r.marks)
        .reduce(Marks::and)
}

fn has_any(rel: &str, m: Marks) -> bool {
    marks_of(rel).is_some_and(|x| x.any(m))
}

/// The paths under the state folder a site's backup leaves out (as
/// [`crate::backup::make`] takes them); files on their way are left out by their names
/// there ([`temporary_name`]).
pub fn backup_skip() -> Vec<&'static str> {
    STATE
        .iter()
        .filter(|r| r.marks.any(BULKY | TEMPORARY | MACHINE_ONLY | NOT_BACKUP))
        .filter_map(|r| match r.at {
            Path(p) => Some(p),
            TopStarts(p) => Some(p.trim_end_matches('.')),
            _ => None,
        })
        .collect()
}

/// Whether a snapshot of the state folder leaves out `rel`: what is temporary, this
/// machine's own, the site's backups and the logs.
pub fn not_in_snapshot(rel: &str) -> bool {
    has_any(rel, TEMPORARY | MACHINE_ONLY | NOT_SNAPSHOT)
}

/// Whether the copy of the state folder's files kept in Postgres leaves out `rel`: as a
/// snapshot, and what is never kept as rows.
pub fn not_in_rows(rel: &str) -> bool {
    has_any(rel, TEMPORARY | MACHINE_ONLY | NOT_ROWS)
}

/// Whether a copy of `rel` is for its owner only, whatever the mode of what it is made from:
/// what holds a secret, and any key file.
pub fn private_file(rel: &str) -> bool {
    rel.ends_with(".key") || has_any(rel, SECRET)
}

/// Whether a file or folder named `name` is on its way or set aside, in whatever folder it
/// lies: never in a copy.
pub fn temporary_name(name: &str) -> bool {
    STATE
        .iter()
        .any(|r| r.marks.has(TEMPORARY) && !matches!(r.at, Path(_) | TopStarts(_)) && r.at.is(name))
}

/// What a row of [`LIBRARY`] says.
#[derive(Debug, Clone, Copy)]
pub struct LibraryRow {
    /// A filter rule from the library's folder: `/NAME/**` a folder, `/NAME` a file, with no
    /// `/` before it a name in any folder.
    pub rule: &'static str,
    /// What is true of it.
    pub marks: Marks,
    /// What it is.
    pub what: &'static str,
}

const fn lib(rule: &'static str, marks: Marks, what: &'static str) -> LibraryRow {
    LibraryRow { rule, marks, what }
}

/// What of a media library's folder does not come along in its copy.
pub const LIBRARY: &[LibraryRow] = &[
    lib("/.library/trash/**", BULKY, "the trash"),
    lib("/.library/incoming/**", TEMPORARY, "uploads arriving"),
    lib(
        "/.library/uploads/**",
        TEMPORARY,
        "files a program on the machine puts there for an import",
    ),
    lib("/.library/versions/**", BULKY, "versions replaced"),
    lib(
        "/.library/aside.json",
        TEMPORARY,
        "what a restore is moving to the trash now",
    ),
    lib(
        "/.library/open.lock",
        TEMPORARY,
        "locked while a program has the library open",
    ),
    lib(
        "/.library/cloud/**",
        SECRET.and(MACHINE_ONLY),
        "a copy's work files",
    ),
    lib(
        "/.library/archive/**",
        TEMPORARY,
        "the archive's work files",
    ),
    lib(
        "/.library/play-cache/**",
        TEMPORARY,
        "segments coded for browsers",
    ),
    lib(
        "/.library/cloud.key",
        SECRET.and(MACHINE_ONLY),
        "this machine's key its sign-ins are sealed with",
    ),
    lib(
        "/.replaced/**",
        BULKY,
        "what a restore put aside of files the library has no item for",
    ),
    lib("*.part", TEMPORARY, "a file being written"),
    lib("*.part.version", TEMPORARY, "a file being written"),
    lib("*.tmp", TEMPORARY, "a file being written"),
    lib("*.crdownload", TEMPORARY, "a download under way"),
    lib("*.ytdl", TEMPORARY, "a download under way"),
    // (A desk's hold on an open edit list of a recording: empty, and held while open.)
    lib("/Recordings/*/edit.*.lock", TEMPORARY, "a desk's hold"),
    lib("/Recordings/*/edit.*.held", TEMPORARY, "a desk's hold"),
    lib("/Recordings/*/edit.*.ask", TEMPORARY, "a desk's hold"),
];

/// The filter rules of what a library's copy leaves out ([`LIBRARY`]).
pub fn library_exclude() -> Vec<&'static str> {
    LIBRARY.iter().map(|r| r.rule).collect()
}

/// The filter rules of what a restore into a library in use leaves alone beside those: the
/// library's own folder, which it keeps itself (what a copy holds of it is taken in by the
/// library, not written over it).
pub fn library_own() -> Vec<&'static str> {
    vec!["/.library/**"]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sealing_key_stays_with_the_installation_but_out_of_a_backup() {
        let skip = backup_skip();
        for own in ["cloud.key", "backup-passphrase.sealed"] {
            assert!(skip.contains(&own), "{own} in a backup");
            assert!(!not_in_snapshot(own), "{own} not in a snapshot");
            assert!(!not_in_rows(own), "{own} not in Postgres");
        }
    }

    #[test]
    fn copies_of_keys_and_secrets_are_private() {
        for rel in ["ca.key", "authority/server.key", "x/y.key", "users.json"] {
            assert!(private_file(rel), "{rel}");
        }
        for rel in ["devices.tsv", "releases/a.zip", "site.redb", "unknown.txt"] {
            assert!(!private_file(rel), "{rel}");
        }
    }

    #[test]
    fn a_machines_own_keys_and_work_folders_are_in_no_copy() {
        let skip = backup_skip();
        for own in [
            "cloud",
            "storage-work.tmp",
            "voice/rec-store",
            "events-late.json",
            "this-machine.txt",
            crate::node::folders::HOST_FOLDERS,
        ] {
            assert!(skip.contains(&own), "{own} in a backup");
            assert!(not_in_snapshot(own), "{own} in a snapshot");
            assert!(not_in_rows(own), "{own} in Postgres");
        }
        assert!(not_in_snapshot("cloud/sent/ab.json"));
        assert!(not_in_snapshot("cloud/done.json"));
        assert!(not_in_rows("cloud-restore-owed.library.json"));
    }

    /// The site itself comes along in every copy; what is large only in the copies that
    /// take it.
    #[test]
    fn the_state_comes_along() {
        let skip = backup_skip();
        for kept in [
            "ca.key",
            "authority/ca.key",
            "devices.tsv",
            "settings.json",
            "cloud-backup.json",
            "backup-schedule.json",
            "voice/waiting.jsonl",
        ] {
            assert!(!skip.contains(&kept), "{kept}");
            assert!(!not_in_snapshot(kept), "{kept}");
            assert!(!not_in_rows(kept), "{kept}");
        }
        assert!(skip.contains(&"releases") && !not_in_snapshot("releases/a.zip"));
        assert!(!not_in_rows("releases/a.zip"));
        assert!(not_in_rows("files/x") && not_in_rows("settings.env"));
        assert!(!not_in_snapshot("files/x") && !not_in_snapshot("settings.env"));
        assert!(not_in_rows("site.redb") && !not_in_snapshot("site.redb"));
    }

    /// A snapshot holds neither the backups beside the state nor the logs, wherever the site
    /// CA's folder is; the audit and Voice's recordings it does.
    #[test]
    fn backups_and_logs_are_in_no_snapshot() {
        for out in [
            "backups/site-backup-a.idnsite",
            "reports/ab/crash-1.txt",
            "node-logs/ab/1/idn.log",
            "authority/reports/ab/crash-1.txt",
            "authority/node-logs/ab/1/idn.log",
        ] {
            assert!(not_in_snapshot(out), "{out}");
        }
        for kept in ["audit.jsonl", "authority/ca.key", "voice/rec/1.vfr"] {
            assert!(!not_in_snapshot(kept), "{kept}");
        }
    }

    #[test]
    fn files_on_their_way_are_known_by_their_names() {
        for n in [
            "a.tmp",
            ".tmpAbC1",
            "up.part",
            ".partial-1",
            "x.json.bad-12",
            "site.redb.moved",
            "7.talk",
        ] {
            assert!(temporary_name(n), "{n}");
            assert!(not_in_snapshot(&format!("voice/{n}")), "{n}");
        }
        assert!(!temporary_name("settings.json") && !temporary_name("restore-pending"));
        assert!(not_in_rows("restore-pending.failed-1") && !not_in_rows("restore-pendings"));
    }

    #[test]
    fn a_name_like_another_is_not_it() {
        assert!(!not_in_snapshot("cloudy"));
        assert!(marks_of("cloudy").is_none(), "nobody decided about it");
        assert!(!At::Path("voice/rec").is("voice/recent"));
        assert!(At::Path("voice/rec").is("voice/rec/1.vfr"));
    }
}
