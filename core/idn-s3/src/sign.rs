//! Request signing (AWS Signature Version 4, as every S3-compatible store takes it): the
//! payload's SHA-256 in `x-amz-content-sha256`, no other checksum (some stores refuse the
//! newer ones).

use ring::{digest, hmac};

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, data).as_ref())
}

/// The SHA-256, in hex, of the next `size` bytes `r` gives (fewer when it ends before),
/// read a piece at a time; `go_on` is asked before each, its error ending the read.
pub(crate) fn sha256_of(
    r: &mut dyn std::io::Read,
    size: u64,
    go_on: &mut dyn FnMut() -> std::io::Result<()>,
) -> std::io::Result<String> {
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut buf = vec![0u8; 256 << 10];
    let mut left = size;
    while left > 0 {
        go_on()?;
        let most = left.min(buf.len() as u64) as usize;
        let n = match r.read(&mut buf[..most]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hash.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hex(hash.finish().as_ref()))
}

fn mac(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data)
        .as_ref()
        .to_vec()
}

/// `s` with every byte but the unreserved ones (`A–Z a–z 0–9 - _ . ~`) as `%XX`; a `/`
/// is kept when `keep_slash` (a path).
pub(crate) fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A query as it is sent and signed: pairs encoded, sorted by name then value.
pub(crate) fn query(pairs: &[(&str, &str)]) -> String {
    let mut q: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (encode(k, false), encode(v, false)))
        .collect();
    q.sort();
    q.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Seconds since 1970 as (`YYYYMMDD`, `YYYYMMDDTHHMMSSZ`), UTC.
pub(crate) fn stamps(unix: u64) -> (String, String) {
    let (days, rem) = (unix / 86_400, unix % 86_400);
    // (Days to a civil date: the proleptic Gregorian calendar, eras of 400 years.)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let date = format!("{y:04}{m:02}{d:02}");
    let time = format!(
        "{date}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    );
    (date, time)
}

/// What a request is signed with.
pub(crate) struct Signer<'a> {
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub region: &'a str,
}

/// The canonical request that is signed, and the names of the signed headers (`a;b;c`):
/// `path` and `query` as sent (already encoded, and not encoded again), `headers` every
/// header to sign, `payload_hash` the body's SHA-256 in hex.
pub(crate) fn canonical(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(&str, &str)],
    payload_hash: &str,
) -> (String, String) {
    let mut hs: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.to_ascii_lowercase(),
                v.split_whitespace().collect::<Vec<_>>().join(" "),
            )
        })
        .collect();
    hs.sort();
    let canonical_headers: String = hs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed = hs
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let request =
        format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed}\n{payload_hash}");
    (request, signed)
}

impl Signer<'_> {
    /// The `Authorization` header's value for a request: `path` and `query` as sent
    /// (already encoded), `headers` every header to sign (names in lower case; `host`,
    /// `x-amz-content-sha256` and `x-amz-date` among them), `payload_hash` the body's
    /// SHA-256 in hex, `unix` the time `x-amz-date` says.
    pub fn authorization(
        &self,
        method: &str,
        path: &str,
        query: &str,
        headers: &[(&str, &str)],
        payload_hash: &str,
        unix: u64,
    ) -> String {
        let (date, time) = stamps(unix);
        let (request, signed) = canonical(method, path, query, headers, payload_hash);
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
            sha256_hex(request.as_bytes())
        );
        let k = mac(
            format!("AWS4{}", self.secret_key).as_bytes(),
            date.as_bytes(),
        );
        let k = mac(&k, self.region.as_bytes());
        let k = mac(&k, b"s3");
        let k = mac(&k, b"aws4_request");
        let signature = hex(&mac(&k, to_sign.as_bytes()));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
            self.access_key
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The empty payload's hash.
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn dates_are_utc() {
        assert_eq!(
            stamps(1_369_353_600),
            ("20130524".into(), "20130524T000000Z".into())
        );
        assert_eq!(stamps(0).1, "19700101T000000Z");
        assert_eq!(stamps(951_782_399).1, "20000228T235959Z");
        assert_eq!(stamps(951_868_800).1, "20000301T000000Z");
        assert_eq!(stamps(1_797_811_200).0, "20261221");
    }

    #[test]
    fn names_are_encoded_as_the_stores_expect() {
        assert_eq!(encode("a b/c+d~é", true), "a%20b/c%2Bd~%C3%A9");
        assert_eq!(encode("a/b", false), "a%2Fb");
        assert_eq!(query(&[("uploads", ""), ("a", "1 2")]), "a=1%202&uploads=");
    }

    /// The published example of a signed object read (a range of `test.txt`).
    #[test]
    fn a_get_is_signed_as_the_published_example() {
        assert_eq!(sha256_hex(b""), EMPTY);
        let s = Signer {
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
        };
        let auth = s.authorization(
            "GET",
            "/test.txt",
            "",
            &[
                ("host", "examplebucket.s3.amazonaws.com"),
                ("range", "bytes=0-9"),
                ("x-amz-content-sha256", EMPTY),
                ("x-amz-date", "20130524T000000Z"),
            ],
            EMPTY,
            1_369_353_600,
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }
}
