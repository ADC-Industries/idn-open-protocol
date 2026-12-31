//! Small text forms every program reads and writes: a picture size (`1280x720`), on or
//! off, bytes as base64 (hex is in [`crate::hex`]). One copy each (they had been written
//! again in a dozen places, with different rules).

/// On or off as a person, a file or a variable says it: `on`/`off`, `true`/`false`,
/// `yes`/`no` or `1`/`0`, any case, spaces around ignored. `None` for anything else, and
/// for `""`: empty means "not set", and what that means is the caller's (most settings:
/// off, the default; some: unset, the machine's choice). The settings had four word
/// lists, some taking `1` and not `yes`, some only `on` and `true`.
pub fn parse_on_off(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

/// A setting that is on or off, as a person typed it for `key` (`captions.on`): empty is
/// off (the default), else [`parse_on_off`]; the error names the key and the words.
pub fn on_off_setting(key: &str, v: &str) -> Result<bool, String> {
    if v.trim().is_empty() {
        return Ok(false);
    }
    parse_on_off(v).ok_or_else(|| format!("{key} {:?}: on or off", v.trim()))
}

/// The first key of the JSON object `v` that isn't among `known`, for a request refused by the
/// name it misspells. One given as null asks for nothing: passed over, as is a `v` that is no
/// object.
pub fn unknown_key<'a>(v: &'a serde_json::Value, known: &[&str]) -> Option<&'a str> {
    let given = v.as_object().into_iter().flatten();
    let mut keys = given.filter(|(_, x)| !x.is_null()).map(|(k, _)| k.as_str());
    keys.find(|k| !known.contains(k))
}

/// `text` with every absolute file path in it cut to the file's own name: for a failure told
/// to people and programs elsewhere (the log keeps the whole of it). A path goes on to the
/// next `": "` or the line's end, spaces and all, which is how the system's and FFmpeg's
/// messages put one (`opening PATH: why`).
pub fn without_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut at, mut before) = (0, ' ');
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        if (before.is_whitespace() || "\"'`([<{=:,".contains(before)) && starts_a_path(rest) {
            let ends = [rest.find('\n'), rest.find(": ")];
            let end = ends.into_iter().flatten().min().unwrap_or(rest.len());
            let path = rest[..end].trim_end_matches(['/', '\\']);
            out.push_str(path.rsplit(['/', '\\']).next().unwrap_or(""));
            at += end;
            before = 'a';
            continue;
        }
        out.push(c);
        at += c.len_utf8();
        before = c;
    }
    out
}

/// Whether `s` starts as an absolute path does: `/x`, `C:\x`, `\\server`.
fn starts_a_path(s: &str) -> bool {
    match s.as_bytes() {
        [b'/', next, ..] => !next.is_ascii_whitespace(),
        [drive, b':', b'\\' | b'/', ..] => drive.is_ascii_alphabetic(),
        [b'\\', b'\\', ..] => true,
        _ => false,
    }
}

/// `WIDTHxHEIGHT` (`x` or `X`, spaces around allowed), each 1–16384. Callers narrow it
/// further where they need to.
pub fn parse_size(s: &str) -> Option<(usize, usize)> {
    let (w, h) = s.trim().split_once(['x', 'X'])?;
    let (w, h): (usize, usize) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    ((1..=16384).contains(&w) && (1..=16384).contains(&h)).then_some((w, h))
}

/// An address with a scheme (`scheme://[login@]host[:port]…`), taken apart for showing it:
/// the parts in order, `login`'s `@` aside, are the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrlParts<'a> {
    pub scheme: &'a str,
    /// `user[:password]`: a secret.
    pub login: Option<&'a str>,
    /// `host[:port]`.
    pub host: &'a str,
    /// The path, query and fragment, from their `/`, `?` or `#`: any may hold a key.
    pub tail: &'a str,
}

/// `s` taken apart; `None` for a text that isn't an address (no `://`). A password typed
/// with a `/`, `?` or `#` in it (not percent-encoded) is still read as part of the login.
pub fn url_parts(s: &str) -> Option<UrlParts<'_>> {
    let (scheme, rest) = s.split_once("://")?;
    let (authority, tail) = rest.split_at(authority_end(rest));
    let (login, host) = match authority.rsplit_once('@') {
        Some((login, host)) => (Some(login), host),
        None => (None, authority),
    };
    Some(UrlParts {
        scheme,
        login,
        host,
        tail,
    })
}

