//! Data for titles (spec/extensions/idn-switcher.md §S.20): rows whose columns fill a
//! title's `{Column}` placeholders, a row at a time. From an IDN Data feed by name (its
//! text-only source, R.22: IDN Data reads the sheet or address and the switcher only
//! receives), or, as titles made before, read by the switcher itself from a file or an
//! address. The reading and the formats are IDN Data's, shared ([`idn_feeds`]).

pub use idn_feeds::{Format, MAX_ROWS, Row, parse, sheets_csv};
use serde_json::{Value, json};

/// A title's data: where from, how often it is read again, which row shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// An IDN Data feed's source ("HOST (Data: Scores)"); when set, `from`, `format` and
    /// `every` are IDN Data's.
    pub feed: String,
    /// A file on this machine, or an `http://` / `https://` address (a Google Sheets link
    /// is read as its CSV export: share the sheet with anyone with the link).
    pub from: String,
    pub format: Format,
    /// Seconds between reads (5–86400).
    pub every: f32,
    /// Seconds each row shows before the next (0: by hand).
    pub advance: f32,
}

impl Source {
    /// From the API's JSON: `{"feed"}` or `{"from", "format", "every"}`, and `advance`.
    pub fn from_json(v: &Value) -> Result<Source, String> {
        let s = |k: &str| v[k].as_str().map(str::trim).unwrap_or("").to_owned();
        let (feed, from) = (s("feed"), s("from"));
        if feed.is_empty() && from.is_empty() {
            return Err("data: an IDN Data feed (feed), or a file or an address (from)".into());
        }
        let num = |k: &str, d: f64, lo: f64, hi: f64| -> Result<f32, String> {
            match &v[k] {
                Value::Null => Ok(d as f32),
                x => x
                    .as_f64()
                    .filter(|x| x.is_finite())
                    .map(|x| x.clamp(lo, hi) as f32)
                    .ok_or(format!("data {k}: seconds")),
            }
        };
        Ok(Source {
            from: if feed.is_empty() { from } else { String::new() },
            feed,
            format: match &v["format"] {
                Value::Null => Format::Auto,
                f => Format::from_name(f.as_str().unwrap_or(""))
                    .ok_or("data format: auto, csv, tsv, json or xml")?,
            },
            every: num("every", 30.0, 5.0, 86_400.0)?,
            advance: num("advance", 0.0, 0.0, 86_400.0)?,
        })
    }

    pub fn to_json(&self) -> Value {
        if self.feed.is_empty() {
            json!({"from": self.from, "format": self.format.name(), "every": self.every,
                   "advance": self.advance})
        } else {
            json!({"feed": self.feed, "advance": self.advance})
        }
    }

    /// Where it is actually read from (a Google Sheets link as its CSV export).
    pub fn address(&self) -> String {
        sheets_csv(&self.from).unwrap_or_else(|| self.from.clone())
    }

    /// Whether `access` lets it be read: a feed or an `http(s)://` address always (an
    /// address's machine is checked as it is read), a file only inside one of its folders.
    pub fn check(&self, access: &Access) -> Result<(), String> {
        let at = self.address();
        if !self.feed.is_empty() || at.starts_with("http://") || at.starts_with("https://") {
            return Ok(());
        }
        // (A file not there yet: its folder's place, so it is said to be missing.)
        let path = std::path::Path::new(at.trim());
        // (A network path is never touched: Windows would connect and offer the user's
        // credentials.)
        let f = if idn_common::fsutil::on_network(path) {
            None
        } else {
            path.canonicalize().ok().or_else(|| {
                let name = path.file_name()?;
                Some(path.parent()?.canonicalize().ok()?.join(name))
            })
        };
        let inside = |root: &std::path::PathBuf| {
            root.canonicalize()
                .ok()
                .zip(f.as_ref())
                .is_some_and(|(root, f)| f.starts_with(root))
        };
        if access.dirs.iter().any(inside) {
            return Ok(());
        }
        let dirs: Vec<String> = access
            .dirs
            .iter()
            .map(|d| d.display().to_string())
            .collect();
        Err(if dirs.is_empty() {
            format!("data from {at}: an http(s) address (files are not read here)")
        } else {
            format!(
                "data from {at}: an http(s) address, or a file in {}",
                dirs.join(" or ")
            )
        })
    }

