//! Preview copies of video items (idn-extensions.md §E.12.11.1): a small H.264 + AAC MP4
//! of each library video that isn't small already, made on the library's machine for
//! scrubbing and previewing in a program's library view (the item itself is what plays in
//! a show): by IDN Data for the IDN Node's library, by the library itself for one a
//! program serves ([`crate::server::LibraryServer::make_previews`]), both with [`make`].
//! Here: where a copy is kept, the library's settings for them, the rule for an item that
//! needs none, the state the catalog tells, and the answer with byte ranges that serves a
//! copy (and the play links of the IDN Node and of a library a program serves itself,
//! [`crate::links`]).

pub mod make;

use idn_web::Response;
use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

/// The folder in [`crate::META_DIR`] that holds the copies.
pub const DIR: &str = "proxies";
/// The most one answer of [`file_answer`] to a range carries (players ask for the rest),
/// and the piece a whole file is sent in.
pub const CHUNK: u64 = 8 << 20;
/// A copy's most lines: the bounds of the setting.
pub const HEIGHTS: RangeInclusive<u32> = 144..=1080;
/// A copy's picture bit rate in kbit/s: the bounds of the setting.
pub const KBPS: RangeInclusive<u32> = 200..=8000;
/// A copy's sound: stereo AAC at this many kbit/s.
pub const SOUND_KBPS: u32 = 128;

/// Where item `id`'s preview copy is kept: `.library/proxies/HASH.mp4`, by its lasting id
/// as its thumbnail is ([`crate::thumb_file`]), so it goes with the item when moved.
pub fn proxy_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(crate::META_DIR)
        .join(DIR)
        .join(format!("{}.mp4", crate::id_hash(id)))
}

/// The library's settings for preview copies: kept in its index beside `trash_days`,
/// changed with `idn.library.settings {"previews"}` (the site's administrators).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Previews {
    /// Copies made (off: none new; those made stay until their item goes or changes).
    pub on: bool,
    /// A copy's most lines (the aspect kept; never scaled up).
    pub height: u32,
    /// A copy's picture bit rate, kbit/s.
    pub kbps: u32,
}

impl Default for Previews {
    fn default() -> Previews {
        Previews {
            on: true,
            height: 540,
            kbps: 1500,
        }
    }
}

impl Previews {
    /// As the library tells them: `{"on", "height", "kbps"}`.
    pub fn to_json(&self) -> Value {
        json!({"on": self.on, "height": self.height, "kbps": self.kbps})
    }

    /// These settings with those `v` gives changed (`{"on"?, "height"?, "kbps"?}`; `null`
    /// changes none), checked: the height 144–1080 (an odd one made even, down), the bit
    /// rate 200–8000 kbit/s.
    pub fn with(&self, v: &Value) -> Result<Previews, String> {
        let mut p = *self;
        if v.is_null() {
            return Ok(p);
        }
        if !v.is_object() {
            return Err(r#"previews: {"on"?, "height"?, "kbps"?}"#.into());
        }
        if !v["on"].is_null() {
            p.on = v["on"].as_bool().ok_or("previews on: true or false")?;
        }
        let within = |k: &str, r: &RangeInclusive<u32>| -> Result<Option<u32>, String> {
            if v[k].is_null() {
                return Ok(None);
            }
            v[k].as_u64()
                .filter(|x| (*r.start() as u64..=*r.end() as u64).contains(x))
                .map(|x| Some(x as u32))
                .ok_or_else(|| format!("previews {k}: {} to {}", r.start(), r.end()))
        };
        if let Some(h) = within("height", &HEIGHTS)? {
            p.height = h & !1;
        }
        if let Some(k) = within("kbps", &KBPS)? {
            p.kbps = k;
        }
        Ok(p)
    }

    /// A copy's whole bit rate, picture and sound, bit/s.
    fn bps(&self) -> f64 {
        f64::from(self.kbps + SOUND_KBPS) * 1000.0
    }

    /// About how many bytes a copy of `duration` seconds takes.
    pub fn estimate(&self, duration: f64) -> u64 {
        (self.bps() / 8.0 * duration.max(0.0)) as u64
    }

    /// Whether a video of `height` lines, `size` bytes and `duration` seconds is its own
    /// preview: no higher than a copy and at most about twice a copy's bit rate.
    pub fn small_enough(&self, height: u32, size: u64, duration: f64) -> bool {
        let bps = size as f64 * 8.0 / duration.max(0.001);
        height <= self.height && bps <= 2.0 * self.bps()
    }
}

/// An item's preview copy as the catalog tells it (`proxy`; `null`: none, not a video or
/// not looked at yet).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Proxy {
    /// `ready`, `making`, `failed`, or `none` (not needed: the item is small enough to be
    /// its own preview).
    pub state: String,
    /// Ready: its bytes. Making: the bytes made so far, when known ([`making_size`]).
    pub size: Option<u64>,
    /// Ready: its lines.
    pub height: Option<u32>,
    /// Failed: why (its code, for a missing FFmpeg program:
    /// [`idn_common::ffmpeg::code_of`]).
    pub error: Option<String>,
}

