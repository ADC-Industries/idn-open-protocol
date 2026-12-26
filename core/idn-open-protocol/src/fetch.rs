//! The file fetch (idn-extensions.md §E.12.5) without its transport: the two messages, the
//! statuses, where a fetch goes on from, the check of the bytes, and which answers are the
//! holder's last word. The site channel ([`crate::channel`]) and the machine link
//! (idn-link.md §L.9.2) both run on it; each brings its own streams, waits and pace, and
//! its own rules for file names and ids.
//!
//! The fetcher sends an [`Ask`]; the holder finds the file and answers with
//! [`Ask::start`]'s status, the file [`Described`], and the bytes from there on. The
//! fetcher reads that with [`Ask::read_answer`], and passes the bytes through a [`Body`].
//! A fetch that fails is made again later from what is held, unless
//! [`is_final_answer`] says that the holder has spoken its last word.

use crate::hash::valid_sha256;
use crate::xml::{Element, parse_fragment};
use idn_common::code::{Code, Refusal};
use idn_common::err::invalid_data as bad;
use std::io;

/// A fetch's status: the file's description and its bytes from the offset asked.
pub const ST_OK: u8 = 0;
/// Not now, the payload says why: worth another try later.
pub const ST_ERROR: u8 = 1;
/// No such file.
pub const ST_UNKNOWN: u8 = 2;
/// Refused.
pub const ST_REFUSED: u8 = 3;
/// The file isn't the version asked for, or more is held than it has: the description is
/// the new version's and its bytes start at 0.
pub const ST_CHANGED: u8 = 4;

/// The first element of a payload.
fn element(payload: &[u8]) -> Option<Element> {
    parse_fragment(std::str::from_utf8(payload).ok()?)?
        .into_iter()
        .next()
}

/// What a fetcher asks: a file, from an offset on, of the version it holds that much of.
#[derive(Clone, PartialEq, Eq)]
pub struct Ask {
    /// The file's id at the holder.
    pub id: String,
    /// The bytes held already.
    pub offset: u64,
    /// The version they are of, or the one wanted (its SHA-256); none: whichever there is.
    pub version: Option<String>,
    /// The site token of the user the file is fetched for, where the holder keeps who
    /// fetched what (the site's media library); none: nobody named.
    pub token: Option<String>,
}

/// (Without the token: it is a secret.)
impl std::fmt::Debug for Ask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ask")
            .field("id", &self.id)
            .field("offset", &self.offset)
            .field("version", &self.version)
            .field("token", &self.token.as_ref().map(|_| "…"))
            .finish()
    }
}

impl Ask {
    /// The message: `<idn_fetch id=… offset=… version=… token=…/>`.
    pub fn to_xml(&self) -> String {
        let mut e = Element::new("idn_fetch")
            .with_attr("id", &self.id)
            .with_attr("offset", &self.offset.to_string());
        if let Some(v) = &self.version {
            e = e.with_attr("version", v);
        }
        if let Some(t) = &self.token {
            e = e.with_attr("token", t);
        }
        e.to_xml()
    }

    /// The message read; `None` when it isn't one.
    pub fn parse(payload: &[u8]) -> Option<Ask> {
        let e = element(payload).filter(|e| e.name == "idn_fetch")?;
        Some(Ask {
            id: e.attr("id")?.to_owned(),
            offset: match e.attr("offset") {
                Some(o) => o.parse().ok()?,
                None => 0,
            },
            version: e.attr("version").map(str::to_owned),
            token: e.attr("token").map(str::to_owned),
        })
    }

    /// Whether the version asked for, if any, is `version`.
    fn wants(&self, version: &str) -> bool {
        self.version
            .as_deref()
            .is_none_or(|v| v.eq_ignore_ascii_case(version))
    }

