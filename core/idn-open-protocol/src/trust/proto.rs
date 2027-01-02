//! Trust-connection messages and the join cryptography (§E.10.2, §E.10.4).

use sha2::{Digest, Sha256};

/// ALPN of the TLS trust connection.
pub const TRUST_ALPN: &[u8] = b"idn-trust/1";

/// Base64 (RFC 4648 §4, with padding).
pub fn b64(d: &[u8]) -> String {
    idn_common::text::base64(d)
}

/// Inverse of [`b64`].
pub fn unb64(s: &str) -> Option<Vec<u8>> {
    idn_common::text::unbase64(s.trim().as_bytes())
}

/// `SHA-256(Na)`: the authority's commitment.
pub fn commit(na: &[u8; 32]) -> [u8; 32] {
    Sha256::digest(na).into()
}

/// The confirmation code: six decimal digits, the first 8 bytes of
/// `SHA-256("IDN trust code" || device SPKI || CA SPKI || Na || Nd)` as a big-endian
/// integer modulo 1 000 000 (§E.10.4). Kept as `"482913"`; shown as `"482 913"`
/// ([`show_code`]).
pub fn code(device_spki: &[u8], ca_spki: &[u8], na: &[u8], nd: &[u8]) -> String {
    six_digits(
        &Sha256::new()
            .chain_update(b"IDN trust code")
            .chain_update(device_spki)
            .chain_update(ca_spki)
            .chain_update(na)
            .chain_update(nd)
            .finalize(),
    )
}

/// Six decimal digits from a hash: its first 8 bytes (big-endian) modulo 1 000 000. The
/// bias of the modulo is below 10^-13: none worth caring about.
pub(crate) fn six_digits(h: &[u8]) -> String {
    let n = u64::from_be_bytes(h[..8].try_into().expect("a hash has 8 bytes"));
    format!("{:06}", n % 1_000_000)
}

/// A comparison code as people see it: six digits in two groups, `"482 913"` (the join
/// code and the linked computers' code alike). Anything else is shown as it is.
pub fn show_code(code: &str) -> String {
    let c = code.trim();
    if c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit()) {
        format!("{} {}", &c[..3], &c[3..])
    } else {
        c.to_owned()
    }
}

/// Whether a code someone typed or sent (`"482 913"`, `"482913"`) is `code`: spaces
/// don't count. Compared in constant time ([`same_secret`]): a code proves a person saw
/// it, and a comparison that stops at the first wrong digit tells a guesser how far it
/// got. Never equal when either is empty (spaces alone included).
pub fn same_code(typed: &str, code: &str) -> bool {
    let bare = |c: &str| c.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    same_secret(bare(typed).as_bytes(), bare(code).as_bytes())
}

/// Writes one NUL-terminated XML message (§8.1 framing).
pub fn send(w: &mut impl std::io::Write, xml: &str) -> std::io::Result<()> {
    w.write_all(xml.as_bytes())?;
    w.write_all(&[0])
}

/// [`send`] on a connection others go on using: one that fails may have left part of the
/// message out (its time-out passed half-way), so the connection is shut. (Kept in use,
/// the next message was joined to that part, and the other side couldn't read either.)
#[doc(hidden)]
pub fn send_or_shut(w: &mut std::net::TcpStream, xml: &str) -> std::io::Result<()> {
    let r = send(w, xml);
    if r.is_err() {
        let _ = w.shutdown(std::net::Shutdown::Both);
    }
    r
}

/// Reads one NUL-terminated message without reading past it, so that a TLS handshake
/// right after it is not consumed. `Ok(None)` at end of stream. Messages are capped at
/// 1 MiB (CRLs, inside TLS).
pub fn recv(r: &mut impl std::io::Read) -> std::io::Result<Option<crate::xml::Element>> {
    recv_into(r, &mut Vec::new(), MAX_MESSAGE)
}

/// The largest trust message (a CRL, inside TLS).
pub const MAX_MESSAGE: usize = 1 << 20;
/// The most text remote support carries as one clipboard or one chat message
/// (idn-site-manager.md §SM.10.7): 256 KiB counted as it travels ([`remote_text_size`]:
/// after JSON and XML escaping; plain text counts byte for byte). Refused with an error
/// past it, both ways, so that no request, answer or message comes near
/// [`MAX_MESSAGE`] (a trust message over it closes the connection).
pub const MAX_REMOTE_TEXT: usize = 256 << 10;
/// The largest remote-support request, answer or Node message as it travels
/// ([`remote_payload_size`]: its JSON after XML escaping): room for one
/// [`MAX_REMOTE_TEXT`] and what goes with it, half of [`MAX_MESSAGE`].
pub const MAX_REMOTE_PAYLOAD: usize = 512 << 10;

