//! What guards a door, shared by this library and the web server above it (`idn-web`):
//! per-address limits ([`limits`]), the names of the engines' headers and cookies
//! ([`guard`]), password hashes, loopback names and this program's site membership.
//! (Until 2026-12-09 inside `web`; that module is now the crate `idn-web`.)

pub mod guard;
pub mod limits;

use crate::trust::Enrollment;
use idn_common::sync::RwLockOk as _;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, RwLock, Weak};

/// The machine's site membership now, for a network port's certificate (`None`: not in a
/// site, or none known here).
pub type Membership = Arc<dyn Fn() -> Option<Arc<Enrollment>> + Send + Sync>;

/// The membership of this program's connection to its IDN Node (the last made).
static PROCESS: RwLock<Option<Weak<Enrollment>>> = RwLock::new(None);

/// Makes `e` this program's membership for [`process_membership`] (done by
/// [`crate::node::Node::connect`]).
pub fn use_membership(e: &Arc<Enrollment>) {
    *PROCESS.write_ok() = Some(Arc::downgrade(e));
}

/// This program's membership as its IDN Node holds it: what the network ports'
/// certificates (`idn_web::lan`) are presented the site's certificate from.
pub fn process_membership() -> Membership {
    Arc::new(|| PROCESS.read_ok().as_ref()?.upgrade())
}

/// Whether `name` (a Host's, without its port) is this machine's loopback: `localhost`
/// and the names under it (RFC 6761: browsers keep them on the machine), `127.0.0.0/8`,
/// `::1` (bracketed or not) and `::ffff:127.x.y.z`; any case, a trailing dot allowed.
pub fn is_loopback_name(name: &str) -> bool {
    let n = name.trim().trim_end_matches('.');
    let n = n
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(n);
    let lower = n.to_ascii_lowercase();
    if lower == "localhost" || lower.len() > ".localhost".len() && lower.ends_with(".localhost") {
        return true;
    }
    match n.parse::<IpAddr>() {
        Ok(IpAddr::V4(a)) => a.is_loopback(),
        Ok(IpAddr::V6(a)) => a.is_loopback() || a.to_ipv4_mapped().is_some_and(|v| v.is_loopback()),
        Err(_) => false,
    }
}

/// An Argon2id hash of a password (PHC string format).
pub fn hash_password(p: &str) -> io::Result<String> {
    use argon2::password_hash::PasswordHasher;
    argon2::Argon2::default()
        .hash_password_with_salt(p.as_bytes(), &crate::random::secure_random::<16>())
        .map(|h| h.to_string())
        .map_err(|e| io::Error::other(e.to_string()))
}

/// Whether `p` matches `hash` (from [`hash_password`]).
pub fn verify_password(hash: &str, p: &str) -> bool {
    use argon2::password_hash::PasswordVerifier;
    // (The parameters and salt are the hash's own: hashes made before argon2 0.6 check
    // the same.)
    argon2::Argon2::default()
        .verify_password(p.as_bytes(), hash)
        .is_ok()
}