impl Proxy {
    /// As the catalog sends it: `{"state", "size"?, "height"?, "error"?, "code"?}`
    /// (`code`: a missing FFmpeg program, [`idn_common::ffmpeg::NOT_FOUND`]).
    pub fn to_json(&self) -> Value {
        let mut v = json!({ "state": self.state });
        if let Some(s) = self.size {
            v["size"] = json!(s);
        }
        if let Some(h) = self.height {
            v["height"] = json!(h);
        }
        if let Some(e) = &self.error {
            v["error"] = json!(e);
        }
        idn_common::ffmpeg::with_code(v)
    }

    /// From the catalog's `proxy`, or from IDN Data's facts (their own fields left out);
    /// `None` when it isn't one.
    pub fn from_json(v: &Value) -> Option<Proxy> {
        Some(Proxy {
            state: v["state"].as_str()?.to_owned(),
            size: v["size"].as_u64(),
            height: v["height"].as_u64().map(|h| h as u32),
            error: v["error"].as_str().map(str::to_owned),
        })
    }
}

/// The bytes made so far of a copy being made in the library at `dir`, by its state `v`
/// as the maker writes it (`{"state": "making", "part"}`, [`make`]): its part file's
/// size. `None` for any other state, or a part file not there (yet, or no longer).
pub fn making_size(dir: &Path, v: &Value) -> Option<u64> {
    if v["state"] != "making" {
        return None;
    }
    let part = v["part"].as_str()?;
    // (A plain name in the copies' folder, nothing else.)
    if part.contains(['/', '\\', ':']) || part.starts_with('.') || !part.ends_with(".part") {
        return None;
    }
    std::fs::metadata(dir.join(crate::META_DIR).join(DIR).join(part))
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

/// A `Range: bytes=A-B` / `bytes=A-` / `bytes=-N` of a file of `size` bytes, as (first,
/// last); `None` when it isn't one that fits.
pub fn byte_range(v: &str, size: u64) -> Option<(u64, u64)> {
    let r = v.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = r.split_once('-')?;
    if size == 0 {
        return None;
    }
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            (size.saturating_sub(n), size - 1)
        }
        (a, "") => (a.parse().ok()?, size - 1),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.min(size - 1)),
    };
    (start <= end && start < size).then_some((start, end))
}

/// The answer to a `GET` or `HEAD` of the file at `path` (`range`: the request's `Range`
/// header). A range asked for: `206` with at most `chunk` bytes of it (a player asks for
/// the rest). None asked for: `200` with the whole file, sent `chunk` bytes at a time (a
/// download). `416` for a range past the end, `404` when the file is gone.
pub fn file_answer(
    method: &str,
    range: Option<&str>,
    path: &Path,
    ctype: &'static str,
    chunk: u64,
) -> Response {
    let Ok(f) = std::fs::File::open(path) else {
        return Response::json_err("404 Not Found", "no such file");
    };
    let size = f.metadata().map_or(0, |m| m.len());
    range_answer(method, range, size, ctype, chunk, move |start, len| {
        let mut f = &f;
        let mut body = vec![0u8; usize::try_from(len).unwrap_or(0)];
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut body)?;
        Ok(body)
    })
    .unwrap_or_else(|_| Response::json_err("500 Internal Server Error", "read"))
}