/// Where the `[login@]host[:port]` of `rest` (what follows `://`) ends.
fn authority_end(rest: &str) -> usize {
    // Whether what stands after any login is `host` or `host:port`, and not the start of
    // `user:password`.
    let is_host = |h: &str| {
        let h = h.rsplit_once('@').map_or(h, |(_, host)| host);
        h.starts_with('[')
            || h.matches(':').count() != 1
            || h.rsplit_once(':')
                .is_some_and(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
    };
    let after_host = |at: usize| {
        rest[at..]
            .find(['/', '?', '#'])
            .map_or(rest.len(), |end| at + end)
    };
    let plain = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let slash = rest.find('/').unwrap_or(rest.len());
    match rest[..slash].rfind('@') {
        Some(at) if at < plain => after_host(at),
        // A `?` or `#` before the `@`: a query or fragment straight after the host when the
        // `@` stands in a value (`?passphrase=a@b`), else part of the password.
        Some(at) if is_host(&rest[..plain]) && rest[plain..at].contains('=') => plain,
        Some(at) => after_host(at),
        None if is_host(&rest[..plain]) => plain,
        // `user:pa/ss@host`: the login runs to the `@`.
        None => {
            let query = rest.find('?').unwrap_or(rest.len());
            rest[..query].rfind('@').map_or(plain, after_host)
        }
    }
}

/// `scheme://host[:port]/…` of an address, for a log, an error or a status others see: no
/// user, password, path or query (a key is in any of them: `rtmp://…/live2/KEY`,
/// `https://…?key=KEY`). The one way to name an address there. A text that isn't an address
/// (no `://`) is given back as it is.
pub fn url_host_only(s: &str) -> String {
    let Some(p) = url_parts(s) else {
        return s.to_owned();
    };
    let more = p.login.is_some() || !p.tail.is_empty();
    let scheme: String = p.scheme.chars().take(16).collect();
    let host: String = p.host.chars().take(200).collect();
    format!("{scheme}://{host}{}", if more { "/…" } else { "" })
}

/// What [`url_masked`] hides, and how.
#[derive(Debug, Clone, Copy)]
pub struct UrlMask<'a> {
    /// Written in place of a secret.
    pub mark: &'a str,
    /// The login's user name stays (`user:MARK@`); else the whole login goes (`MARK@`). A
    /// login with no `:` goes whole either way: it may be a token.
    pub keep_user: bool,
    /// The query keys whose values are hidden, in any case; `None`: the whole query is.
    pub query_keys: Option<&'a [&'a str]>,
}