/// The size of `text` as it travels in a remote-support payload: a JSON string's escaping
/// (`"` `\` and control characters) and then XML's (`&` `<` `>` `"`).
pub fn remote_text_size(text: &str) -> usize {
    text.chars()
        .map(|c| match c {
            // `\"`, then `\&quot;`.
            '"' => 7,
            '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if (c as u32) < 0x20 => 6,
            '&' => 5,
            '<' | '>' => 4,
            c => c.len_utf8(),
        })
        .sum()
}

/// The size of a remote-support payload (JSON text) as it travels: after XML escaping.
pub fn remote_payload_size(payload: &str) -> usize {
    payload
        .chars()
        .map(|c| match c {
            '&' => 5,
            '<' | '>' => 4,
            '"' => 6,
            '\0' => 0,
            c => c.len_utf8(),
        })
        .sum()
}

/// `Ok` when `text` (a clipboard, a chat message: `what`) fits in [`MAX_REMOTE_TEXT`],
/// else the error to give.
pub fn check_remote_text(what: &str, text: &str) -> Result<(), String> {
    let n = remote_text_size(text);
    if n <= MAX_REMOTE_TEXT {
        Ok(())
    } else {
        Err(format!(
            "{what} is too large for remote support ({} KiB; at most {} KiB)",
            n.div_ceil(1024),
            MAX_REMOTE_TEXT >> 10
        ))
    }
}

/// The largest plain-text message (before TLS and authentication): hellos and joins are a
/// few hundred bytes, and a megabyte read byte by byte was a cheap way to burn
/// CPU.
pub const MAX_PLAIN: usize = 64 << 10;

/// `s` read until a moment in time: a peer sending one byte at a time under a read timeout
/// doesn't hold the thread for as long as it likes. Changes the socket's read timeout.
pub(crate) struct ReadBy<'a>(
    pub(crate) &'a mut std::net::TcpStream,
    pub(crate) std::time::Instant,
);

impl std::io::Read for ReadBy<'_> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let left = self
            .1
            .checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
        self.0.set_read_timeout(Some(left))?;
        self.0.read(b)
    }
}

/// [`recv_into`] a fresh message from `s`, whole by `deadline` (64 KiB at 30 s a byte held
/// the thread for days).
pub fn recv_by(
    s: &mut std::net::TcpStream,
    max: usize,
    deadline: std::time::Instant,
) -> std::io::Result<Option<crate::xml::Element>> {
    recv_into(&mut ReadBy(s, deadline), &mut Vec::new(), max)
}

/// As [`recv`], at most `max` bytes, keeping what was read in `partial` if the read times
/// out mid-message (call again with the same buffer to go on).
pub fn recv_into(
    r: &mut impl std::io::Read,
    partial: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<crate::xml::Element>> {
    let mut b = [0u8; 1];
    loop {
        // EINTR (a signal, a debugger's stop): read again, the message so far kept.
        let n = match r.read(&mut b) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            n => n?,
        };
        if n == 0 {
            return Ok(None);
        }
        if b[0] == 0 {
            break;
        }
        partial.push(b[0]);
        if partial.len() > max {
            return Err(std::io::Error::other("trust message too long"));
        }
    }
    let text = String::from_utf8(std::mem::take(partial))
        .map_err(|_| std::io::Error::other("trust message is not UTF-8"))?;
    crate::xml::parse(&text).map(Some).ok_or_else(|| {
        // The peer's text, cut short and on one line: it goes to the log.
        let shown: String = text
            .chars()
            .take(200)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        std::io::Error::other(format!("unparsable trust message: {shown}"))
    })
}

/// Constant-time equality.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A secret given (`given`) against the one set (`want`), in constant time ([`same`]):
/// never equal when either is empty, so a token set to "" (or none given) opens nothing
/// (a link module's webhook whose token was "" took
/// `?token=`). Every token, key and credential check uses this; [`same`] is for MACs and
/// hashes of fixed length (moved here from the link's modules, refactor 2026-12-02).
pub fn same_secret(given: &[u8], want: &[u8]) -> bool {
    !given.is_empty() && !want.is_empty() && same(given, want)
}