    /// The holder's answer for a file it has, `size` bytes of `version`: the status, and
    /// the offset its bytes start at. A version that no longer exists, or more held than
    /// the file has: from the start.
    pub fn start(&self, size: u64, version: &str) -> (u8, u64) {
        if self.wants(version) && self.offset <= size {
            (ST_OK, self.offset)
        } else {
            (ST_CHANGED, 0)
        }
    }

    /// The holder's answer read: the file, and the offset its bytes start at (0 unless what
    /// is held is gone on from).
    ///
    /// The error is a [`FinalAnswer`] for "no such file" and "refused"; `not_now` makes the
    /// one for [`ST_ERROR`], from its payload. [`Answer::Unusable`]: what is held is to be
    /// let go of, the bytes not read.
    pub fn read_answer(
        &self,
        status: u8,
        payload: &[u8],
        not_now: impl FnOnce(&[u8]) -> io::Error,
    ) -> io::Result<Answer> {
        match status {
            ST_OK | ST_CHANGED => {}
            ST_UNKNOWN => return Err(final_answer(io::ErrorKind::NotFound, "no such file")),
            ST_REFUSED => {
                let why = Refusal::read(payload, Code::NotAllowed);
                let text = if why.text.is_empty() {
                    "refused".to_owned()
                } else {
                    format!("refused: {why}")
                };
                return Err(final_answer(io::ErrorKind::PermissionDenied, text));
            }
            _ => return Err(not_now(payload)),
        }
        let file = Described::parse(payload).ok_or_else(|| bad("bad file description"))?;
        Ok(if status == ST_CHANGED {
            Answer::Bytes { file, from: 0 }
        } else if !self.wants(&file.version) {
            Answer::Unusable("the holder sent another version than asked")
        } else if self.offset > file.size {
            Answer::Unusable("more is held than the file has")
        } else {
            Answer::Bytes {
                file,
                from: self.offset,
            }
        })
    }
}

/// A holder's answer with a file ([`Ask::read_answer`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The file, its bytes from `from` on following.
    Bytes {
        /// The file.
        file: Described,
        /// Where its bytes start: what is held up to there is the file's, the rest (all of
        /// it, at 0) is not.
        from: u64,
    },
    /// The bytes that follow don't go with what is held (why).
    Unusable(&'static str),
}

/// A file as its holder describes it: `<idn_file …/>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Described {
    /// Its id at the holder, where the transport says it (the channel).
    pub id: Option<String>,
    /// Its name, as given: the transport checks or cleans it.
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// Its version: the SHA-256, 64 lower-case hex digits.
    pub version: String,
}

impl Described {
    /// The message's element. The attributes keep the order each transport has them in:
    /// with an id `id`, `name`, `size`, `version`; without, `size`, `version`, `name`.
    pub fn to_element(&self) -> Element {
        let size = self.size.to_string();
        let e = Element::new("idn_file");
        match &self.id {
            Some(id) => e
                .with_attr("id", id)
                .with_attr("name", &self.name)
                .with_attr("size", &size)
                .with_attr("version", &self.version),
            None => e
                .with_attr("size", &size)
                .with_attr("version", &self.version)
                .with_attr("name", &self.name),
        }
    }

    /// The message read; `None` when it isn't one, or its version is no SHA-256.
    pub fn parse(payload: &[u8]) -> Option<Described> {
        let e = element(payload).filter(|e| e.name == "idn_file")?;
        let version = e.attr("version")?.to_ascii_lowercase();
        if !valid_sha256(&version) {
            return None;
        }
        Some(Described {
            id: e.attr("id").map(str::to_owned),
            name: e.attr("name").unwrap_or("").to_owned(),
            size: e.attr("size")?.parse().ok()?,
            version,
        })
    }
}

/// A file's bytes as they come: counted against its size, and hashed.
pub struct Body {
    size: u64,
    version: String,
    have: u64,
    /// None when the bytes held from before weren't passed through: the whole file is then
    /// checked by whoever keeps it.
    hash: Option<ring::digest::Context>,
}

