//! SHA-256 in the forms the code wants: the bytes, lower-case hex (a package's checksum, a
//! file's version, an id made from a name), and a file's or a reader's whole contents.

use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;

/// The SHA-256 of `b`.
pub fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// The SHA-256 of `b` as lower-case hex (64 characters).
pub fn sha256_hex(b: &[u8]) -> String {
    idn_common::hex::hex(&sha256(b))
}

/// Whether `s` is a SHA-256 written as hex: 64 digits.
pub fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The SHA-256 of everything `r` gives up to its end, as lower-case hex (64 characters):
/// read in 1 MiB pieces, blocking. A read error (an interruption too) is returned as is.
pub fn sha256_read_hex(mut r: impl Read) -> io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(idn_common::hex::hex(&h.finalize()))
}

/// The SHA-256 of the file at `path` as lower-case hex (64 characters), read in pieces
/// ([`sha256_read_hex`], blocking): opening it fails as [`std::fs::File::open`] does.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_read_hex(std::fs::File::open(path)?)
}

#[cfg(test)]
mod tests {
    /// FIPS 180-2's "abc".
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn abc() {
        assert_eq!(super::sha256_hex(b"abc"), ABC);
        assert!(super::valid_sha256(ABC));
        for no in ["", &ABC[1..], &ABC.replace('b', "g")] {
            assert!(!super::valid_sha256(no), "{no}");
        }
    }

    #[test]
    fn a_file_as_its_bytes() {
        let f = std::env::temp_dir().join(format!("idn-hash-file-{}", std::process::id()));
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(super::sha256_file(&f).unwrap(), ABC);
        assert_eq!(super::sha256_read_hex(&b"abc"[..]).unwrap(), ABC);
        std::fs::remove_file(&f).unwrap();
        assert_eq!(
            super::sha256_file(&f).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
}
