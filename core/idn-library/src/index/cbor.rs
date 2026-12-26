//! The index's records in CBOR (RFC 8949), from and to the JSON the index's types make
//! (`to_json` / `from_json`), so the files are small without a second set of record
//! shapes:
//! - a field name in [`KEYS`] is written as its number there (1 for the first); any other
//!   name as text, so a field added later is still read (and kept) by an older reader; a
//!   number an older reader doesn't know comes back as `#N` and is written back as `N`;
//! - a lowercase hex text of an even length of 16 or more (ids, SHA-256s) is written as
//!   its bytes, and read back as the same text;
//! - numbers, text, lists, maps, `true`/`false` and `null` as CBOR has them.
//!
//! Only what these records hold is read: no tags, no indefinite lengths, nothing nested
//! deeper than [`MAX_DEPTH`]. Anything else (a file cut short or damaged) reads as `None`.

use serde_json::{Map, Number, Value};

/// Field names by number (1 for the first). Only ever added to at the end: a file keeps
/// the numbers it was written with.
const KEYS: &[&str] = &[
    // Items.
    "id",
    "path",
    "size",
    "mtime",
    "sha256",
    "added",
    "title",
    "tags",
    "kind",
    "attached_to",
    "role",
    "data",
    "rev",
    "font",
    "used",
    "family",
    "style",
    "weight",
    // The trash and merges.
    "entry",
    "at",
    "by",
    "merged",
    "into",
    "sets",
    "holders",
    "attachments",
    "aliases",
    // Sets.
    "name",
    "parent",
    "holder",
    "items",
    "children",
    "rights",
    "see",
    "edit",
    // Settings.
    "seq",
    "trash_days",
    "roots",
    "top_sets",
    "write",
    "all_files",
    "shared_index",
    // Record kinds.
    "item",
    "item_gone",
    "trash",
    "trash_gone",
    "set",
    "set_gone",
    "alias",
    "alias_gone",
    "marks",
    "marks_gone",
    "marks_add",
    "marks_remove",
    "meta",
    "gone",
    "replaced",
    "replaced_gone",
    // Versions an overwrite replaced.
    "what",
    "of",
    "was",
    // Items whose file isn't here (only read now, in records older versions wrote).
    "away",
    // Entries and folders in sets.
    "entries",
    "folders",
    "layout",
    "layout_at",
    "layout_by",
    // (Only read now, in records older versions wrote.)
    "conflict_of",
    "user",
    // When each thing in a set was put where it is, each list ordered, a folder changed.
    "placed",
    "ordered",
    "changed",
    // (Only read now, in records older versions wrote.)
    "chosen_at",
    // The parts of a set that changed, written on their own.
    "set_parts",
    "head",
    "lists",
    "entries_gone",
    "folders_gone",
    "lists_gone",
    // An item not known yet for the one it is by its bytes.
    "unsettled",
    // The SHA-256 of a file's first and last bytes, until it has its own.
    "ends",
    // An item whose SHA-256 was read from the file at its path.
    "sha_here",
    // The archive's objects still to be deleted.
    "unneeded",
    "unneeded_gone",
    "key",
    "location",
    "folder",
];

/// How deep lists and maps may nest (well above what programs' data may nest, its own
/// limit, plus the records around it).
const MAX_DEPTH: usize = 64;

/// `v` as CBOR.
pub(crate) fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    put_value(&mut out, v);
    out
}

/// The JSON `b` holds (all of it, one value), if it is what [`encode`] writes.
pub(crate) fn decode(b: &[u8]) -> Option<Value> {
    let mut r = Reader { b, at: 0 };
    let v = r.value(0)?;
    (r.at == b.len()).then_some(v)
}

fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n < 24 {
        out.push(m | n as u8);
    } else if n <= u8::MAX as u64 {
        out.extend_from_slice(&[m | 24, n as u8]);
    } else if n <= u16::MAX as u64 {
        out.push(m | 25);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= u32::MAX as u64 {
        out.push(m | 26);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

/// The bytes of `s` when it is lowercase hex of an even length of 16 or more.
fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.len() < 16 || !s.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    s.as_bytes()
        .chunks(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(p[1])?))
        .collect()
}