/// An address without its login, its secrets in the query and, for RTMP (any scheme that
/// begins `rtmp`), its stream key (the last part of its path, a path of one part too), the
/// rest as it was: for showing which camera or ingest
/// it is. A text that isn't an address has its query treated the same way.
pub fn url_masked(url: &str, mask: &UrlMask<'_>) -> String {
    let mark = mask.mark;
    let mut out = String::with_capacity(url.len());
    let mut rest = url;
    let mut rtmp = false;
    if let Some(p) = url_parts(url) {
        out.push_str(p.scheme);
        out.push_str("://");
        if let Some(login) = p.login {
            if mask.keep_user
                && let Some((user, _)) = login.split_once(':')
            {
                out.push_str(user);
                out.push(':');
            }
            out.push_str(mark);
            out.push('@');
        }
        out.push_str(p.host);
        rest = p.tail;
        rtmp = p
            .scheme
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case("rtmp"));
    }
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(slash) if rtmp && trimmed.starts_with('/') => {
            out.push_str(&path[..=slash]);
            out.push_str(mark);
            out.push_str(&path[trimmed.len()..]);
        }
        _ => out.push_str(path),
    }
    let Some(query) = query else {
        return out;
    };
    out.push('?');
    let Some(keys) = mask.query_keys else {
        out.push_str(mark);
        return out;
    };
    for (i, pair) in query.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((k, _)) if keys.iter().any(|s| k.eq_ignore_ascii_case(s)) => {
                out.push_str(k);
                out.push('=');
                out.push_str(mark);
            }
            _ => out.push_str(pair),
        }
    }
    out
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 (RFC 4648 §4, with padding).
pub fn base64(b: impl AsRef<[u8]>) -> String {
    let b = b.as_ref();
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= c.len() {
                s.push(B64[(n >> (18 - 6 * k)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// Each byte's base64 value, 64 for none.
const B64_VAL: [u8; 256] = {
    let mut t = [64u8; 256];
    let mut i = 0;
    while i < 64 {
        t[B64[i] as usize] = i as u8;
        i += 1;
    }
    t
};

/// Base64 (RFC 4648 §4, padded; white space anywhere ignored) as bytes.
pub fn unbase64(s: impl AsRef<[u8]>) -> Option<Vec<u8>> {
    let s: Vec<u8> = s
        .as_ref()
        .iter()
        .copied()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| Some(B64_VAL[c as usize]).filter(|v| *v < 64).map(u32::from);
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for (i, q) in s.chunks(4).enumerate() {
        let last = i == s.len() / 4 - 1;
        let pad = q.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for &c in &q[..4 - pad] {
            n = n << 6 | val(c)?;
        }
        n <<= 6 * pad as u32;
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..3 - pad]);
    }
    Some(out)
}

/// [`unbase64`] as a `Result`, in place of a decoder's (`.map_err`, `.ok()`).
pub fn unbase64_r(s: impl AsRef<[u8]>) -> Result<Vec<u8>, InvalidBase64> {
    unbase64(s).ok_or(InvalidBase64)
}

/// Not base64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidBase64;

impl std::fmt::Display for InvalidBase64 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not base64")
    }
}

impl std::error::Error for InvalidBase64 {}

/// `%XX` escapes decoded (and, with `plus_space`, `+` as a space, as in a form or a query
/// string): `None` for a bad escape (not two hex digits: `%+5`, `%4`) or bytes that
/// aren't UTF-8.
pub fn percent_decode(s: &str, plus_space: bool) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = |c: u8| (c as char).to_digit(16);
                let hi = hex(*b.get(i + 1)?)?;
                let lo = hex(*b.get(i + 2)?)?;
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            b'+' if plus_space => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// `s` for an address: letters, digits, `-_.~` and the characters of `keep` as they are,
/// every other byte as `%XX` (capitals).
pub fn percent_encode(s: &str, keep: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || keep.as_bytes().contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// A failure's text keeps the file's name and why, never the folders it is in.
    #[test]
    fn paths_are_cut_to_the_files_name() {
        let cut = super::without_paths;
        assert_eq!(
            cut("opening /srv/My Library/Sunday/Broken.mp3: Invalid data"),
            "opening Broken.mp3: Invalid data"
        );
        assert_eq!(
            cut("/models/ggml.bin: not the model"),
            "ggml.bin: not the model"
        );
        assert_eq!(cut("opening C:\\Media\\a b.mp3: no"), "opening a b.mp3: no");
        assert_eq!(cut("\\\\nas\\share\\x.wav: gone"), "x.wav: gone");
        assert_eq!(cut("in (\"/var/lib/idn\")"), "in (\"idn\")");
        assert_eq!(
            cut("the folder /mnt/takes/: away"),
            "the folder takes: away"
        );
        for same in [
            "and / or",
            "1/2 done",
            "Sunday/talk.wav: no",
            "language: en",
        ] {
            assert_eq!(cut(same), same);
        }
    }

    #[test]
    fn a_key_nobody_knows_is_named() {
        use super::unknown_key;
        let v = serde_json::json!({"a": 1, "b": null, "colr": "x"});
        assert_eq!(unknown_key(&v, &["a", "colour"]), Some("colr"));
        assert_eq!(unknown_key(&v, &["a", "colr"]), None);
        assert_eq!(unknown_key(&serde_json::json!([1]), &[]), None);
    }

    #[test]
    fn percent_encoding() {
        use super::{percent_decode, percent_encode};
        assert_eq!(percent_encode("aZ0-_.~", ""), "aZ0-_.~");
        assert_eq!(percent_encode("a b/c+d:é", ""), "a%20b%2Fc%2Bd%3A%C3%A9");
        assert_eq!(percent_encode("a/b:c", "/:"), "a/b:c");
        let s = "50% é/?&=";
        assert_eq!(percent_decode(&percent_encode(s, ""), true).unwrap(), s);
    }

    /// An address is named by its scheme and host: nothing that may hold a key is left.
    #[test]
    fn an_address_keeps_only_its_host() {
        use super::url_host_only;
        assert_eq!(url_host_only("http://host"), "http://host");
        for (from, to) in [
            ("https://a.example/f.csv?key=KEY", "https://a.example/…"),
            ("https://a.example?key=KEY", "https://a.example/…"),
            ("http://user:KEY@a.example:81/x", "http://a.example:81/…"),
            ("http://user:KEY@a.example", "http://a.example/…"),
            ("rtmp://a.example/live2/KEY", "rtmp://a.example/…"),
            ("https://a.example#KEY", "https://a.example/…"),
        ] {
            assert_eq!(url_host_only(from), to);
        }
        assert_eq!(url_host_only("/srv/scores.csv"), "/srv/scores.csv");
    }

    /// The login, the query's secrets and an RTMP key, hidden as each mask says.
    #[test]
    fn an_address_masked() {
        use super::{UrlMask, url_masked};
        let all = UrlMask {
            mark: "•••",
            keep_user: false,
            query_keys: None,
        };
        let named = UrlMask {
            mark: "***",
            keep_user: true,
            query_keys: Some(&["passphrase", "password", "token"]),
        };
        for (from, a, n) in [
            (
                "rtmp://h/live2/abcd",
                "rtmp://h/live2/•••",
                "rtmp://h/live2/***",
            ),
            (
                "RTMPS://h:443/rtmp/FB-1/?s=1",
                "RTMPS://h:443/rtmp/•••/?•••",
                "RTMPS://h:443/rtmp/***/?s=1",
            ),
            ("rtmp://h/KEY", "rtmp://h/•••", "rtmp://h/***"),
            ("rtmp://h/", "rtmp://h/", "rtmp://h/"),
            (
                "rtmp://user:pw@h/app/key",
                "rtmp://•••@h/app/•••",
                "rtmp://user:***@h/app/***",
            ),
            (
                "rtsp://admin:p?w#@cam:554/s1",
                "rtsp://•••@cam:554/s1",
                "rtsp://admin:***@cam:554/s1",
            ),
            (
                "srt://h:9000?passphrase=ab@cd&mode=caller",
                "srt://h:9000?•••",
                "srt://h:9000?passphrase=***&mode=caller",
            ),
            (
                "srt://user:pw@h:9000?streamid=a",
                "srt://•••@h:9000?•••",
                "srt://user:***@h:9000?streamid=a",
            ),
            (
                "udp://@239.0.0.1:1234",
                "udp://•••@239.0.0.1:1234",
                "udp://***@239.0.0.1:1234",
            ),
            (
                "https://TOKEN@h/live",
                "https://•••@h/live",
                "https://***@h/live",
            ),
            (
                "rtsp://[::1]:554/a?Token=t",
                "rtsp://[::1]:554/a?•••",
                "rtsp://[::1]:554/a?Token=***",
            ),
            ("/tmp/service.mp4", "/tmp/service.mp4", "/tmp/service.mp4"),
        ] {
            assert_eq!(url_masked(from, &all), a, "{from}");
            assert_eq!(url_masked(from, &named), n, "{from}");
        }
    }

    #[test]
    fn a_password_with_marks_stays_out_of_the_host_form() {
        use super::url_host_only;
        for from in [
            "rtsp://admin:pa?ss@cam/s",
            "rtsp://admin:pa/ss@cam/s",
            "rtsp://admin:pa#ss@cam/s",
        ] {
            assert_eq!(url_host_only(from), "rtsp://cam/…", "{from}");
        }
    }

    #[test]
    fn percent_decoding() {
        use super::percent_decode;
        assert_eq!(percent_decode("a%20b+c", true).as_deref(), Some("a b c"));
        assert_eq!(percent_decode("a%20b+c", false).as_deref(), Some("a b+c"));
        assert_eq!(percent_decode("%C3%A9", false).as_deref(), Some("é"));
        assert_eq!(percent_decode("%+5", false), None);
        assert_eq!(percent_decode("%4", false), None);
        assert_eq!(percent_decode("%zz", false), None);
        assert_eq!(percent_decode("%FF", false), None);
    }

    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1280x720"), Some((1280, 720)));
        assert_eq!(parse_size(" 3840 X 2160 "), Some((3840, 2160)));
        for bad in [
            "", "1280", "0x720", "1280x0", "x720", "-1x2", "20000x10", "12a0x720",
        ] {
            assert_eq!(parse_size(bad), None, "{bad}");
        }
    }

    #[test]
    fn on_off_one_word_list() {
        for (v, want) in [
            ("on", Some(true)),
            ("TRUE", Some(true)),
            (" yes ", Some(true)),
            ("1", Some(true)),
            ("Off", Some(false)),
            ("false", Some(false)),
            ("NO", Some(false)),
            ("0", Some(false)),
            ("", None),
            ("  ", None),
            ("2", None),
            ("enabled", None),
            ("o n", None),
        ] {
            assert_eq!(parse_on_off(v), want, "{v:?}");
        }
        assert_eq!(on_off_setting("data.on", ""), Ok(false));
        assert_eq!(on_off_setting("data.on", "Yes"), Ok(true));
        assert_eq!(on_off_setting("data.on", "0"), Ok(false));
        let e = on_off_setting("data.on", "maybe").unwrap_err();
        assert!(e.starts_with("data.on \"maybe\""), "{e}");
    }

    /// RFC 4648 §10's vectors.
    #[test]
    fn base64_rfc_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o);
            assert_eq!(unbase64(o.as_bytes()).unwrap(), i.as_bytes());
        }
        assert!(unbase64(b"Zg=").is_none());
        assert!(unbase64(b"Zg==Zg==").is_none());
        assert_eq!(unbase64(b"Zm9v\nYmFy").unwrap(), b"foobar");
    }
}
