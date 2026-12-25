//! A source's full name, `HOST (name)` (§5.1.1): made and split here alone.

/// The full name a source called `name` on machine `host` has on the network:
/// `HOST (name)`, the host in capitals, `name` as it is. Receivers have one of the same
/// form. Its length isn't checked here ([`MAX_FULL_NAME`](crate::api::MAX_FULL_NAME)).
pub fn full_name(host: &str, name: &str) -> String {
    format!("{} ({name})", host.to_uppercase())
}

/// A full name's host and name: `STUDIO (Camera 1 (wide))` is `STUDIO` and
/// `Camera 1 (wide)`. The host ends at the first `" ("` (it may have spaces, no such
/// bracket) and the name at the last character, a `)`; both exactly as written, their
/// case and spaces too. `None` for anything else: an address, no host, a name that is
/// empty or only spaces, something after the bracket.
pub fn split_full_name(full: &str) -> Option<(&str, &str)> {
    let (host, rest) = full.split_once(" (")?;
    let name = rest.strip_suffix(')')?;
    (!host.trim().is_empty() && !name.trim().is_empty()).then_some((host, name))
}

/// The name of an extra source of a program, beside its main one: `<program> <what>`, on
/// the network `HOST (<program> <what>)` (`BOOTH (Switcher Preview)`, `BOOTH (Mixer IEM)`).
/// No brackets of its own, which a program that splits names at brackets takes wrongly.
pub fn extra_source_name(program: &str, what: &str) -> String {
    format!("{program} {what}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_name_is_made() {
        assert_eq!(full_name("church-pc", "Program"), "CHURCH-PC (Program)");
        // The name as it is: its case, brackets and spaces.
        assert_eq!(full_name("PC", "Cam 1 (wide)"), "PC (Cam 1 (wide))");
        assert_eq!(full_name("Stage pc", " x "), "STAGE PC ( x )");
        assert_eq!(full_name("büro", "ß"), "BÜRO (ß)");
        assert_eq!(full_name("PC", ""), "PC ()");
    }

    #[test]
    fn a_full_name_is_split() {
        let s = split_full_name;
        assert_eq!(s("SND (LAB)"), Some(("SND", "LAB")));
        // Brackets in the name, matched or not.
        assert_eq!(s("PC (Cam 1 (wide))"), Some(("PC", "Cam 1 (wide)")));
        assert_eq!(s("PC ((a) (b))"), Some(("PC", "(a) (b)")));
        assert_eq!(s("PC (a) b)"), Some(("PC", "a) b")));
        // A host with spaces; case and the name's own spaces kept.
        assert_eq!(s("Stage PC (Mixer)"), Some(("Stage PC", "Mixer")));
        assert_eq!(s("PC ( x )"), Some(("PC", " x ")));
        // Not a full name.
        for other in [
            "",
            "PC",
            "10.0.0.5:5961",
            "PC (Cam",
            "PC(Cam)",
            "PC (Cam) ",
            "PC ()",
            "PC (  )",
            " (Cam)",
        ] {
            assert_eq!(s(other), None, "{other:?}");
        }
    }

    #[test]
    fn what_is_made_is_split_the_same() {
        for (host, name) in [
            ("PC", "Program"),
            ("STAGE PC", "Cam (wide)"),
            ("PC", ")("),
            ("PC", " (x"),
        ] {
            assert_eq!(split_full_name(&full_name(host, name)), Some((host, name)));
        }
    }

    #[test]
    fn an_extra_source_has_no_brackets_of_its_own() {
        let name = extra_source_name("Switcher", "Preview");
        assert_eq!(full_name("booth", &name), "BOOTH (Switcher Preview)");
    }
}
