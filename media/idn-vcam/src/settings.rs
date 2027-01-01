//! What a product that builds IDN sets of its camera, read from the environment of the build
//! (`build.rs`, which shares this file): `IDN_CAMERA_CLSID` and `IDN_CAMERA_NAME`. The media
//! source and `idn-display` take both from this crate, so built with the same settings they
//! agree.

/// The class id without `IDN_CAMERA_CLSID`: `{6EB55C36-2402-46E0-89C1-D28956A21F23}`.
pub const DEFAULT_CLSID: u128 = 0x6eb55c36_2402_46e0_89c1_d28956a21f23;
/// The camera's name without `IDN_CAMERA_NAME`.
pub const DEFAULT_NAME: &str = "IDN Camera";
/// The longest name a camera may have, in characters.
pub const MAX_NAME: usize = 64;

/// A class id as Windows' tools write it, `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` in either
/// case, with both braces or neither.
pub fn parse_guid(text: &str) -> Result<u128, String> {
    let bad = || {
        format!(
            "{text:?} is not a class id: it is written {{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}}, in hexadecimal digits"
        )
    };
    let inner = match text.strip_prefix('{') {
        Some(rest) => rest.strip_suffix('}').ok_or_else(bad)?,
        None => text,
    };
    let groups: Vec<&str> = inner.split('-').collect();
    let lengths = [8, 4, 4, 4, 12];
    if groups.len() != lengths.len()
        || groups
            .iter()
            .zip(lengths)
            .any(|(g, n)| g.len() != n || !g.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(bad());
    }
    match u128::from_str_radix(&groups.concat(), 16) {
        Ok(0) => Err("a class id of zeros only is nobody's: make one of your own".into()),
        Ok(n) => Ok(n),
        Err(_) => Err(bad()),
    }
}

/// The class id as the registry has it: braces, capitals.
pub fn format_guid(id: u128) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:04X}-{:012X}}}",
        id >> 96,
        (id >> 80) & 0xffff,
        (id >> 64) & 0xffff,
        (id >> 48) & 0xffff,
        id & 0xffff_ffff_ffff
    )
}

/// Whether a camera may be called `name`: something to read, no control characters, at most
/// [`MAX_NAME`] characters.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("the camera's name is empty".into());
    }
    if name.chars().any(char::is_control) {
        return Err("the camera's name has control characters in it".into());
    }
    let n = name.chars().count();
    if n > MAX_NAME {
        return Err(format!(
            "the camera's name has {n} characters: at most {MAX_NAME}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "{6EB55C36-2402-46E0-89C1-D28956A21F23}";

    #[test]
    fn a_class_id_reads_and_writes_the_same() {
        assert_eq!(parse_guid(TEXT), Ok(DEFAULT_CLSID));
        assert_eq!(format_guid(DEFAULT_CLSID), TEXT);
        // Without braces, in small letters: the same id.
        let plain = TEXT.trim_matches(['{', '}']).to_lowercase();
        assert_eq!(parse_guid(&plain), Ok(DEFAULT_CLSID));
        // Zeros in front of every group stay.
        let zeros = "{00000001-0002-0003-0004-000000000005}";
        assert_eq!(parse_guid(zeros).map(format_guid).as_deref(), Ok(zeros));
    }

    #[test]
    fn what_is_no_class_id_is_refused() {
        for bad in [
            "",
            "{}",
            "IDN Camera",
            // One brace.
            "{6EB55C36-2402-46E0-89C1-D28956A21F23",
            "6EB55C36-2402-46E0-89C1-D28956A21F23}",
            // No hyphens; a digit short; one moved to the next group; a group too many.
            "6EB55C36240246E089C1D28956A21F23",
            "{6EB55C36-2402-46E0-89C1-D28956A21F2}",
            "{6EB55C3-62402-46E0-89C1-D28956A21F23}",
            "{6EB55C36-2402-46E0-89C1-D28956A21F23-0000}",
            // Not hexadecimal; a sign, which a number's reader would take.
            "{6EB55C36-2402-46E0-89C1-D28956A21F2G}",
            "{+EB55C36-2402-46E0-89C1-D28956A21F23}",
            " {6EB55C36-2402-46E0-89C1-D28956A21F23}",
            "{00000000-0000-0000-0000-000000000000}",
        ] {
            assert!(parse_guid(bad).is_err(), "{bad:?} was taken");
        }
    }

    #[test]
    fn names() {
        for good in [DEFAULT_NAME, "Kamera Süd", &"é".repeat(MAX_NAME)] {
            assert_eq!(check_name(good), Ok(()), "{good:?}");
        }
        for bad in ["", "  ", "A\nB", "A\0", &"x".repeat(MAX_NAME + 1)] {
            assert!(check_name(bad).is_err(), "{bad:?} was taken");
        }
    }
}
