//! The file fetch (idn-extensions.md §E.12.5) as a table of cases: what the fetcher holds,
//! what it must ask, what a holder answers and what must come of it. Run by the tests of
//! both transports, the site channel's and the machine link's, against a holder that only
//! plays the script, so each transport keeps to the same exchange.

use std::io::ErrorKind;

/// The file's id in every case.
pub const ID: &str = "file-1";

/// One fetch.
pub struct Case {
    pub what: &'static str,
    /// What is held of an earlier try: the bytes, and the version they are of.
    pub held: Option<(Vec<u8>, String)>,
    /// The `<idn_fetch>` asked, byte for byte.
    pub ask: String,
    /// The holder's status and the payload with it.
    pub status: u8,
    pub body: String,
    /// The bytes it sends after them, before it ends its side.
    pub bytes: Vec<u8>,
    pub end: End,
    /// How many bytes are held afterwards, for a fetch that failed (`None`: not said).
    pub kept: Option<usize>,
}

/// What comes of a fetch.
pub enum End {
    /// The file is there, whole: these bytes.
    Whole(Vec<u8>),
    /// An error of this kind; `last`: the holder's last word, not worth another try.
    No { kind: ErrorKind, last: bool },
}

fn no(kind: ErrorKind) -> End {
    End::No { kind, last: false }
}

fn last(kind: ErrorKind) -> End {
    End::No { kind, last: true }
}

/// The cases; `sha`: the SHA-256 as 64 lower-case hex digits.
pub fn cases(sha: impl Fn(&[u8]) -> String) -> Vec<Case> {
    let file: Vec<u8> = (0..200_000u32)
        .map(|i| (i.wrapping_mul(31)) as u8)
        .collect();
    let version = sha(&file);
    let older = sha(b"older");
    let whole = || End::Whole(file.clone());
    let described = format!(r#"<idn_file size="200000" version="{version}" name="a.bin"/>"#);
    let first = format!(r#"<idn_fetch id="{ID}" offset="0"/>"#);
    let resumed =
        |n: usize, v: &str| format!(r#"<idn_fetch id="{ID}" offset="{n}" version="{v}"/>"#);
    let held = |n: usize| Some((file[..n].to_vec(), version.clone()));
    let mut wrong = file.clone();
    wrong[150_000] ^= 1;
    let mut longer = file.clone();
    longer.extend([0; 10]);
    let empty = format!(
        r#"<idn_file size="0" version="{}" name="a.bin"/>"#,
        sha(b"")
    );
    let not_empty = format!(r#"<idn_file size="0" version="{version}" name="a.bin"/>"#);
    vec![
        Case {
            what: "an empty file",
            held: None,
            ask: first.clone(),
            status: 0,
            body: empty,
            bytes: Vec::new(),
            end: End::Whole(Vec::new()),
            kept: None,
        },
        Case {
            what: "said to be empty, with another file's version",
            held: None,
            ask: first.clone(),
            status: 0,
            body: not_empty,
            bytes: Vec::new(),
            end: no(ErrorKind::InvalidData),
            kept: Some(0),
        },
        Case {
            what: "a whole file",
            held: None,
            ask: first.clone(),
            status: 0,
            body: described.clone(),
            bytes: file.clone(),
            end: whole(),
            kept: None,
        },
        Case {
            what: "the rest after an offset",
            held: held(70_000),
            ask: resumed(70_000, &version),
            status: 0,
            body: described.clone(),
            bytes: file[70_000..].to_vec(),
            end: whole(),
            kept: None,
        },
        Case {
            what: "all of it held already",
            held: held(200_000),
            ask: resumed(200_000, &version),
            status: 0,
            body: described.clone(),
            bytes: Vec::new(),
            end: whole(),
            kept: None,
        },
        Case {
            what: "changed since: the new version from its start",
            held: Some((vec![9; 1000], older.clone())),
            ask: resumed(1000, &older),
            status: 4,
            body: described.clone(),
            bytes: file.clone(),
            end: whole(),
            kept: None,
        },
        Case {
            what: "not there",
            held: None,
            ask: first.clone(),
            status: 2,
            body: String::new(),
            bytes: Vec::new(),
            end: last(ErrorKind::NotFound),
            kept: None,
        },
        Case {
            what: "refused",
            held: None,
            ask: first.clone(),
            status: 3,
            body: String::new(),
            bytes: Vec::new(),
            end: last(ErrorKind::PermissionDenied),
            kept: None,
        },
        Case {
            what: "not now: what is held stays",
            held: held(70_000),
            ask: resumed(70_000, &version),
            status: 1,
            body: "busy: too many transfers".into(),
            bytes: Vec::new(),
            end: no(ErrorKind::Other),
            kept: Some(70_000),
        },
        Case {
            what: "bytes that are not the version's",
            held: None,
            ask: first.clone(),
            status: 0,
            body: described.clone(),
            bytes: wrong.clone(),
            end: no(ErrorKind::InvalidData),
            kept: Some(0),
        },
        Case {
            what: "held bytes that are not the version's",
            held: Some((vec![1; 70_000], version.clone())),
            ask: resumed(70_000, &version),
            status: 0,
            body: described.clone(),
            bytes: file[70_000..].to_vec(),
            end: no(ErrorKind::InvalidData),
            kept: Some(0),
        },
        Case {
            what: "cut in the middle",
            held: None,
            ask: first.clone(),
            status: 0,
            body: described.clone(),
            bytes: file[..90_000].to_vec(),
            end: no(ErrorKind::UnexpectedEof),
            kept: Some(90_000),
        },
        Case {
            what: "gone on and cut again",
            held: held(70_000),
            ask: resumed(70_000, &version),
            status: 0,
            body: described.clone(),
            bytes: file[70_000..90_000].to_vec(),
            end: no(ErrorKind::UnexpectedEof),
            kept: Some(90_000),
        },
        Case {
            what: "more bytes than said",
            held: None,
            ask: first.clone(),
            status: 0,
            body: described.clone(),
            bytes: longer,
            end: no(ErrorKind::InvalidData),
            kept: None,
        },
        Case {
            what: "another version than asked, not said to have changed",
            held: Some((vec![9; 1000], older.clone())),
            ask: resumed(1000, &older),
            status: 0,
            body: described,
            bytes: file[1000..].to_vec(),
            end: no(ErrorKind::InvalidData),
            kept: Some(0),
        },
        Case {
            what: "a version that is no SHA-256",
            held: None,
            ask: first,
            status: 0,
            body: r#"<idn_file size="5" version="../x" name="a.bin"/>"#.into(),
            bytes: vec![0; 5],
            end: no(ErrorKind::InvalidData),
            kept: None,
        },
    ]
}
