//! What a job leaves out ([`Filter`]): its rules, written as rclone writes exclude
//! rules, read by this crate's own code; and the files gone from its folder on purpose.

use idn_rclone::place::Entry;

/// A job's exclude rules. A rule is a path pattern, parts separated by `/`:
/// - one that starts with `/` is matched from the top of the folder copied; any other at
///   any depth (`*.part` anywhere, `cache/x` at the end of any path);
/// - `*` is any run of characters within one name, `**` any run across names, `?` one
///   character of a name;
/// - `[abc]`, `[a-z]` one of those characters (`[!…]` or `[^…]`: none of them),
///   `{one,two}` any of the alternatives;
/// - `\` before a character takes it as itself;
/// - a rule ending in `/` is everything in that folder.
///
/// A rule that can't be read (a `[` or `{` never closed) matches nothing.
#[derive(Debug, Clone, Default)]
pub(crate) struct Filter {
    rules: Vec<Rule>,
    in_bucket: Vec<Entry>,
}

#[derive(Debug, Clone)]
struct Rule {
    /// Matched from the top only.
    anchored: bool,
    tokens: Vec<Token>,
    /// For a rule that is a plain path and then `/**`: that path, a folder left out
    /// whole.
    folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Char(char),
    /// `?`
    One,
    /// `*`
    Run,
    /// `**`
    Deep,
    Class {
        not: bool,
        ranges: Vec<(char, char)>,
    },
    Any(Vec<Vec<Token>>),
}

impl Filter {
    /// The rules `rules`.
    pub(crate) fn new<S: AsRef<str>>(rules: &[S]) -> Filter {
        Filter {
            rules: rules.iter().filter_map(|r| rule(r.as_ref())).collect(),
            in_bucket: Vec::new(),
        }
    }

    /// With the files `files` known to be gone from the folder on purpose, each as it was
    /// there: a library's whose bytes are in its bucket alone. They go from the copy as any
    /// deleted file does, but aren't taken for lost ([`super::held_back`]).
    pub(crate) fn with_in_bucket(mut self, files: Vec<Entry>) -> Filter {
        self.in_bucket = files;
        self
    }

    /// The files gone on purpose ([`with_in_bucket`](Self::with_in_bucket)).
    pub(crate) fn in_bucket(&self) -> &[Entry] {
        &self.in_bucket
    }

    /// Whether the file at `path` (from the top of the folder copied, no `/` in front)
    /// is left out.
    pub(crate) fn excludes(&self, path: &str) -> bool {
        let chars: Vec<char> = path.chars().collect();
        self.rules.iter().any(|r| {
            if r.anchored {
                matches(&r.tokens, &chars)
            } else {
                // (At the top, or after any `/`.)
                (0..chars.len())
                    .filter(|i| *i == 0 || chars[i - 1] == '/')
                    .any(|i| matches(&r.tokens, &chars[i..]))
            }
        })
    }

    /// Whether everything in the folder at `path` is left out by one rule (the folder
    /// then needn't be read). `false` says nothing about its files.
    pub(crate) fn excludes_folder(&self, path: &str) -> bool {
        self.rules.iter().any(|r| {
            r.folder
                .as_deref()
                .is_some_and(|f| path == f || path.starts_with(&format!("{f}/")))
        })
    }
}

fn rule(text: &str) -> Option<Rule> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let anchored = text.starts_with('/');
    let mut body = text.trim_start_matches('/').to_owned();
    if body.ends_with('/') {
        body.push_str("**");
    }
    let chars: Vec<char> = body.chars().collect();
    let (tokens, end) = tokens(&chars, 0, false)?;
    if end != chars.len() || tokens.is_empty() {
        return None;
    }
    // A plain path and then `/**`.
    let folder = (anchored && tokens.len() >= 3 && tokens[tokens.len() - 1] == Token::Deep)
        .then(|| &tokens[..tokens.len() - 1])
        .filter(|head| head.last() == Some(&Token::Char('/')))
        .and_then(|head| {
            head[..head.len() - 1]
                .iter()
                .map(|t| match t {
                    Token::Char(c) => Some(*c),
                    _ => None,
                })
                .collect::<Option<String>>()
        });
    Some(Rule {
        anchored,
        tokens,
        folder,
    })
}

/// The tokens of `c` from `at`: to its end, or (`inner`, inside `{…}`) to the `,` or `}`
/// that ends this alternative. With them, where reading stopped.
fn tokens(c: &[char], mut at: usize, inner: bool) -> Option<(Vec<Token>, usize)> {
    let mut out = Vec::new();
    while at < c.len() {
        match c[at] {
            ',' | '}' if inner => return Some((out, at)),
            '\\' => {
                out.push(Token::Char(*c.get(at + 1)?));
                at += 2;
            }
            '?' => {
                out.push(Token::One);
                at += 1;
            }
            '*' => {
                if c.get(at + 1) == Some(&'*') {
                    out.push(Token::Deep);
                    at += 2;
                } else {
                    out.push(Token::Run);
                    at += 1;
                }
            }
            '[' => {
                let mut i = at + 1;
                let not = matches!(c.get(i), Some('!' | '^'));
                if not {
                    i += 1;
                }
                let mut ranges = Vec::new();
                loop {
                    let mut a = *c.get(i)?;
                    if a == ']' && !ranges.is_empty() {
                        i += 1;
                        break;
                    }
                    if a == '\\' {
                        i += 1;
                        a = *c.get(i)?;
                    }
                    if c.get(i + 1) == Some(&'-') && c.get(i + 2).is_some_and(|z| *z != ']') {
                        ranges.push((a, c[i + 2]));
                        i += 3;
                    } else {
                        ranges.push((a, a));
                        i += 1;
                    }
                }
                out.push(Token::Class { not, ranges });
                at = i;
            }
            '{' => {
                let mut alts = Vec::new();
                let mut i = at + 1;
                loop {
                    let (alt, end) = tokens(c, i, true)?;
                    alts.push(alt);
                    match c.get(end)? {
                        ',' => i = end + 1,
                        _ => {
                            i = end + 1;
                            break;
                        }
                    }
                }
                out.push(Token::Any(alts));
                at = i;
            }
            ch => {
                out.push(Token::Char(ch));
                at += 1;
            }
        }
    }
    if inner { None } else { Some((out, at)) }
}