impl Body {
    /// The file from its start: all its bytes go through [`Body::take`], those held from
    /// before first.
    pub fn new(file: &Described) -> Body {
        Body {
            size: file.size,
            version: file.version.clone(),
            have: 0,
            hash: Some(ring::digest::Context::new(&ring::digest::SHA256)),
        }
    }

    /// The file after its first `from` bytes, held already and not checked here (nor is the
    /// file, unless `from` is 0).
    pub fn after(file: &Described, from: u64) -> Body {
        let mut b = Body::new(file);
        if from > 0 {
            (b.have, b.hash) = (from, None);
        }
        b
    }

    /// The bytes there are so far, from the file's start.
    pub fn have(&self) -> u64 {
        self.have
    }

    /// The bytes still to come.
    pub fn left(&self) -> u64 {
        self.size.saturating_sub(self.have)
    }

    /// The next bytes. More than the file has: an error, nothing counted.
    pub fn take(&mut self, bytes: &[u8]) -> io::Result<()> {
        let n = bytes.len() as u64;
        if n > self.left() {
            return Err(too_many());
        }
        if let Some(h) = &mut self.hash {
            h.update(bytes);
        }
        self.have += n;
        Ok(())
    }

    /// The end of the bytes: all there and the file's own, else an error (`UnexpectedEof`
    /// for too few, `InvalidData` for others than the file's).
    pub fn whole(self) -> io::Result<()> {
        if self.left() > 0 {
            return Err(cut_short());
        }
        if let Some(h) = self.hash
            && idn_common::hex::hex(h.finish().as_ref()) != self.version
        {
            return Err(bad("SHA-256 mismatch"));
        }
        Ok(())
    }
}

/// The error for bytes that ended before the file's last.
pub fn cut_short() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the transfer was cut short")
}

/// The error for bytes after the file's last.
pub fn too_many() -> io::Error {
    bad("more data than announced")
}

/// The holder's last word on a fetch (no such file, refused) or a file too large to take
/// here, carried in the fetch's error: only these may drop an offer for good. A failure
/// here (the disk, a folder's permissions) can have the same kind and is worth another
/// try (it was taken for the holder's refusal).
#[derive(Debug)]
pub struct FinalAnswer(String);

impl std::fmt::Display for FinalAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FinalAnswer {}

/// A fetch's error of `kind` carrying a [`FinalAnswer`].
pub fn final_answer(kind: io::ErrorKind, text: impl Into<String>) -> io::Error {
    io::Error::new(kind, FinalAnswer(text.into()))
}