/// The hello's attributes with which a site gateway says where a trust connection it
/// relays came from, and which address of the gateway's it was made to (§E.10.10). The
/// gateway removes them from every hello it relays before adding its own; the authority
/// believes them only when an enrolled machine of the site signed them.
pub const RELAYED_ATTRS: [&str; 6] = [
    "relayed_from",
    "relayed_to",
    "relayed_at",
    "relayed_n",
    "relayed_cert",
    "relayed_sig",
];

/// What a gateway signs for a relayed connection: `"IDN relayed from" ‖ f(from) ‖ f(to)
/// ‖ f(at) ‖ f(n)`, where `f(v)` is v's length as 4 bytes big-endian, then v; `from`, `to`
/// and `at` as the attributes carry them (§E.10.10).
pub fn relayed_message(from: &str, to: &str, at: &str, n: &[u8]) -> Vec<u8> {
    let mut m = b"IDN relayed from".to_vec();
    for v in [from.as_bytes(), to.as_bytes(), at.as_bytes(), n] {
        m.extend_from_slice(&(v.len() as u32).to_be_bytes());
        m.extend_from_slice(v);
    }
    m
}

/// On a dedicated stream, a device's first message that asks which address the connection
/// was made to, and the authority's answer (`at`: `address:port`; an `also` with an `at` for
/// each other address its administrator named), after which it closes (§E.10.2).
pub const ADDRESS_ASKED: &str = "idn_address";
pub const ADDRESS_SAID: &str = "idn_address_result";

/// On an enrolled device's trust connection, its question whether the authority is still
/// there, asked as the connection starts and when nothing has come from it for some seconds,
/// and the authority's answer, sent at once whatever else it is doing for the device (§E.10.2).
/// Neither has attributes. A device that gets nothing for 10 s after asking ends the connection
/// and looks for its site again, on any system: what TCP says of a peer that vanished differs
/// between them. Not where the authority has never answered on that connection: it may not know
/// the question, and isn't asked again.
pub const PING: &str = "idn_ping";
pub const PING_ANSWERED: &str = "idn_ping_result";

/// What a joining device signs with its own key to prove it holds it (§E.10.4,
/// §E.10.10): `"IDN join key proof" ‖ f(device SPKI) ‖ f(CA SPKI) ‖ f(fresh) ‖ f(Nd)`,
/// where `f(v)` is v's length as 4 bytes big-endian, then v. `fresh` is the authority's
/// value of this one join (its commitment `c`, or `Na` of a code challenge), so a
/// signature heard on the wire proves nothing in another join.
pub fn join_proof(device_spki: &[u8], ca_spki: &[u8], fresh: &[u8], nd: &[u8]) -> Vec<u8> {
    let mut m = b"IDN join key proof".to_vec();
    for v in [device_spki, ca_spki, fresh, nd] {
        m.extend_from_slice(&(v.len() as u32).to_be_bytes());
        m.extend_from_slice(v);
    }
    m
}

/// Whether `sig` is the Ed25519 signature of `message` by the key of `device_spki`
/// (a joining device's [`join_proof`]).
pub fn join_proved(device_spki: &[u8], message: &[u8], sig: &[u8]) -> bool {
    use ring::signature::{ED25519, UnparsedPublicKey};
    crate::trust::pki::public_from_spki(device_spki).is_some_and(|public| {
        UnparsedPublicKey::new(&ED25519, public)
            .verify(message, sig)
            .is_ok()
    })
}

/// `a` with an IPv4-mapped address as IPv4, and nothing of an IPv6 one's but address and
/// port: the same address compares equal however it was come by.
pub fn plain_address(a: std::net::SocketAddr) -> std::net::SocketAddr {
    std::net::SocketAddr::new(a.ip().to_canonical(), a.port())
}

/// `hello` without any of the [`RELAYED_ATTRS`] its sender put in.
pub fn unvouched(hello: &crate::xml::Element) -> crate::xml::Element {
    let mut e = hello.clone();
    e.attrs
        .retain(|(k, _)| !RELAYED_ATTRS.contains(&k.as_str()));
    e
}