/// Whether `t` matches the whole of `s`.
fn matches(t: &[Token], s: &[char]) -> bool {
    let Some((first, rest)) = t.split_first() else {
        return s.is_empty();
    };
    match first {
        Token::Char(c) => s.first() == Some(c) && matches(rest, &s[1..]),
        Token::One => s.first().is_some_and(|c| *c != '/') && matches(rest, &s[1..]),
        Token::Class { not, ranges } => {
            s.first()
                .is_some_and(|c| *c != '/' && ranges.iter().any(|(a, z)| a <= c && c <= z) != *not)
                && matches(rest, &s[1..])
        }
        Token::Run => {
            let most = s.iter().position(|c| *c == '/').unwrap_or(s.len());
            (0..=most).any(|n| matches(rest, &s[n..]))
        }
        Token::Deep => (0..=s.len()).any(|n| matches(rest, &s[n..])),
        Token::Any(alts) => alts.iter().any(|a| {
            let mut whole = a.clone();
            whole.extend_from_slice(rest);
            matches(&whole, s)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(rules: &[&str]) -> Filter {
        Filter::new(rules)
    }

    #[test]
    fn a_rule_from_the_top_matches_there_only() {
        let x = f(&["/.library/trash/**"]);
        assert!(x.excludes(".library/trash/a.jpg"));
        assert!(x.excludes(".library/trash/deep/er/a.jpg"));
        assert!(!x.excludes("songs/.library/trash/a.jpg"));
        assert!(!x.excludes(".library/trashcan/a.jpg"));
        assert!(!x.excludes(".library/index.json"));
        let x = f(&["/.library/cloud.key"]);
        assert!(x.excludes(".library/cloud.key"));
        assert!(!x.excludes("a/.library/cloud.key"));
    }

    #[test]
    fn a_rule_without_a_slash_in_front_matches_at_any_depth() {
        let x = f(&["*.part", "cache/x"]);
        assert!(x.excludes("a.part"));
        assert!(x.excludes("deep/down/a.part"));
        assert!(!x.excludes("a.partial"));
        assert!(!x.excludes("a.part/b"));
        assert!(x.excludes("cache/x"));
        assert!(x.excludes("a/cache/x"));
        assert!(!x.excludes("a/mycache/x"));
    }

    #[test]
    fn a_star_stays_in_one_name_two_cross_names() {
        let x = f(&["/Recordings/*/edit.*.lock"]);
        assert!(x.excludes("Recordings/Sunday/edit.3.lock"));
        assert!(!x.excludes("Recordings/Sunday/takes/edit.3.lock"));
        assert!(!x.excludes("Recordings/edit.3.lock"));
        let x = f(&["/a/**/z"]);
        assert!(x.excludes("a/b/c/z"));
        assert!(x.excludes("a/b/z"));
        assert!(!x.excludes("a/b/zz"));
    }

    #[test]
    fn an_escaped_character_is_itself() {
        let x = f(&[r"/Recordings/Take \[1\] \*live\*/**"]);
        assert!(x.excludes("Recordings/Take [1] *live*/t1.wav"));
        assert!(!x.excludes("Recordings/Take 1 xlivex/t1.wav"));
        assert!(x.excludes_folder("Recordings/Take [1] *live*"));
    }

    #[test]
    fn classes_one_character_and_alternatives() {
        let x = f(&["*.[jJ]p?g", "*.{tmp,crdownload}", "[!a-c]x"]);
        assert!(x.excludes("p/a.jpeg"));
        assert!(x.excludes("a.Jpxg"));
        assert!(!x.excludes("a.jpg"));
        assert!(x.excludes("b.tmp"));
        assert!(x.excludes("d/b.crdownload"));
        assert!(!x.excludes("b.tmpx"));
        assert!(x.excludes("dx"));
        assert!(!x.excludes("ax"));
    }

    #[test]
    fn a_folder_left_out_whole_is_known_without_reading_it() {
        let x = f(&["/.library/trash/**", "/old/", "*.part", "/a/*/**"]);
        assert!(x.excludes_folder(".library/trash"));
        assert!(x.excludes_folder(".library/trash/2024"));
        assert!(!x.excludes_folder(".library"));
        assert!(!x.excludes_folder(".library/trashcan"));
        assert!(x.excludes_folder("old"));
        assert!(x.excludes("old/a/b"));
        // (Not a plain path: its files are still each left out.)
        assert!(!x.excludes_folder("a/b"));
        assert!(x.excludes("a/b/c"));
    }

    #[test]
    fn a_rule_that_cant_be_read_matches_nothing() {
        let x = f(&["[abc", "{a,b", "", "  "]);
        assert!(!x.excludes("a"));
        assert!(!x.excludes("[abc"));
    }
}