fn put_text(out: &mut Vec<u8>, s: &str) {
    if let Some(b) = hex_bytes(s) {
        head(out, 2, b.len() as u64);
        out.extend_from_slice(&b);
    } else {
        head(out, 3, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }
}

/// A map's key: a known name as its number; `#N` (a number read that this build has no
/// name for) as that number again; any other key starting with `#` (a program's own) with
/// one more `#` in front, taken off when read, so it never reads back as a number's name.
fn put_key(out: &mut Vec<u8>, k: &str) {
    if let Some(i) = KEYS.iter().position(|x| *x == k) {
        head(out, 0, i as u64 + 1);
    } else if let Some(n) = k
        .strip_prefix('#')
        .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| *n as usize > KEYS.len())
    {
        head(out, 0, n);
    } else if k.starts_with('#') {
        put_text(out, &format!("#{k}"));
    } else {
        put_text(out, k);
    }
}

fn put_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(0xf6),
        Value::Bool(false) => out.push(0xf4),
        Value::Bool(true) => out.push(0xf5),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                head(out, 0, u);
            } else if let Some(i) = n.as_i64() {
                head(out, 1, !(i as u64));
            } else {
                out.push(0xfb);
                out.extend_from_slice(&n.as_f64().unwrap_or(0.0).to_be_bytes());
            }
        }
        Value::String(s) => put_text(out, s),
        Value::Array(a) => {
            head(out, 4, a.len() as u64);
            for x in a {
                put_value(out, x);
            }
        }
        Value::Object(o) => {
            head(out, 5, o.len() as u64);
            for (k, x) in o {
                put_key(out, k);
                put_value(out, x);
            }
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.b.get(self.at..end)?;
        self.at = end;
        Some(s)
    }

    /// A head: (major type, its number).
    fn head(&mut self) -> Option<(u8, u64)> {
        let first = *self.take(1)?.first()?;
        let (major, small) = (first >> 5, first & 0x1f);
        let n = match small {
            0..=23 => small as u64,
            24 => self.take(1)?[0] as u64,
            25 => u16::from_be_bytes(self.take(2)?.try_into().ok()?) as u64,
            26 => u32::from_be_bytes(self.take(4)?.try_into().ok()?) as u64,
            27 => u64::from_be_bytes(self.take(8)?.try_into().ok()?),
            _ => return None,
        };
        Some((major, n))
    }

    /// A length, no more than what is left (a damaged one asks for no huge allocation).
    fn len(&self, n: u64) -> Option<usize> {
        let n = usize::try_from(n).ok()?;
        (n <= self.b.len() - self.at).then_some(n)
    }

    fn text(&mut self, major: u8, n: u64) -> Option<String> {
        let n = self.len(n)?;
        let s = self.take(n)?;
        match major {
            2 => Some(idn_common::hex::hex(s)),
            3 => std::str::from_utf8(s).ok().map(str::to_owned),
            _ => None,
        }
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        let at = self.at;
        let first = *self.b.get(at)?;
        // (The simple values and floats aren't heads with a length.)
        match first {
            0xf4 => return self.take(1).map(|_| Value::Bool(false)),
            0xf5 => return self.take(1).map(|_| Value::Bool(true)),
            0xf6 => return self.take(1).map(|_| Value::Null),
            0xfb => {
                self.take(1)?;
                let f = f64::from_be_bytes(self.take(8)?.try_into().ok()?);
                return Some(Number::from_f64(f).map_or(Value::Null, Value::Number));
            }
            _ => {}
        }
        let (major, n) = self.head()?;
        match major {
            0 => Some(Value::from(n)),
            1 => i64::try_from(n).ok().map(|n| Value::from(-1 - n)),
            2 | 3 => self.text(major, n).map(Value::String),
            4 => {
                let n = self.len(n)?;
                let mut a = Vec::with_capacity(n.min(4096));
                for _ in 0..n {
                    a.push(self.value(depth + 1)?);
                }
                Some(Value::Array(a))
            }
            5 => {
                let n = self.len(n)?;
                let mut o = Map::new();
                for _ in 0..n {
                    let (km, kn) = self.head()?;
                    let k = match km {
                        0 => match usize::try_from(kn).ok().and_then(|i| i.checked_sub(1)) {
                            Some(i) if i < KEYS.len() => KEYS[i].to_owned(),
                            _ => format!("#{kn}"),
                        },
                        2 | 3 => {
                            let t = self.text(km, kn)?;
                            match t.strip_prefix('#') {
                                Some(rest) if km == 3 && rest.starts_with('#') => rest.to_owned(),
                                _ => t,
                            }
                        }
                        _ => return None,
                    };
                    let v = self.value(depth + 1)?;
                    o.insert(k, v);
                }
                Some(Value::Object(o))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn records_come_back_as_they_went() {
        let item = json!({"item": {"id": "00112233aabbccdd", "path": "Sunday/Welcome.mp4",
            "size": 123_456_789u64, "mtime": 1_765_000_000u64,
            "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "added": 1_765_000_001u64, "title": "", "tags": ["intro", "Christmas"],
            "kind": "video", "rev": 3, "data": {"show-app": "{\"cue\":3}"},
            "font": {"family": "Open Sans", "style": "Bold", "weight": 700}}});
        for v in [
            item.clone(),
            json!({"seq": 8}),
            json!({"x": [null, true, false, -5, -1, 0, 23, 24, 255, 256, 65_536, 4_294_967_296u64,
                1.5, "", "ABCDEF0123456789", "abc", "0123456789abcdef"], "#99": 1,
                "unknown": {"nested": [[[]]]}}),
            json!({"marks": ["show-app", ["00112233aabbccdd", "8899aabbccddeeff"]]}),
            // A program's own keys that look like numbered ones come back as they were.
            json!({"data": {"#1": "intro", "#2": "verse", "#": 0, "##3": 1, "#x": 2}}),
        ] {
            assert_eq!(decode(&encode(&v)).as_ref(), Some(&v), "{v}");
        }
        // Smaller than its JSON by more than half.
        let (c, j) = (encode(&item).len(), item.to_string().len());
        assert!(c * 2 < j, "{c} of {j}");
    }

    #[test]
    fn anything_else_reads_as_none() {
        let good = encode(&json!({"id": "00112233aabbccdd", "tags": ["a"]}));
        for cut in 0..good.len() {
            assert_eq!(decode(&good[..cut]), None, "{cut}");
        }
        let mut more = good.clone();
        more.push(0);
        assert_eq!(decode(&more), None);
        // A length past the end, a tag, an indefinite length, too deep.
        assert_eq!(
            decode(&[0x5b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
            None
        );
        assert_eq!(decode(&[0xc0, 0x00]), None);
        assert_eq!(decode(&[0x9f, 0xff]), None);
        assert_eq!(
            decode(&[0x81; 70].iter().copied().chain([0]).collect::<Vec<_>>()),
            None
        );
    }

    /// A file keeps the numbers it was written with: a name put in the middle of the list, or
    /// taken out of it, would make every index on disk read as other fields.
    #[test]
    fn the_numbers_of_the_field_names_stay() {
        let first = "id path size mtime sha256 added title tags kind attached_to role data rev font \
         used family style weight entry at by merged into sets holders attachments \
         aliases name parent holder items children rights see edit seq trash_days roots \
         top_sets write all_files shared_index item item_gone trash trash_gone set \
         set_gone alias alias_gone marks marks_gone marks_add marks_remove meta gone \
         replaced replaced_gone what of was away entries folders layout layout_at \
         layout_by conflict_of user placed ordered changed chosen_at set_parts head lists \
         entries_gone folders_gone lists_gone unsettled ends sha_here unneeded \
         unneeded_gone key location folder";
        let first: Vec<&str> = first.split(' ').collect();
        assert_eq!(first.len(), 87);
        assert_eq!(KEYS[..first.len()], first[..]);
        // The bytes of a record, as files hold them.
        let bytes = [
            &[0xa2, 0x01, 0x48][..],
            &[0x00, 0x11, 0x22, 0x33, 0xaa, 0xbb, 0xcc, 0xdd],
            &[0x02, 0x65],
            b"a.mp4",
        ]
        .concat();
        let item = json!({"id": "00112233aabbccdd", "path": "a.mp4"});
        assert_eq!(decode(&bytes), Some(item));
        let last = [0xa1, 0x18, 87, 0x61, b'x'];
        assert_eq!(decode(&last), Some(json!({"folder": "x"})));
    }
}