/// `hello` as a site gateway relays it for a connection from `from`, made to the gateway's
/// own address `to` (§E.10.10): the sender's [`RELAYED_ATTRS`] removed, then both signed
/// with the gateway's site key (`key`) and sent with its certificate (`cert_der`).
pub fn vouched(
    hello: &crate::xml::Element,
    key: &crate::trust::pki::KeyFile,
    cert_der: &[u8],
    from: std::net::IpAddr,
    to: std::net::SocketAddr,
) -> std::io::Result<crate::xml::Element> {
    let from = from.to_canonical().to_string();
    let to = plain_address(to).to_string();
    let at = idn_common::epoch::secs().to_string();
    let n = crate::random::secure_random::<16>();
    let sig = key.sign(&relayed_message(&from, &to, &at, &n))?;
    Ok(unvouched(hello)
        .with_attr("relayed_from", &from)
        .with_attr("relayed_to", &to)
        .with_attr("relayed_at", &at)
        .with_attr("relayed_n", &b64(&n))
        .with_attr("relayed_cert", &b64(cert_der))
        .with_attr("relayed_sig", &b64(&sig)))
}

#[cfg(test)]
mod tests {
    /// Remote support's text is counted as it travels: escaping counts, so the largest
    /// text allowed stays well under a trust message's cap whatever it holds.
    #[test]
    fn remote_text_is_counted_as_it_travels() {
        use super::{
            MAX_MESSAGE, MAX_REMOTE_PAYLOAD, MAX_REMOTE_TEXT, check_remote_text,
            remote_payload_size, remote_text_size,
        };
        assert_eq!(remote_text_size("plain é"), "plain é".len());
        assert_eq!(remote_text_size("\"<&\n\u{1}"), 7 + 4 + 5 + 2 + 6);
        // The measure is exact: the text in JSON, then XML-escaped.
        for t in ["a\"b<c>d&e\\f\u{1}\t\u{7f}é", "plain", ""] {
            let json = serde_json::to_string(t).unwrap();
            let wire = crate::control::escape_attr(&json);
            // (The JSON string's own quotes: `&quot;` each.)
            assert_eq!(remote_text_size(t) + 12, wire.len(), "{t:?}");
            assert_eq!(remote_payload_size(&json), wire.len(), "{t:?}");
        }
        assert!(check_remote_text("the clipboard", &"x".repeat(MAX_REMOTE_TEXT)).is_ok());
        let e = check_remote_text("the clipboard", &"x".repeat(MAX_REMOTE_TEXT + 1)).unwrap_err();
        assert!(e.contains("too large") && e.contains("256 KiB"), "{e}");
        // Quotes cost 7 bytes each as they travel: fewer of them fit.
        assert!(check_remote_text("chat", &"\"".repeat(MAX_REMOTE_TEXT / 7 + 1)).is_err());
        const { assert!(MAX_REMOTE_TEXT < MAX_REMOTE_PAYLOAD && MAX_REMOTE_PAYLOAD < MAX_MESSAGE) };
    }

    /// A gateway's hello: the sender's relayed address replaced by the gateway's, signed
    /// over exactly the attributes sent (§E.10.10).
    #[test]
    fn a_vouched_hello_is_signed_and_replaces_the_senders_claim() {
        use super::{b64, relayed_message, unb64, vouched};
        use ring::signature::{ED25519, UnparsedPublicKey};
        let sent = crate::xml::parse(
            r#"<idn_trust version="2" relayed_from="198.51.100.9" relayed_to="198.51.100.9:1" relayed_n="AAAA"/>"#,
        )
        .unwrap();
        let key = crate::trust::pki::KeyFile::generate().unwrap();
        let from: std::net::IpAddr = "::ffff:203.0.113.7".parse().unwrap();
        let to: std::net::SocketAddr = "[::ffff:203.0.113.1]:5959".parse().unwrap();
        let v = vouched(&sent, &key, b"cert", from, to).unwrap();
        assert_eq!(v.attr("version"), Some("2"));
        assert_eq!(
            v.attrs.iter().filter(|(k, _)| k == "relayed_from").count(),
            1
        );
        assert_eq!(v.attrs.iter().filter(|(k, _)| k == "relayed_n").count(), 1);
        // The address as the gateway sees it, IPv4 mapped addresses as IPv4.
        assert_eq!(v.attr("relayed_from"), Some("203.0.113.7"));
        assert_eq!(v.attrs.iter().filter(|(k, _)| k == "relayed_to").count(), 1);
        assert_eq!(v.attr("relayed_to"), Some("203.0.113.1:5959"));
        // One address, however it was come by (a listener for IPv6 and IPv4 says it mapped).
        let v6 = |s: &str| super::plain_address(s.parse().unwrap()).to_string();
        assert_eq!(v6("[::ffff:203.0.113.1]:5959"), "203.0.113.1:5959");
        assert_eq!(v6("[fe80::1%3]:5959"), "[fe80::1]:5959");
        assert_eq!(v.attr("relayed_cert"), Some(b64(b"cert").as_str()));
        let n = unb64(v.attr("relayed_n").unwrap()).unwrap();
        assert_eq!(n.len(), 16);
        let sig = unb64(v.attr("relayed_sig").unwrap()).unwrap();
        let (at, to) = (v.attr("relayed_at").unwrap(), "203.0.113.1:5959");
        let m = relayed_message("203.0.113.7", to, at, &n);
        assert!(
            UnparsedPublicKey::new(&ED25519, key.public)
                .verify(&m, &sig)
                .is_ok()
        );
        for other in [
            relayed_message("198.51.100.9", to, at, &n),
            relayed_message("203.0.113.7", "203.0.113.2:5959", at, &n),
        ] {
            assert!(
                UnparsedPublicKey::new(&ED25519, key.public)
                    .verify(&other, &sig)
                    .is_err()
            );
        }
    }

