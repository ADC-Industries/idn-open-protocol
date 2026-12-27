//! The little of XML a store's answers need: the text of an element, and names escaped.

/// The text of the first `<name>…</name>` in `xml`.
pub(super) fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    block(xml, name).map(|(inner, _)| inner)
}

/// The text of the first `<name>…</name>` in `xml`, and what follows it.
pub(super) fn block<'a>(xml: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some((&xml[start..end], &xml[end + close.len()..]))
}

/// XML text with its entities as the characters they stand for: the five named ones and
/// numeric ones (`&#39;`, `&#x27;`), each read once (`&amp;#39;` is the text `&#39;`).
/// What isn't one is left as it is.
pub(super) fn unescape(s: &str) -> String {
    /// The longest entity looked for, between its `&` and `;`.
    const LONGEST: usize = 10;
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let end = rest.bytes().take(LONGEST + 1).position(|b| b == b';');
        match end.and_then(|n| Some((entity(&rest[..n])?, n))) {
            Some((c, n)) => {
                out.push(c);
                rest = &rest[n + 1..];
            }
            None => out.push('&'),
        }
    }
    out.push_str(rest);
    out
}

/// The character the entity `name` (what is between `&` and `;`) stands for.
fn entity(name: &str) -> Option<char> {
    match name {
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "amp" => Some('&'),
        _ => {
            let n = name.strip_prefix('#')?;
            let (digits, radix) = match n.strip_prefix(['x', 'X']) {
                Some(hex) => (hex, 16),
                None => (n, 10),
            };
            // (Digits alone: `from_str_radix` takes a sign too.)
            if !digits.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            char::from_u32(u32::from_str_radix(digits, radix).ok()?)
        }
    }
}

pub(super) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
