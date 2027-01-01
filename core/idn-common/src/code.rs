//! Why a program of the site refused something, as a word a program can go by
//! ([`Code`]): the closed list the Site Manager, the Node and their client libraries use,
//! beside the text a person reads. A program that meets a code it doesn't know shows the
//! text.
//!
//! [`Refusal`] is the one error with a code: made with [`Code::why`], or inside an
//! `io::Error` with [`Code::io`] ([`Code::io_as`] for one of another kind), whose code
//! [`code_of`] reads back. Between programs it is `{"error", "code"}` ([`Refusal::wire`],
//! [`Refusal::read`]). An answer known by its HTTP status alone has
//! [`Code::of_answer`]'s.
//!
//! Other things named `code` are no refusals: a join, link or pairing code, the answer to
//! a typed pairing code (`code="wrong"`), the states of a machine's own join
//! (`code_expired` there is a state), the health of a storage location, what ended a
//! desk's recording (`disk_full`, …), and what a program says when it refuses an inbox
//! item.

use std::fmt;
use std::io;

macro_rules! codes {
    ($($(#[$doc:meta])* $name:ident = $wire:literal,)*) => {
        /// Why something was refused (this module's docs). On the wire: [`Code::as_str`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[non_exhaustive]
        pub enum Code {
            $($(#[$doc])* $name,)*
        }

        impl Code {
            /// Every code there is.
            pub const ALL: &'static [Code] = &[$(Code::$name),*];

            /// The code as it is sent.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Code::$name => $wire,)*
                }
            }
        }
    };
}

codes! {
    /// No sign-in, no key, or a session, key or access token that isn't good (any more).
    NotSignedIn = "not_signed_in",
    /// The caller is known but may not do this.
    NotAllowed = "not_allowed",
    /// The program waits for approval on the Node, or is blocked there.
    NeedsApproval = "needs_approval",
    /// The machine is locked by its site: changed at the Site Manager.
    SiteLocked = "site_locked",
    /// No such request, code, user, machine, file, release or page.
    NotFound = "not_found",
    /// Something in the request is missing or wrong.
    BadRequest = "bad_request",
    /// The machine isn't online or connected, or runs no Node. From a Voice client: it isn't
    /// connected to Voice, or that link was lost before an answer.
    MachineOffline = "machine_offline",
    /// The machine answered, and said no.
    MachineRefused = "machine_refused",
    /// No answer in time.
    Timeout = "timeout",
    /// A join or link code, a PIN or a token's proof doesn't match.
    CodeWrong = "code_wrong",
    /// The join code or token was used already.
    CodeUsed = "code_used",
    /// The join code or token is past its time.
    CodeExpired = "code_expired",
    /// The join code or token was taken back, or the machine was removed or refused.
    CodeRevoked = "code_revoked",
    /// This Site Manager or Node runs no link.
    NoLink = "no_link",
    /// This machine is in no site.
    NoSite = "no_site",
    /// This machine is in a site already, so this can't be done.
    InSite = "in_site",
    /// The name, id, port or thing is taken or used by something.
    InUse = "in_use",
    /// Right request, but not in the state things are in now.
    Conflict = "conflict",
    /// The same work, or too much work, runs now: later.
    Busy = "busy",
    /// Too many tries, or too many of a thing.
    TooMany = "too_many",
    /// Over a size limit.
    TooLarge = "too_large",
    /// The store is full.
    NoRoom = "no_room",
    /// The program or part asked isn't started, is starting or is stopping.
    NotRunning = "not_running",
    /// The site's Site Manager doesn't answer the program that needs it for this (Voice as a
    /// program of its own: a sign-in with a password, a key or cookie it hasn't seen before,
    /// app data for the site's program). Tried again later.
    SiteAway = "site_away",
    /// The program this is asked of runs beside this one and doesn't answer now (Voice as a
    /// program of its own, asked through its Site Manager). Tried again later.
    NotReached = "not_reached",
    /// The site has switched this off: for all of it, for that channel, or for the caller.
    TurnedOff = "turned_off",
    /// This build, system or older machine can't do it.
    Unsupported = "unsupported",
    /// Something outside failed: a storage place, a service, a router, a database, a
    /// driver.
    OutsideFailed = "outside_failed",
    /// The file is in the archive: restored first.
    Archived = "archived",
    /// The item's file isn't on the library's machine: its bytes are only in the library's
    /// cloud storage.
    Cloud = "cloud",
    /// The library has no such item.
    NoSuchItem = "no_such_item",
    /// The item is pinned: its file stays on the library's machine.
    Pinned = "pinned",
    /// The storage place refuses the sign-in (a key replaced, an account signed out).
    SignInRefused = "sign_in_refused",
    /// The storage place is full.
    StoreFull = "store_full",
    /// The storage place doesn't answer.
    StoreUnreachable = "store_unreachable",
    /// The copy in the storage place isn't there.
    CopyMissing = "copy_missing",
    /// The copy in the storage place, or the file here, isn't what was sent.
    CopyDiffers = "copy_differs",
    /// Only the size of the copy in the storage place could be checked.
    CopyUnverified = "copy_unverified",
    /// Stopped by whoever asked, or by another.
    Cancelled = "cancelled",
    /// The storage place's rules refuse this read, write or delete.
    RefusedByStore = "refused_by_store",
    /// It failed for a reason with no code of its own: the text says it.
    Failed = "failed",
    /// FFmpeg is missing.
    FfmpegNotFound = "ffmpeg_not_found",
    /// There is no media worker, the program media files are read and made in, or what was
    /// given isn't one.
    NoMediaWorker = "no_media_worker",
    /// A fault of our own.
    Internal = "internal",
}

/// What the media library refuses a change with while its folder isn't there or can't be
/// read (its disk not mounted): [`Code::Busy`], said as text alone too.
pub const LIBRARY_AWAY: &str = "busy: the library's disk isn't there now, or can't be read: \
                                nothing is changed until it is back";
/// What the media library refuses a change to an item of an indexed folder with while that
/// folder is out of reach (its share not mounted, or not answering), with the folder and why
/// after it: [`Code::Busy`], said as text alone too. The rest of the library goes on.
pub const LIBRARY_FOLDER_AWAY: &str = "busy: the indexed folder can't be reached now: nothing \
                                       in it is changed until it is back";
/// What the media library refuses a change with while its index can't be written (a full
/// disk), with why after it: [`Code::Busy`], said as text alone too.
pub const LIBRARY_UNSAVED: &str = "busy: the library's index can't be written now";
/// What the media library refuses a caller of the `viewer` role with: [`Code::NotAllowed`],
/// said as text alone too.
pub const LIBRARY_VIEWER: &str = "not_allowed: a viewer changes nothing in the library";
/// What the media library refuses a request with whose site token isn't good (any more), or
/// that it can't check, with why after it: [`Code::NotSignedIn`], said as text alone too. The
/// program signs in again.
pub const LIBRARY_TOKEN: &str = "not_signed_in: the library doesn't take this site token";
/// What the media library refuses a hold with for an item whose file isn't on its machine:
/// [`Code::Cloud`], said as text alone too.
pub const LIBRARY_ITEM_AWAY: &str = "cloud: the item's file isn't on the library's machine, its \
                                     bytes are only in the library's cloud storage: bring it \
                                     back first";
/// What the media library refuses a hold with for an item whose file is about to change or to
/// go: [`Code::Busy`], said as text alone too.
pub const LIBRARY_ITEM_BUSY: &str = "busy: the item's new bytes are coming in: ask again once \
                                     they are";
/// What the media library refuses a hold with for an id it has no item for:
/// [`Code::NoSuchItem`], said as text alone too.
pub const LIBRARY_NO_ITEM: &str = "no_such_item: the library has no such item";
/// What a write into a folder outside the library whose disk isn't there is refused with,
/// after the folder: [`Code::Busy`], said as text alone too.
pub const FOLDER_AWAY: &str = "its disk isn't there now: nothing is written in it until it is back";
/// What a long request of the media library ends with when the library closes meanwhile:
/// [`Code::NotRunning`], said as text alone too.
pub const LIBRARY_CLOSING: &str = "not_running: the library is closing";

impl Code {
    /// This code with the text a person reads.
    pub fn why(self, text: impl fmt::Display) -> Refusal {
        Refusal {
            code: self,
            text: text.to_string(),
        }
    }

    /// An `io::Error` that carries this code ([`code_of`]) and says `text`, of the kind
    /// that goes with it ([`kind`](Self::kind)).
    pub fn io(self, text: impl fmt::Display) -> io::Error {
        self.io_as(self.kind(), text)
    }

    /// [`io`](Self::io) of another `kind`: where the callers go by it.
    pub fn io_as(self, kind: io::ErrorKind, text: impl fmt::Display) -> io::Error {
        io::Error::new(kind, self.why(text))
    }

    /// The `io::Error` kind that goes with it.
    pub fn kind(self) -> io::ErrorKind {
        use io::ErrorKind as K;
        match self {
            Code::NotSignedIn
            | Code::NotAllowed
            | Code::NeedsApproval
            | Code::SiteLocked
            | Code::TurnedOff
            | Code::CodeWrong
            | Code::CodeUsed
            | Code::CodeExpired
            | Code::CodeRevoked => K::PermissionDenied,
            Code::NotFound | Code::NoSuchItem => K::NotFound,
            Code::BadRequest => K::InvalidInput,
            Code::MachineOffline | Code::NoSite | Code::NoLink => K::NotConnected,
            Code::Timeout => K::TimedOut,
            Code::InUse => K::AlreadyExists,
            Code::Unsupported => K::Unsupported,
            _ => K::Other,
        }
    }

    /// The code another program sent as `word`; `otherwise` when it sent none, or one this
    /// build doesn't know.
    pub fn sent(word: Option<&str>, otherwise: Code) -> Code {
        word.and_then(|w| w.parse().ok()).unwrap_or(otherwise)
    }

    /// The code of a refusal known by its HTTP status alone.
    pub fn of_status(status: u16) -> Code {
        match status {
            401 => Code::NotSignedIn,
            403 | 421 | 423 => Code::NotAllowed,
            404 | 410 => Code::NotFound,
            408 | 504 => Code::Timeout,
            409 => Code::Conflict,
            413 => Code::TooLarge,
            429 => Code::TooMany,
            501 | 505 => Code::Unsupported,
            502 => Code::OutsideFailed,
            503 => Code::NotRunning,
            507 => Code::NoRoom,
            400..=499 => Code::BadRequest,
            _ => Code::Internal,
        }
    }

    /// The code of an answer that says `text` with HTTP `status`, when no other is known.
    pub fn of_answer(status: u16, text: &str) -> Code {
        Code::of_text(text).unwrap_or_else(|| Code::of_status(status))
    }

    /// The codes a text alone tells: a missing FFmpeg program's, a missing media worker's
    /// ([`media_worker`](crate::media_worker)) and its [`NO_SOUND`](crate::media_worker::NO_SOUND)
    /// and [`UNREADABLE`](crate::media_worker::UNREADABLE),
    /// the media library's
    /// [`LIBRARY_AWAY`], [`LIBRARY_FOLDER_AWAY`], [`LIBRARY_UNSAVED`], [`LIBRARY_VIEWER`],
    /// [`LIBRARY_TOKEN`], [`LIBRARY_CLOSING`], [`LIBRARY_ITEM_AWAY`], [`LIBRARY_ITEM_BUSY`] and
    /// [`LIBRARY_NO_ITEM`], and [`FOLDER_AWAY`], which pass through many hands as their text.
    fn of_text(text: &str) -> Option<Code> {
        if crate::ffmpeg::code_of(text).is_some() {
            Some(Code::FfmpegNotFound)
        } else if text.contains(crate::media_worker::SAID) {
            Some(Code::NoMediaWorker)
        } else if text.contains(crate::media_worker::NO_SOUND)
            || text.contains(crate::media_worker::UNREADABLE)
        {
            Some(Code::Unsupported)
        } else if [
            LIBRARY_AWAY,
            LIBRARY_FOLDER_AWAY,
            LIBRARY_UNSAVED,
            LIBRARY_ITEM_BUSY,
            FOLDER_AWAY,
        ]
        .iter()
        .any(|t| text.contains(t))
        {
            Some(Code::Busy)
        } else if text.contains(LIBRARY_VIEWER) {
            Some(Code::NotAllowed)
        } else if text.contains(LIBRARY_TOKEN) {
            Some(Code::NotSignedIn)
        } else if text.contains(LIBRARY_CLOSING) {
            Some(Code::NotRunning)
        } else if text.contains(LIBRARY_ITEM_AWAY) {
            Some(Code::Cloud)
        } else if text.contains(LIBRARY_NO_ITEM) {
            Some(Code::NoSuchItem)
        } else {
            None
        }
    }

    /// The code that goes with an error `e` that carries none.
    fn of_kind(e: &io::Error) -> Code {
        use io::ErrorKind as K;
        match e.kind() {
            K::TimedOut => Code::Timeout,
            K::StorageFull | K::QuotaExceeded => Code::NoRoom,
            K::AddrInUse => Code::InUse,
            K::ConnectionRefused
            | K::ConnectionReset
            | K::ConnectionAborted
            | K::HostUnreachable
            | K::NetworkUnreachable
            | K::NetworkDown => Code::OutsideFailed,
            // (The system's own about a file or a socket here: nothing the caller asked
            // for was missing or forbidden.)
            _ if e.raw_os_error().is_some() => Code::Internal,
            K::InvalidInput => Code::BadRequest,
            K::PermissionDenied => Code::NotAllowed,
            K::NotFound => Code::NotFound,
            K::NotConnected => Code::MachineOffline,
            K::AlreadyExists => Code::InUse,
            K::Unsupported => Code::Unsupported,
            K::WouldBlock | K::ResourceBusy => Code::Busy,
            K::FileTooLarge => Code::TooLarge,
            _ => Code::Internal,
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A word that is no [`Code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownCode;

impl fmt::Display for UnknownCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a refusal code")
    }
}

impl std::error::Error for UnknownCode {}

impl std::str::FromStr for Code {
    type Err = UnknownCode;

    fn from_str(s: &str) -> Result<Code, UnknownCode> {
        Code::ALL
            .iter()
            .copied()
            .find(|c| c.as_str() == s)
            .ok_or(UnknownCode)
    }
}

impl serde::Serialize for Code {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for Code {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Code, D::Error> {
        let word = <String as serde::Deserialize>::deserialize(d)?;
        word.parse().map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------------------
// A code with its text.

/// A refusal: its code for a program to act on, and the text a person reads (its `Display`
/// is that text alone).
///
/// A plain text made one (`From<String>`, `From<&str>`) is `bad_request`: what checks a
/// request's fields says only what is wrong with them (a missing FFmpeg program's text has
/// its own code, and so have the media library's own, [`LIBRARY_AWAY`] and those beside it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: Code,
    pub text: String,
}

impl Refusal {
    /// The same refusal, said another way (`where: why`).
    #[must_use]
    pub fn said(self, how: impl FnOnce(&str) -> String) -> Refusal {
        Refusal {
            text: how(&self.text),
            code: self.code,
        }
    }

    /// The refusal as one program sends it to another, over a machine link: `{"error",
    /// "code"}` ([`read`](Self::read) reads it).
    pub fn wire(&self) -> Vec<u8> {
        serde_json::json!({"error": self.text, "code": self.code})
            .to_string()
            .into_bytes()
    }

    /// The refusal in an answer from another program: `{"error", "code"}` as JSON
    /// ([`wire`](Self::wire)), or plain text; `otherwise`: its code when it gives none, or
    /// one this build doesn't know.
    pub fn read(payload: &[u8], otherwise: Code) -> Refusal {
        let v: serde_json::Value = serde_json::from_slice(payload).unwrap_or_default();
        match v["error"].as_str() {
            Some(text) => Code::sent(v["code"].as_str(), otherwise).why(text),
            None => otherwise.why(String::from_utf8_lossy(payload).trim()),
        }
    }

    /// What an answer over HTTP says: `{"ok": false, "error", "code"}`.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"ok": false, "error": self.text, "code": self.code})
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Refusal {}

impl From<String> for Refusal {
    fn from(text: String) -> Refusal {
        Refusal {
            code: Code::of_text(&text).unwrap_or(Code::BadRequest),
            text,
        }
    }
}

impl From<&str> for Refusal {
    fn from(text: &str) -> Refusal {
        text.to_owned().into()
    }
}

impl From<Refusal> for String {
    fn from(r: Refusal) -> String {
        r.text
    }
}

/// The code the error carries, or the one that goes with what it is ([`code_of`]).
impl From<&io::Error> for Refusal {
    fn from(e: &io::Error) -> Refusal {
        code_of(e).why(e)
    }
}

impl From<io::Error> for Refusal {
    fn from(e: io::Error) -> Refusal {
        (&e).into()
    }
}

impl From<Refusal> for io::Error {
    fn from(r: Refusal) -> io::Error {
        io::Error::new(r.code.kind(), r)
    }
}

/// The code of an error: the one it carries ([`Code::io`]), however often it was wrapped;
/// else the one that goes with what it is. A fault the system reported (a disk's) is
/// [`Code::Internal`], whatever file it was about.
pub fn code_of(e: &io::Error) -> Code {
    if let Some(inner) = e.get_ref() {
        if let Some(r) = inner.downcast_ref::<Refusal>() {
            return r.code;
        }
        if let Some(e) = inner.downcast_ref::<io::Error>() {
            return code_of(e);
        }
    }
    Code::of_text(&e.to_string()).unwrap_or_else(|| Code::of_kind(e))
}

/// `v`, an answer or a state whose `error` is a text, with that error's `code` beside it
/// when the text alone tells one (a missing program's, the media library's).
pub fn with_code(mut v: serde_json::Value) -> serde_json::Value {
    if let Some(c) = v["error"].as_str().and_then(Code::of_text) {
        v["code"] = c.as_str().into();
    }
    v
}

/// `e` said as `text` (its own words with more around them), its kind and code kept.
pub fn said_as(e: &io::Error, text: impl fmt::Display) -> io::Error {
    code_of(e).io_as(e.kind(), text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Between programs a refusal keeps its code and its text; plain words are read too.
    #[test]
    fn a_refusal_from_elsewhere_is_read_as_json_or_as_text() {
        let sent = Code::CodeUsed.why("token already used");
        assert_eq!(Refusal::read(&sent.wire(), Code::Internal), sent);
        let read = |s: &str| Refusal::read(s.as_bytes(), Code::MachineRefused);
        assert_eq!(
            read(r#"{"error": "no such file", "code": "not_found"}"#),
            Code::NotFound.why("no such file")
        );
        // A code this build doesn't know, none, and text alone.
        assert_eq!(
            read(r#"{"error": "no", "code": "newer"}"#),
            Code::MachineRefused.why("no")
        );
        assert_eq!(read(r#"{"error": "no"}"#), Code::MachineRefused.why("no"));
        assert_eq!(read("no\n"), Code::MachineRefused.why("no"));
    }

    #[test]
    fn every_code_reads_back_from_its_word_and_no_word_is_there_twice() {
        let mut words: Vec<&str> = Code::ALL.iter().map(|c| c.as_str()).collect();
        for c in Code::ALL {
            assert_eq!(c.as_str().parse(), Ok(*c));
            let json = serde_json::to_string(c).unwrap();
            assert_eq!(json, format!("\"{c}\""));
            assert_eq!(serde_json::from_str::<Code>(&json).unwrap(), *c);
            assert!(
                c.as_str()
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{c}"
            );
        }
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), 44);
        assert_eq!("denied".parse::<Code>(), Err(UnknownCode));
        assert!(serde_json::from_str::<Code>("\"Internal\"").is_err());
        assert_eq!(Code::FfmpegNotFound.as_str(), crate::ffmpeg::NOT_FOUND);
    }

    /// An I/O error keeps the code, the text and the kind it was made with, wrapped too.
    #[test]
    fn an_error_keeps_the_code_it_was_made_with() {
        let e = Code::Conflict.io("not now");
        assert_eq!(
            (code_of(&e), e.to_string()),
            (Code::Conflict, "not now".into())
        );
        assert_eq!(Refusal::from(e), Code::Conflict.why("not now"));
        assert_eq!(
            Code::NotFound.io("no such file").kind(),
            io::ErrorKind::NotFound
        );
        let e = Code::NoLink.io_as(io::ErrorKind::PermissionDenied, "no link here");
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        let more = said_as(&e, format_args!("booth: {e}"));
        assert_eq!(more.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(more.to_string(), "booth: no link here");
        assert_eq!(code_of(&more), Code::NoLink);
        assert_eq!(code_of(&io::Error::other(more)), Code::NoLink);
        assert_eq!(
            code_of(&io::Error::other(Code::Busy.why("later"))),
            Code::Busy
        );
    }

    #[test]
    fn an_error_without_one_gets_the_code_of_its_kind() {
        let of = |k: io::ErrorKind| code_of(&io::Error::new(k, "why"));
        assert_eq!(of(io::ErrorKind::InvalidInput), Code::BadRequest);
        assert_eq!(of(io::ErrorKind::InvalidData), Code::Internal);
        assert_eq!(of(io::ErrorKind::NotFound), Code::NotFound);
        assert_eq!(of(io::ErrorKind::TimedOut), Code::Timeout);
        assert_eq!(of(io::ErrorKind::Other), Code::Internal);
        // The system's own error about a file here isn't the caller's "not found".
        let missing = std::fs::read("/no/such/folder/at/all").unwrap_err();
        assert_eq!(code_of(&missing), Code::Internal);
    }

    /// The library's texts keep their codes through hands that pass on the text alone.
    #[test]
    fn the_librarys_texts_have_their_codes() {
        for (text, code) in [
            (LIBRARY_AWAY, Code::Busy),
            (LIBRARY_FOLDER_AWAY, Code::Busy),
            (LIBRARY_UNSAVED, Code::Busy),
            (LIBRARY_VIEWER, Code::NotAllowed),
            (LIBRARY_TOKEN, Code::NotSignedIn),
            (LIBRARY_CLOSING, Code::NotRunning),
            (LIBRARY_ITEM_AWAY, Code::Cloud),
            (LIBRARY_ITEM_BUSY, Code::Busy),
            (LIBRARY_NO_ITEM, Code::NoSuchItem),
        ] {
            assert!(text.starts_with(&format!("{code}: ")));
            assert_eq!(Refusal::from(text), code.why(text));
            assert_eq!(
                code_of(&io::Error::other(format!("clip.mp4: {text}"))),
                code
            );
        }
        let folder = format!("busy: the folder /mnt/takes: {FOLDER_AWAY}");
        assert_eq!(Refusal::from(folder.clone()), Code::Busy.why(folder));
        assert_eq!(Refusal::from("busy: no").code, Code::BadRequest);
    }

    /// A text alone is about the request, a status alone says what it can; but for FFmpeg's.
    #[test]
    fn a_plain_text_is_what_is_wrong_with_the_request() {
        let r = Refusal::from("no name").said(|w| format!("add: {w}"));
        assert_eq!(r.to_string(), "add: no name");
        assert_eq!(
            r.json(),
            serde_json::json!({"ok": false, "error": "add: no name", "code": "bad_request"})
        );
        let gone = crate::ffmpeg::Program::Ffmpeg.missing().to_string();
        assert_eq!(Refusal::from(gone.clone()).code, Code::FfmpegNotFound);
        assert_eq!(
            code_of(&io::Error::other(gone.clone())),
            Code::FfmpegNotFound
        );
        assert_eq!(Code::of_answer(500, &gone), Code::FfmpegNotFound);
        assert_eq!(Code::of_answer(404, "no such page"), Code::NotFound);
        assert_eq!(Code::of_answer(422, "a body"), Code::BadRequest);
        assert_eq!(Code::of_answer(500, "a disk"), Code::Internal);
    }
}
