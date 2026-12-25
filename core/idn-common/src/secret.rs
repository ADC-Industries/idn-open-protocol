//! Secrets held in memory: a text that never shows in a debug line and is wiped when
//! dropped ([`Secret`]), and a secret named on a command line without standing there
//! ([`from_argument`]).

use std::io;

/// Writes zeros over `s`'s bytes and empties it: for a secret about to be let go. (Copies
/// made elsewhere, and what a growing `String` left behind, are not reached.)
pub fn wipe(s: &mut String) {
    // Safety: every byte is made 0, which is valid UTF-8.
    for b in unsafe { s.as_bytes_mut() } {
        // Safety: `b` is a byte of the string. (Volatile: a plain write to memory about to
        // be freed may be left out.)
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

/// In a debug line in place of a secret: `…`.
#[derive(Clone, Copy)]
pub struct Hidden;

impl std::fmt::Debug for Hidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("…")
    }
}

/// Whether there is one, for a debug line: `Some(…)` or `None`.
pub fn hidden<T>(o: &Option<T>) -> Option<Hidden> {
    o.as_ref().map(|_| Hidden)
}

/// A password, token, key or passphrase: `Secret(…)` in a debug line, wiped when dropped,
/// and the plain string to serde (stored and sent as before). Read as a `&str`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }
}

impl std::ops::Deref for Secret {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(s: String) -> Secret {
        Secret(s)
    }
}

impl From<&str> for Secret {
    fn from(s: &str) -> Secret {
        Secret(s.to_owned())
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl serde::Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Secret, D::Error> {
        String::deserialize(d).map(Secret)
    }
}

/// A secret as a command-line flag gives it: `-` is the first line of standard input,
/// `@FILE` the first line of that file (both keep it out of process listings and shell
/// history), anything else the secret itself. A line's end is taken off; an empty line
/// from standard input or a file is refused.
pub fn from_argument(value: &str) -> io::Result<String> {
    read_argument(value, &mut io::stdin().lock())
}

/// [`from_argument`] with `input` as standard input.
fn read_argument(value: &str, input: &mut dyn io::BufRead) -> io::Result<String> {
    let line = if value == "-" {
        let mut line = String::new();
        input.read_line(&mut line)?;
        line
    } else if let Some(file) = value.strip_prefix('@') {
        let text = std::fs::read_to_string(file)
            .map_err(|e| io::Error::new(e.kind(), format!("{file}: {e}")))?;
        text.split('\n').next().unwrap_or("").to_owned()
    } else {
        return Ok(value.to_owned());
    };
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        let from = if value == "-" {
            "standard input"
        } else {
            &value[1..]
        };
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{from}: its first line is empty"),
        ));
    }
    Ok(line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_in_a_debug_line() {
        let s = Secret::from("hunter2");
        assert_eq!(format!("{s:?}"), "Secret(…)");
        assert!(!format!("{:?}", Some(&s)).contains("hunter2"));
        assert_eq!(format!("{:?}", hidden(&Some("hunter2"))), "Some(…)");
        assert_eq!(format!("{:?}", hidden(&None::<String>)), "None");
        assert_eq!(&*s, "hunter2");
    }

    #[test]
    fn serde_has_the_plain_string() {
        let s: Secret = serde_json::from_str("\"hunter2\"").expect("a string");
        assert_eq!(&*s, "hunter2");
        assert_eq!(serde_json::to_string(&s).expect("JSON"), "\"hunter2\"");
    }

    #[test]
    fn wiped() {
        let mut s = String::from("hunter2");
        wipe(&mut s);
        assert!(s.is_empty());
    }

    #[test]
    fn an_argument_dash_or_file_or_itself() {
        let mut input = io::Cursor::new("from input\r\nsecond\n");
        assert_eq!(read_argument("plain", &mut input).expect("itself"), "plain");
        assert_eq!(
            read_argument("-", &mut input).expect("a line"),
            "from input"
        );
        assert!(read_argument("-", &mut io::Cursor::new("\n")).is_err());
        let file = std::env::temp_dir().join(format!("idn-secret-{}", std::process::id()));
        std::fs::write(&file, " from a file \nmore\n").expect("written");
        let arg = format!("@{}", file.display());
        assert_eq!(
            read_argument(&arg, &mut input).expect("the file"),
            " from a file "
        );
        std::fs::write(&file, "").expect("written");
        assert!(read_argument(&arg, &mut input).is_err());
        let _ = std::fs::remove_file(&file);
        assert!(read_argument(&arg, &mut input).is_err());
    }
}
