//! A password as rclone keeps one in its settings ("obscured": not a secret form, only
//! one that doesn't show the password at a glance). rclone takes passwords of its
//! remotes in this form only. As rclone documents and does it: AES-256 in counter mode
//! under a fixed, published key, a random 16-byte start value in front, the whole in
//! URL-safe base64 without padding.

use aes::Aes256;
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit, StreamCipher};

/// rclone's fixed key.
const KEY: [u8; 32] = [
    0x9c, 0x93, 0x5b, 0x48, 0x73, 0x0a, 0x55, 0x4d, 0x6b, 0xfd, 0x7c, 0x63, 0xc8, 0x86, 0xa9, 0x2b,
    0xd3, 0x90, 0x19, 0x8e, 0xb8, 0x12, 0x8a, 0xfb, 0xf4, 0xde, 0x16, 0x2b, 0x8b, 0x95, 0xf6, 0x38,
];

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn with_start(start: [u8; 16], pass: &str) -> String {
    let mut out = start.to_vec();
    out.extend_from_slice(pass.as_bytes());
    let mut c = Ctr128BE::<Aes256>::new(&KEY.into(), &start.into());
    c.apply_keystream(&mut out[16..]);
    let mut text = String::with_capacity(out.len().div_ceil(3) * 4);
    for chunk in out.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            text.push(BASE64[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    text
}

/// `pass` obscured, as `rclone obscure` gives it (another start value each time).
pub fn obscured(pass: &str) -> String {
    with_start(idn_open_protocol::random::secure_random::<16>(), pass)
}

/// `pass` obscured with one start value for the whole run: the same password gives the
/// same text each time. For a place named in a call ([`crate::Remote::fs`]): rclone
/// takes two places for one store only when what stands before the path is the same in
/// both (a copy's destination and the folder its removed files go to).
pub fn obscured_same(pass: &str) -> String {
    static START: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();
    with_start(
        *START.get_or_init(idn_open_protocol::random::secure_random::<16>),
        pass,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_is_start_value_then_the_password_in_counter_mode() {
        let a = with_start([0; 16], "");
        // (16 zero bytes: 22 characters, no padding.)
        assert_eq!(a, "AAAAAAAAAAAAAAAAAAAAAA");
        let b = with_start([7; 16], "potato");
        assert_eq!(b.len(), (16usize + 6).div_ceil(3) * 4 - 2);
        assert!(b.bytes().all(|c| BASE64.contains(&c)));
        // (The same start value and password give the same text; another password
        // changes only what follows the start value.)
        assert_eq!(b, with_start([7; 16], "potato"));
        let c = with_start([7; 16], "tomato");
        assert_eq!(b[..21], c[..21]);
        assert_ne!(b, c);
        assert_ne!(obscured("potato"), obscured("potato"));
        assert_eq!(obscured_same("potato"), obscured_same("potato"));
        assert_ne!(obscured_same("potato"), obscured_same("tomato"));
    }

    /// The text rclone itself reads: made apart from this code, from its published key and
    /// form. (Another key or form would fail every place with a password at its first use.)
    #[test]
    fn rclone_reads_what_is_obscured() {
        assert_eq!(
            with_start([b'a'; 16], "potato"),
            "YWFhYWFhYWFhYWFhYWFhYXMaGgIlEQ"
        );
        assert_eq!(
            with_start([b'b'; 16], "potato"),
            "YmJiYmJiYmJiYmJiYmJiYp3gcEWbAw"
        );
    }
}