/// Whether a fetch's error is a [`FinalAnswer`], not a failure worth another try.
pub fn is_final_answer(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|r| r.is::<FinalAnswer>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(offset: u64, version: Option<&str>) -> Ask {
        Ask {
            id: "f".into(),
            offset,
            version: version.map(str::to_owned),
            token: None,
        }
    }

    fn file(bytes: &[u8]) -> Described {
        Described {
            id: None,
            name: "x".into(),
            size: bytes.len() as u64,
            version: crate::hash::sha256_hex(bytes),
        }
    }

    fn not_now(b: &[u8]) -> io::Error {
        io::Error::other(String::from_utf8_lossy(b).into_owned())
    }

    #[test]
    fn an_ask_reads_back_and_anything_else_is_none() {
        for a in [ask(0, None), ask(7, Some("ab")), ask(7, Some(""))] {
            assert_eq!(Ask::parse(a.to_xml().as_bytes()), Some(a));
        }
        // For a user: the token goes with it, and never into a log.
        let a = Ask {
            token: Some("secret.token".into()),
            ..ask(7, None)
        };
        assert!(!format!("{a:?}").contains("secret"));
        assert_eq!(Ask::parse(a.to_xml().as_bytes()), Some(a));
        assert_eq!(
            Ask::parse(br#"<idn_fetch id="f"/>"#),
            Some(ask(0, None)),
            "no offset: from the start"
        );
        for no in [
            &b""[..],
            b"\xff",
            b"<idn_file id=\"f\"/>",
            b"<idn_fetch offset=\"0\"/>",
            b"<idn_fetch id=\"f\" offset=\"-1\"/>",
        ] {
            assert_eq!(Ask::parse(no), None, "{no:?}");
        }
    }

    /// Where a holder's bytes start, and the fetcher's reading of the same answer.
    #[test]
    fn a_fetch_goes_on_only_after_bytes_of_the_same_version() {
        let f = file(b"abcdef");
        let v = f.version.as_str();
        let upper = v.to_ascii_uppercase();
        for (a, want) in [
            (ask(0, None), (ST_OK, 0)),
            (ask(4, None), (ST_OK, 4)),
            (ask(4, Some(v)), (ST_OK, 4)),
            (ask(4, Some(&upper)), (ST_OK, 4)),
            (ask(6, Some(v)), (ST_OK, 6)),
            (ask(7, Some(v)), (ST_CHANGED, 0)),
            (ask(4, Some("other")), (ST_CHANGED, 0)),
            // (A version mark lost: bytes of nobody knows what.)
            (ask(4, Some("")), (ST_CHANGED, 0)),
        ] {
            assert_eq!(a.start(f.size, v), want, "{a:?}");
            let got = a
                .read_answer(want.0, f.to_element().to_xml().as_bytes(), not_now)
                .unwrap();
            let file = f.clone();
            assert_eq!(got, Answer::Bytes { file, from: want.1 }, "{a:?}");
        }
        // Said to go on where it can't.
        for a in [ask(7, Some(v)), ask(4, Some("other"))] {
            let got = a.read_answer(ST_OK, f.to_element().to_xml().as_bytes(), not_now);
            assert!(matches!(got, Ok(Answer::Unusable(_))), "{a:?}");
        }
    }

    #[test]
    fn only_not_there_and_refused_are_final() {
        let read = |status, body: &[u8]| {
            let e = ask(0, None).read_answer(status, body, not_now).unwrap_err();
            (e.kind(), is_final_answer(&e), e.to_string())
        };
        use io::ErrorKind as K;
        assert_eq!(
            read(ST_UNKNOWN, b""),
            (K::NotFound, true, "no such file".into())
        );
        assert_eq!(
            read(ST_REFUSED, b""),
            (K::PermissionDenied, true, "refused".into())
        );
        assert_eq!(
            read(ST_REFUSED, &Code::NotAllowed.why("not yours").wire()),
            (K::PermissionDenied, true, "refused: not yours".into())
        );
        assert_eq!(read(ST_ERROR, b"busy"), (K::Other, false, "busy".into()));
        assert_eq!(read(9, b"?"), (K::Other, false, "?".into()));
        assert!(!is_final_answer(&K::NotFound.into()));
        assert!(!is_final_answer(&io::Error::new(
            K::PermissionDenied,
            "disk"
        )));
    }

    #[test]
    fn a_body_is_whole_only_with_the_files_own_bytes() {
        let f = file(b"abcdef");
        let mut b = Body::new(&f);
        b.take(b"abc").unwrap();
        assert_eq!((b.have(), b.left()), (3, 3));
        assert_eq!(
            b.take(b"defg").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        b.take(b"def").unwrap();
        b.whole().unwrap();

        let mut b = Body::new(&f);
        b.take(b"abcdeX").unwrap();
        assert_eq!(b.whole().unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut b = Body::new(&f);
        b.take(b"ab").unwrap();
        assert_eq!(b.whole().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        // After what is held: counted, the check left to who keeps it.
        let mut b = Body::after(&f, 4);
        b.take(b"XX").unwrap();
        b.whole().unwrap();
        let mut b = Body::after(&f, 0);
        b.take(b"abcdeX").unwrap();
        assert!(b.whole().is_err(), "from 0: checked");
    }
}