    /// Reads it now (a file or an address; a feed is received instead) as `access` lets
    /// ([`Source::check`]; an address, and each redirect, never this machine's or a
    /// link-local one unless `access.local`): its rows, or why not.
    pub fn read(&self, access: &Access) -> Result<Vec<Row>, String> {
        self.check(access)?;
        let mut o = idn_feeds::ReadOptions::default();
        if !access.local {
            o.web = o.web.allowing(idn_feeds::elsewhere);
        }
        idn_feeds::read_table_with(&self.from, self.format, &o)
            .map(|t| t.0)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied && !access.local {
                    format!(
                        "{e} (this machine, or a link-local address: allow it with \
                         idn-switcher --local-feeds)"
                    )
                } else {
                    e.to_string()
                }
            })
    }
}

/// Where titles' own data sources may be read from (spec §S.20), as IDN Data's feeds: a
/// file only inside `dirs` (the switcher's media folder and its own folder), an address
/// never on this machine unless `local`. Any API client that may change a title sets its
/// source; read as the switcher's account they could show any file it can read, or reach
/// this machine's own services. The default: no files, no local
/// addresses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Access {
    /// The folders a file source may be in.
    pub dirs: Vec<std::path::PathBuf>,
    /// Whether an address may be on this machine (`idn-switcher --local-feeds`).
    pub local: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_feed_or_an_address() {
        let f = Source::from_json(&json!({"feed": "OFFICE (Data: Scores)", "advance": 5})).unwrap();
        assert_eq!(
            (f.feed.as_str(), f.from.as_str(), f.advance),
            ("OFFICE (Data: Scores)", "", 5.0)
        );
        assert_eq!(Source::from_json(&f.to_json()).unwrap(), f);
        let a = Source::from_json(&json!({"from": "scores.csv", "every": 60})).unwrap();
        assert_eq!(Source::from_json(&a.to_json()).unwrap(), a);
        assert!(Source::from_json(&json!({"advance": 3})).is_err());
    }

    fn from(from: &str) -> Source {
        Source::from_json(&json!({"from": from})).unwrap()
    }

    /// An address on this machine is read only with local feeds allowed; every address
    /// passes the check made when a source is set.
    #[test]
    fn an_address_on_this_machine_needs_local_feeds() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { break };
                let mut b = [0u8; 1024];
                let _ = c.read(&mut b);
                let body = "Name\nSam\nAna\n";
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let s = from(&format!("http://127.0.0.1:{port}/x.csv"));
        let mut access = Access::default();
        assert_eq!(s.check(&access), Ok(()));
        let e = s.read(&access).unwrap_err();
        assert!(e.contains("--local-feeds"), "{e}");
        access.local = true;
        assert_eq!(s.read(&access).unwrap().len(), 2);
        // A Google Sheets link is an address.
        assert_eq!(
            from("https://docs.google.com/spreadsheets/d/abc/edit#gid=0").check(&Access::default()),
            Ok(())
        );
    }

    /// A file source is read only inside the allowed folders.
    #[test]
    fn a_file_only_in_the_allowed_folders() {
        let media = idn_common::testing::TempDir::new("switcher-data-media");
        let other = idn_common::testing::TempDir::new("switcher-data-other");
        let inside = media.join("scores.csv");
        let outside = other.join("secret.csv");
        std::fs::write(&inside, "Team,Score\nA,1\n").unwrap();
        std::fs::write(&outside, "Key\nhidden\n").unwrap();
        let access = Access {
            dirs: vec![media.to_path_buf()],
            local: false,
        };
        let ok = from(&inside.to_string_lossy());
        assert_eq!(ok.check(&access), Ok(()));
        assert_eq!(ok.read(&access).unwrap().len(), 1);
        let no = from(&outside.to_string_lossy());
        assert!(no.check(&access).is_err());
        let e = no.read(&access).unwrap_err();
        assert!(e.contains("http(s) address"), "{e}");
        // Out of the folder by "..": refused.
        let up = media
            .join("..")
            .join(other.file_name().unwrap())
            .join("secret.csv");
        assert!(from(&up.to_string_lossy()).check(&access).is_err());
        // No folders: no files at all.
        assert!(ok.check(&Access::default()).is_err());
    }
}