    #[test]
    fn an_empty_secret_opens_nothing() {
        use super::{same, same_secret};
        assert!(same_secret(b"abc", b"abc"));
        assert!(!same_secret(b"abc", b"abd"));
        assert!(!same_secret(b"abc", b"abcd"));
        assert!(!same_secret(b"", b""));
        assert!(!same_secret(b"abc", b""));
        assert!(!same_secret(b"", b"abc"));
        // `same` itself: empty equals empty (fixed-length MACs never are).
        assert!(same(b"", b""));
        assert!(!same(b"ab", b"abc"));
    }

    /// The other side stops reading for longer than the write time-out, then reads again:
    /// the connection is over, no message comes joined to part of another.
    #[test]
    fn a_connection_ends_at_a_message_cut_off() {
        use std::net::{TcpListener, TcpStream};
        use std::time::Duration;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut w = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut peer, _) = l.accept().unwrap();
        w.set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let long = format!(r#"<idn_crl crl="{}"/>"#, "A".repeat(256 << 10));
        let mut whole = 0;
        while super::send_or_shut(&mut w, &long).is_ok() {
            whole += 1;
            assert!(whole < 1000, "a peer that reads nothing takes no more");
        }
        // It reads again: what was sent whole, then the end.
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let reading = std::thread::spawn(move || {
            let mut got = Vec::new();
            let _ = std::io::Read::read_to_end(&mut peer, &mut got);
            got
        });
        assert!(super::send_or_shut(&mut w, "<idn_directory/>").is_err());
        let got = reading.join().unwrap();
        assert_eq!(got.iter().filter(|b| **b == 0).count(), whole);
        assert!(!got.ends_with(b"<idn_directory/>\0"));
    }

    /// EINTR in the middle of a message (a debugger's stop, a signal): read on, nothing
    /// lost; and a poll timeout to every caller (sessions dropped before).
    #[test]
    fn an_interrupted_read_goes_on() {
        struct Flaky(std::io::Cursor<Vec<u8>>, u32);
        impl std::io::Read for Flaky {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.1 += 1;
                if self.1.is_multiple_of(3) {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                self.0.read(b)
            }
        }
        let mut r = Flaky(
            std::io::Cursor::new(b"<idn_trust_ok ca=\"x\"/>\0".to_vec()),
            0,
        );
        let m = super::recv_into(&mut r, &mut Vec::new(), 1024)
            .unwrap()
            .unwrap();
        assert_eq!(m.name, "idn_trust_ok");
        assert!(crate::transport::is_poll_timeout(
            &std::io::ErrorKind::Interrupted.into()
        ));
    }

    use super::*;