/// [`file_answer`] for any bytes of `size` that `read` gives (`read(start, len)`: exactly
/// `len` bytes from `start`, or fewer when the source has fewer there, ending the answer
/// there): an item kept in the library's bucket ([`crate::archive`]). The error of the
/// answer's first `read` is given back for the caller to answer; a whole body's later
/// ones end the connection short of the length said.
pub fn range_answer(
    method: &str,
    range: Option<&str>,
    size: u64,
    ctype: &'static str,
    chunk: u64,
    mut read: impl FnMut(u64, u64) -> std::io::Result<Vec<u8>> + Send + 'static,
) -> std::io::Result<Response> {
    let chunk = chunk.max(1);
    let (start, end) = match range.and_then(|v| byte_range(v, size)) {
        Some(x) => x,
        None if range.is_some() => {
            return Ok(Response::new("416 Range Not Satisfiable", "text/plain", "")
                .with("Content-Range", &format!("bytes */{size}")));
        }
        None => (0, size.saturating_sub(1)),
    };
    let end = end.min(start + chunk - 1);
    // A HEAD: the whole file's length (no range: 200), or the range's, without the bytes.
    if method == "HEAD" {
        let (status, length) = match range {
            None => ("200 OK", size),
            Some(_) => (
                "206 Partial Content",
                (end + 1).saturating_sub(start).min(size),
            ),
        };
        let mut r = Response::new(status, ctype, "").with("Accept-Ranges", "bytes");
        if range.is_some() {
            r = r.with("Content-Range", &format!("bytes {start}-{end}/{size}"));
        }
        r.length = Some(length);
        return Ok(r);
    }
    let body = if size == 0 {
        Vec::new()
    } else {
        read(start, end - start + 1)?
    };
    if size > 0 && body.is_empty() {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    // None asked for: the whole of it, the rest read as the pieces before go out.
    if range.is_none() {
        let mut at = body.len() as u64;
        let r = Response::new("200 OK", ctype, body).with("Accept-Ranges", "bytes");
        if at >= size {
            return Ok(r);
        }
        return Ok(r.then(size, move || {
            let piece = read(at, chunk.min(size.saturating_sub(at)))?;
            at += piece.len() as u64;
            Ok(piece)
        }));
    }
    // (A source that gave fewer bytes: the answer says the range it carries.)
    let end = if size == 0 {
        end
    } else {
        start + body.len() as u64 - 1
    };
    Ok(Response::new("206 Partial Content", ctype, body)
        .with("Accept-Ranges", "bytes")
        .with("Content-Range", &format!("bytes {start}-{end}/{size}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy is kept by the item's lasting id, as its thumbnail is (the same name), in a
    /// folder of its own.
    #[test]
    fn a_copy_is_kept_beside_the_thumbnail_by_id() {
        let dir = Path::new("/lib");
        let p = proxy_file(dir, "0123456789abcdef");
        let t = crate::thumb_file(dir, "0123456789abcdef");
        assert_eq!(p.file_stem(), t.file_stem());
        assert_eq!(p.extension().unwrap(), "mp4");
        assert_eq!(
            p.parent().unwrap(),
            dir.join(crate::META_DIR).join("proxies")
        );
        assert_ne!(p, proxy_file(dir, "fedcba9876543210"));
    }

    /// The settings: defaults, changed in part, the bounds, an odd height made even.
    #[test]
    fn preview_settings_are_checked() {
        let d = Previews::default();
        assert_eq!((d.on, d.height, d.kbps), (true, 540, 1500));
        assert_eq!(d.with(&Value::Null).unwrap(), d);
        assert_eq!(Previews::default().with(&d.to_json()).unwrap(), d);
        let p = d.with(&json!({"height": 721})).unwrap();
        assert_eq!((p.on, p.height, p.kbps), (true, 720, 1500));
        let p = d.with(&json!({"on": false, "kbps": 800})).unwrap();
        assert_eq!((p.on, p.height, p.kbps), (false, 540, 800));
        for bad in [
            json!({"height": 100}),
            json!({"height": 2160}),
            json!({"kbps": 50}),
            json!({"kbps": 9000}),
            json!({"kbps": -1}),
            json!({"on": "yes"}),
            json!(540),
        ] {
            assert!(d.with(&bad).is_err(), "{bad}");
        }
    }

    /// An item no higher than a copy and at most about twice its bit rate is its own
    /// preview; a higher one, or a heavier one, isn't.
    #[test]
    fn small_items_need_no_copy() {
        let p = Previews::default();
        // 10 s at 2 Mbit/s, 480 lines: small.
        assert!(p.small_enough(480, 2_500_000, 10.0));
        // As high as a copy, up to about twice its 1628 kbit/s.
        assert!(p.small_enough(540, 4_000_000, 10.0));
        assert!(!p.small_enough(540, 4_200_000, 10.0));
        // Higher: a copy, however light.
        assert!(!p.small_enough(720, 1_000_000, 10.0));
        assert!(!p.small_enough(1080, 2_500_000, 10.0));
        // About the size of a copy: 1628 kbit/s for 60 s.
        assert_eq!(p.estimate(60.0), 12_210_000);
    }

    /// The catalog's `proxy` as sent and read back; the facts' own fields left out.
    #[test]
    fn a_copys_state_goes_both_ways() {
        let ready = Proxy {
            state: "ready".into(),
            size: Some(1234),
            height: Some(540),
            error: None,
        };
        assert_eq!(
            ready.to_json(),
            json!({"state": "ready", "size": 1234, "height": 540})
        );
        assert_eq!(Proxy::from_json(&ready.to_json()).unwrap(), ready);
        let facts = json!({"state": "failed", "error": "no", "tries": 2, "retry_at": 9,
                           "made_for": [540, 1500]});
        let failed = Proxy::from_json(&facts).unwrap();
        assert_eq!(failed.to_json(), json!({"state": "failed", "error": "no"}));
        assert!(Proxy::from_json(&Value::Null).is_none());
        assert!(Proxy::from_json(&json!({"size": 1})).is_none());
    }

    /// A copy being made tells the bytes of its part file so far; not another state, a
    /// part file not there, or a name out of the copies' folder.
    #[test]
    fn a_copy_being_made_tells_its_bytes_so_far() {
        let dir = idn_common::testing::TempDir::new("proxy-making");
        let copies = dir.join(crate::META_DIR).join(DIR);
        std::fs::create_dir_all(&copies).unwrap();
        std::fs::write(copies.join("abc.42.part"), vec![0u8; 1234]).unwrap();
        std::fs::write(dir.join("x.part"), b"outside").unwrap();
        let making = |part: &str| json!({"state": "making", "made_for": [540, 1500], "part": part});
        assert_eq!(making_size(&dir, &making("abc.42.part")), Some(1234));
        assert_eq!(making_size(&dir, &making("abc.43.part")), None);
        assert_eq!(making_size(&dir, &making("../../x.part")), None);
        assert_eq!(making_size(&dir, &json!({"state": "making"})), None);
        let ready = json!({"state": "ready", "part": "abc.42.part"});
        assert_eq!(making_size(&dir, &ready), None);
    }

    /// Byte ranges: one asked for, from a place to the end, the last bytes; none asked
    /// for (the start, at most a chunk); past the end (416); a HEAD (no bytes); no file.
    #[test]
    fn ranges_are_answered() {
        let dir = idn_common::testing::TempDir::new("proxy-ranges");
        let f = dir.join("a.mp4");
        let bytes: Vec<u8> = (0..100u8).collect();
        std::fs::write(&f, &bytes).unwrap();
        let header = |r: &Response, k: &str| {
            r.headers
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        let r = file_answer("GET", Some("bytes=10-19"), &f, "video/mp4", CHUNK);
        assert_eq!(r.status, "206 Partial Content");
        assert_eq!(r.body, &bytes[10..20]);
        assert_eq!(header(&r, "Content-Range").unwrap(), "bytes 10-19/100");
        assert_eq!(header(&r, "Accept-Ranges").unwrap(), "bytes");
        assert_eq!(r.ctype, "video/mp4");
        let r = file_answer("GET", Some("bytes=90-"), &f, "video/mp4", CHUNK);
        assert_eq!(r.body, &bytes[90..]);
        let r = file_answer("GET", Some("bytes=-5"), &f, "video/mp4", CHUNK);
        assert_eq!(
            (r.body.as_slice(), header(&r, "Content-Range").unwrap()),
            (&bytes[95..], "bytes 95-99/100".to_owned())
        );
        // None asked for: the whole file, a chunk held at a time.
        let r = file_answer("GET", None, &f, "video/mp4", 30);
        assert_eq!((r.status, r.length), ("200 OK", Some(100)));
        assert_eq!(r.body, &bytes[..30]);
        assert!(r.more.is_some() && header(&r, "Content-Range").is_none());
        let r = file_answer("GET", None, &f, "video/mp4", CHUNK);
        assert_eq!((r.status, r.body.as_slice()), ("200 OK", &bytes[..]));
        assert!(r.more.is_none());
        let r = file_answer("GET", Some("bytes=50-99"), &f, "video/mp4", 30);
        assert_eq!(header(&r, "Content-Range").unwrap(), "bytes 50-79/100");
        // Past the end, or not a range.
        for bad in ["bytes=100-", "bytes=20-10", "pages=1-2"] {
            let r = file_answer("GET", Some(bad), &f, "video/mp4", CHUNK);
            assert_eq!(r.status, "416 Range Not Satisfiable", "{bad}");
            assert_eq!(header(&r, "Content-Range").unwrap(), "bytes */100");
        }
        // A HEAD: no bytes, the length a GET's would have; without a range, the whole
        // file's (200).
        let r = file_answer("HEAD", Some("bytes=0-"), &f, "video/mp4", CHUNK);
        assert!(r.body.is_empty());
        assert_eq!(r.status, "206 Partial Content");
        assert_eq!(r.length, Some(100));
        assert_eq!(header(&r, "Content-Range").unwrap(), "bytes 0-99/100");
        let r = file_answer("HEAD", None, &f, "video/mp4", 30);
        assert_eq!((r.status, r.length), ("200 OK", Some(100)));
        assert_eq!(header(&r, "Accept-Ranges").unwrap(), "bytes");
        assert!(r.body.is_empty() && header(&r, "Content-Range").is_none());
        let r = file_answer("GET", None, &dir.join("none.mp4"), "video/mp4", CHUNK);
        assert_eq!(r.status, "404 Not Found");
    }
}
