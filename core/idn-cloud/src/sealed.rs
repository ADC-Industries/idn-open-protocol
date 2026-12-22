//! Sign-ins kept encrypted (ChaCha20-Poly1305) with a key of this machine: the key in its
//! own file ([`KEY_FILE`], readable by this account only), which a program keeps out of
//! its backups and exports. Sealed text copied to another machine, or restored there from
//! a backup, can't be opened: its sign-ins are entered again.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use std::io;
use std::path::{Path, PathBuf};

/// The key's file name, in the folder given to [`Sealed::new`].
pub const KEY_FILE: &str = "cloud.key";

/// Sealing and opening with the key in a folder.
pub struct Sealed {
    key: LessSafeKey,
}

impl Sealed {
    /// The key in `dir` ([`KEY_FILE`]), made (random) if there is none.
    pub fn new(dir: &Path) -> io::Result<Sealed> {
        let path: PathBuf = dir.join(KEY_FILE);
        let k = match std::fs::read(&path) {
            Ok(k) if k.len() == 32 => k,
            Ok(_) => {
                return Err(idn_common::err::invalid_data(format!(
                    "{}: not a key",
                    path.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir_all(dir)?;
                let k = idn_open_protocol::random::secure_random::<32>().to_vec();
                idn_common::fsutil::write_private(&path, &k)?;
                k
            }
            Err(e) => return Err(e),
        };
        Ok(Sealed {
            key: LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &k).expect("a 32-byte key")),
        })
    }

    /// `plain` sealed, as text (base64 of the nonce and the sealed bytes).
    pub fn seal(&self, plain: &[u8]) -> String {
        let n = idn_open_protocol::random::secure_random::<12>();
        let mut b = plain.to_vec();
        self.key
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(n), Aad::empty(), &mut b)
            .expect("sealing in memory");
        let mut out = n.to_vec();
        out.extend_from_slice(&b);
        idn_common::text::base64(out)
    }

    /// What [`Sealed::seal`] sealed with this key; an error for text sealed elsewhere.
    pub fn open(&self, text: &str) -> io::Result<Vec<u8>> {
        let bad = || {
            idn_common::err::invalid_data(
                "sealed with a key this machine doesn't hold (a restore to another machine, or its key file gone): sign in again",
            )
        };
        let b = idn_common::text::unbase64(text.trim()).ok_or_else(bad)?;
        if b.len() < 12 + 16 {
            return Err(bad());
        }
        let (n, rest) = b.split_at(12);
        let mut rest = rest.to_vec();
        let nonce = Nonce::try_assume_unique_for_key(n).map_err(|_| bad())?;
        let plain = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut rest)
            .map_err(|_| bad())?;
        Ok(plain.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_opens_here_only() {
        let d = std::env::temp_dir().join(format!("idn-cloud-sealed-{}", std::process::id()));
        let a = Sealed::new(&d.join("a")).unwrap();
        let s = a.seal(b"secret");
        assert!(!s.contains("secret"));
        assert_eq!(a.open(&s).unwrap(), b"secret");
        // The same key again from its file.
        assert_eq!(
            Sealed::new(&d.join("a")).unwrap().open(&s).unwrap(),
            b"secret"
        );
        let b = Sealed::new(&d.join("b")).unwrap();
        assert!(b.open(&s).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