    #[test]
    fn code_is_six_digits_and_depends_on_everything() {
        let c = code(b"dev", b"ca", &[1; 32], &[2; 32]);
        assert_eq!(c.len(), 6);
        assert!(c.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(c, code(b"dev", b"ca", &[1; 32], &[2; 32]));
        for other in [
            code(b"dex", b"ca", &[1; 32], &[2; 32]),
            code(b"dev", b"cb", &[1; 32], &[2; 32]),
            code(b"dev", b"ca", &[3; 32], &[2; 32]),
            code(b"dev", b"ca", &[1; 32], &[4; 32]),
        ] {
            assert_ne!(other, c);
        }
        // The first 8 bytes of the hash modulo 10^6: against a direct computation.
        let h = Sha256::new()
            .chain_update(b"IDN trust code")
            .chain_update(b"dev")
            .chain_update(b"ca")
            .chain_update([1u8; 32])
            .chain_update([2u8; 32])
            .finalize();
        let n = u64::from_be_bytes(h[..8].try_into().unwrap()) % 1_000_000;
        assert_eq!(c.parse::<u64>().unwrap(), n);
        // Leading zeros kept.
        assert_eq!(six_digits(&[0; 8]), "000000");
        assert_eq!(six_digits(&[0, 0, 0, 0, 0, 0, 0, 42]), "000042");
        assert_eq!(unb64(&b64(&[0, 255, 7])), Some(vec![0, 255, 7]));
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"ab", b"abc"));
    }

    #[test]
    fn codes_show_in_two_groups_and_compare_with_or_without_the_space() {
        assert_eq!(show_code("482913"), "482 913");
        assert_eq!(show_code("004213"), "004 213");
        assert_eq!(show_code(" 482913\n"), "482 913");
        // Not six digits: as it is (an older peer's code, an empty one).
        assert_eq!(show_code("K7Q2"), "K7Q2");
        assert_eq!(show_code(""), "");
        assert!(same_code("482913", "482913"));
        assert!(same_code("482 913", "482913"));
        assert!(same_code(" 482 913 ", "482 913"));
        assert!(!same_code("482914", "482913"));
        assert!(!same_code("48291", "482913"));
        assert!(!same_code("", ""));
        assert!(!same_code("", " "), "spaces alone are no code");
    }

    /// §E.10.4, §E.10.10: the bytes a joining device and a gateway sign, written out: each
    /// field after the label as its length in 4 bytes, big-endian, then itself.
    #[test]
    fn signed_join_messages_have_the_spec_s_bytes() {
        use super::{join_proof, relayed_message};
        let mut want = b"IDN join key proof".to_vec();
        want.extend_from_slice(b"\x00\x00\x00\x03dev");
        want.extend_from_slice(b"\x00\x00\x00\x02ca");
        want.extend_from_slice(b"\x00\x00\x00\x01c");
        want.extend_from_slice(b"\x00\x00\x00\x02nd");
        assert_eq!(join_proof(b"dev", b"ca", b"c", b"nd"), want);
        let mut want = b"IDN relayed from".to_vec();
        want.extend_from_slice(b"\x00\x00\x00\x0b203.0.113.7");
        want.extend_from_slice(b"\x00\x00\x00\x10203.0.113.1:5959");
        want.extend_from_slice(b"\x00\x00\x00\x0a1763450000");
        want.extend_from_slice(b"\x00\x00\x00\x04\x01\x02\x03\x04");
        assert_eq!(
            relayed_message(
                "203.0.113.7",
                "203.0.113.1:5959",
                "1763450000",
                &[1, 2, 3, 4]
            ),
            want
        );
        // A field moved over its border is another message.
        assert_ne!(
            join_proof(b"de", b"vca", b"c", b"nd"),
            join_proof(b"dev", b"ca", b"c", b"nd")
        );
    }

    /// Before anyone is known, a message past its cap is refused, not collected.
    #[test]
    fn a_message_past_its_cap_is_refused() {
        use super::{MAX_PLAIN, recv_into};
        use std::io::Read as _;
        let mut endless = std::io::repeat(b'x').take(4 * MAX_PLAIN as u64);
        let e = recv_into(&mut endless, &mut Vec::new(), MAX_PLAIN).unwrap_err();
        assert!(e.to_string().contains("too long"), "{e}");
        // Read no further than the cap.
        assert_eq!(endless.limit(), 3 * MAX_PLAIN as u64 - 1);
        // One of exactly the cap is read.
        let mut text = format!("<a>{}</a>", "x".repeat(MAX_PLAIN - 7)).into_bytes();
        assert_eq!(text.len(), MAX_PLAIN);
        text.push(0);
        let m = recv_into(&mut text.as_slice(), &mut Vec::new(), MAX_PLAIN)
            .unwrap()
            .unwrap();
        assert_eq!(m.name, "a");
    }

    /// The whole message is due by the deadline, however steadily its bytes come.
    #[test]
    fn a_message_sent_slowly_is_given_up_on() {
        use super::{MAX_PLAIN, recv_by};
        use std::io::Write as _;
        use std::time::{Duration, Instant};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut w = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut r, _) = l.accept().unwrap();
        let slow = std::thread::spawn(move || {
            for _ in 0..200 {
                if w.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t = Instant::now();
        let by = t + Duration::from_millis(200);
        assert!(recv_by(&mut r, MAX_PLAIN, by).is_err());
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        drop(r);
        slow.join().unwrap();
    }
}
