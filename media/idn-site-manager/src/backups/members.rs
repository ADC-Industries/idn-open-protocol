//! This machine's own members of the site, which stop no restore: the machine the Site Manager
//! runs on and the services its host joined.

use super::*;

/// Why a restore is refused into a site machines have joined.
pub(crate) const MACHINES_JOINED: &str = "machines have joined this site: restore only into a Site Manager that only its own machine has joined";

/// One writer of [`OWN_SERVICES`] at a time (services joining at once).
static OWN_SERVICES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The machine this Site Manager runs on, noted at its start ([`THIS_MACHINE`]).
pub(crate) fn note_this_machine(dir: &Path, fingerprint: Option<&str>) -> io::Result<()> {
    let f = dir.join(THIS_MACHINE);
    match fingerprint {
        Some(fp) => idn_common::fsutil::write(&f, format!("{fp}\n")),
        None => match std::fs::remove_file(&f) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// The fingerprint noted in [`THIS_MACHINE`].
pub(crate) fn this_machine(dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(dir.join(THIS_MACHINE)).ok()?;
    Some(s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// A service of this machine joined by its host ([`OWN_SERVICES`]); already noted: kept.
/// An error when the list there can't be read: written anew it would lose the others, which
/// then count as machines that joined ([`machines_joined`]).
pub(crate) fn note_own_service(dir: &Path, fingerprint: &str) -> io::Result<()> {
    use idn_common::sync::LockOk as _;
    let _one = OWN_SERVICES_LOCK.lock_ok();
    let f = dir.join(OWN_SERVICES);
    let mut s = match std::fs::read_to_string(&f) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", f.display()))),
    };
    if s.lines().any(|l| l.trim() == fingerprint) {
        return Ok(());
    }
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s.push_str(fingerprint);
    s.push('\n');
    idn_common::fsutil::write(&f, s)
}

/// This machine's own members of the site: [`THIS_MACHINE`] and [`OWN_SERVICES`].
fn own_members(dir: &Path) -> std::collections::HashSet<String> {
    [THIS_MACHINE, OWN_SERVICES]
        .iter()
        .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
        .flat_map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The site's machine list `list` (`devices.tsv`'s lines) without this machine's own members
/// ([`own_members`]), for a staged restore's check: the same list when it is staged and at
/// the start that puts it in place, whichever of this machine's own services joined in
/// between (one joining after the staging stopped the restore; [`machines_joined`]
/// doesn't count them either).
pub(crate) fn others(dir: &Path, list: &[u8]) -> Vec<u8> {
    let own = own_members(dir);
    let mut out = Vec::with_capacity(list.len());
    for l in list.split_inclusive(|b| *b == b'\n') {
        let fingerprint = l
            .split(|b| *b == b'\t')
            .nth(1)
            .and_then(|f| std::str::from_utf8(f).ok())
            .map(str::trim);
        if !fingerprint.is_some_and(|f| own.contains(f)) {
            out.extend_from_slice(l);
        }
    }
    out
}

/// Whether machines have joined the site (§SM.8: a restore is for a Site Manager with
/// none yet). This machine's own members don't count: the machine the Site Manager runs
/// on (it is given a certificate from the restored keys at the start) and the services
/// its host joined with `join_own_site` (each joins the restored site anew).
pub(crate) fn machines_joined(a: &idn_authority::Authority, dir: &Path) -> bool {
    let own = own_members(dir);
    a.devices().iter().any(|d| !own.contains(&d.fingerprint))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A staged restore's machine list leaves this machine's own members out: a service of
    /// the host that joins after the staging changes nothing of it, another machine does.
    #[test]
    fn a_service_of_the_host_joined_since_doesnt_change_the_staged_list() {
        let dir = idn_common::testing::TempDir::new("idn-sm-others");
        idn_common::fsutil::write(dir.join(THIS_MACHINE), "aa\n").unwrap();
        note_own_service(&dir, "bb").unwrap();
        let line = |serial: u32, fp: &str| format!("{serial}\t{fp}\tapp\t0\t0\tName\n");
        let staged = others(&dir, (line(1, "aa") + &line(2, "bb")).as_bytes());
        assert!(staged.is_empty(), "only its own");
        // A service joined after the staging, noted as it joined.
        note_own_service(&dir, "cc").unwrap();
        let now = line(1, "aa") + &line(2, "bb") + &line(3, "cc");
        assert_eq!(others(&dir, now.as_bytes()), staged);
        // Another machine counts, whole line kept.
        let with = now + &line(4, "dd");
        assert_eq!(others(&dir, with.as_bytes()), line(4, "dd").as_bytes());
        // A name that holds an own fingerprint is no own member.
        let named = "5\tee\tapp\t0\t0\taa\n";
        assert_eq!(others(&dir, named.as_bytes()), named.as_bytes());
    }

    /// This machine's own services are noted one a line, each once; a list that can't be
    /// read is left as it is.
    #[test]
    fn a_list_of_own_services_that_cant_be_read_is_kept() {
        let d = idn_common::testing::TempDir::new("idn-sm-own-services");
        for fp in ["aa", "bb", "aa"] {
            note_own_service(&d, fp).unwrap();
        }
        let f = d.join(OWN_SERVICES);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "aa\nbb\n");
        // (Not text: read_to_string fails, with the file there.)
        std::fs::write(&f, b"aa\n\xff\n").unwrap();
        let e = note_own_service(&d, "cc").unwrap_err();
        assert!(e.to_string().contains(OWN_SERVICES), "{e}");
        assert_eq!(std::fs::read(&f).unwrap(), b"aa\n\xff\n");
    }
}
