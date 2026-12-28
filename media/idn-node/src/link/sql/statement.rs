//! The read-only check: one SELECT or WITH statement, and its `?` placeholders.
//!
//! The text is read as the server will read it ([`Dialect`]): where a comment or a string
//! ends differs between them, and a write could hide in what one takes for text and another
//! runs. Which server it is isn't always known: the statement then must pass as each of
//! them would read it. The worker asks the server itself and checks once more
//! ([`db`](super::db)).

// ---------------------------------------------------------------------------------------
// The read-only check.

/// Words that can change data, the schema or the server, or reach outside the database.
const WRITES: &[&str] = &[
    // Statements that write, change the schema or the server, or run code (SQL Server's
    // words; not function or likely column names such as REPLACE or LOAD: the rollback
    // and the account's rights cover the rest).
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "INTO",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "DENY",
    "EXEC",
    "EXECUTE",
    "BACKUP",
    "RESTORE",
    "DBCC",
    "SHUTDOWN",
    "KILL",
    "RECONFIGURE",
    "BULK",
    "OPENROWSET",
    "OPENDATASOURCE",
    "OPENQUERY",
    "OPENXML",
    "WAITFOR",
    "USE",
    "SET",
    "DECLARE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
];

/// Whose SQL a connection's is, as far as the check needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Mssql,
    Postgres,
    /// MySQL and MariaDB.
    Mysql,
    /// Another, or not known.
    Other,
}

impl Dialect {
    /// By a name: the setting `dialect`, an ODBC driver's or a server's own.
    pub fn named(name: &str) -> Dialect {
        let n = name.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
        if has(&["sql server", "mssql"]) {
            Dialect::Mssql
        } else if has(&["postgres", "psqlodbc"]) {
            Dialect::Postgres
        } else if has(&["mysql", "mariadb"]) {
            Dialect::Mysql
        } else {
            Dialect::Other
        }
    }

    /// How it may read a text: the one way, or each when it isn't known.
    fn readings(self) -> &'static [Reading] {
        match self {
            Dialect::Mssql => &[MSSQL],
            Dialect::Postgres => &[POSTGRES],
            Dialect::Mysql => &[MYSQL],
            Dialect::Other => &[PLAIN, MSSQL, POSTGRES, MYSQL],
        }
    }

    /// What makes the transactions of a connection to this server refuse writes: run once
    /// on the connection, and first in each transaction. Empty where the server has no such
    /// thing (SQL Server).
    #[cfg_attr(not(any(windows, feature = "odbc")), allow(dead_code))]
    pub(super) fn read_only_first(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Dialect::Postgres => (
                &["SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"],
                &["SET TRANSACTION READ ONLY"],
            ),
            Dialect::Mysql => (&["SET SESSION TRANSACTION READ ONLY"], &[]),
            Dialect::Mssql | Dialect::Other => (&[], &[]),
        }
    }
}

/// Where a server's SQL differs in what is a comment, a string or a name.
#[derive(Debug, Clone, Copy)]
struct Reading {
    /// A `/*` in a comment opens another one.
    nested: bool,
    /// `$$…$$` and `$tag$…$tag$` are strings, in `E'…'` a backslash escapes, and every
    /// character outside ASCII is a letter.
    postgres: bool,
    /// `[…]` is a quoted name.
    brackets: bool,
    /// `` `…` `` is a quoted name.
    ticks: bool,
    /// `--` opens a comment only before a space or the end.
    dash_space: bool,
}

const PLAIN: Reading = Reading {
    nested: false,
    postgres: false,
    brackets: true,
    ticks: true,
    dash_space: false,
};
const MSSQL: Reading = Reading {
    nested: true,
    postgres: false,
    brackets: true,
    ticks: false,
    dash_space: false,
};
const POSTGRES: Reading = Reading {
    nested: true,
    postgres: true,
    brackets: false,
    ticks: false,
    dash_space: false,
};
const MYSQL: Reading = Reading {
    nested: false,
    postgres: false,
    brackets: false,
    ticks: true,
    dash_space: true,
};

const BACKSLASH: &str =
    "backslashes aren't allowed in a read-only query (but in PostgreSQL's E'…')";

/// A text's words and punctuation outside strings, quoted names and comments.
#[derive(Default)]
struct Tokens {
    words: Vec<String>,
    /// (A string or a quoted name is one `'`.)
    punct: Vec<char>,
    /// The word being read.
    word: String,
    /// A `;` came, and something after it.
    ended: bool,
    more: bool,
}

impl Tokens {
    fn end_word(&mut self) {
        if !self.word.is_empty() {
            self.more |= self.ended;
            self.words.push(self.word.to_ascii_uppercase());
            self.word.clear();
        }
    }

    fn punct(&mut self, c: char) {
        self.end_word();
        self.more |= self.ended;
        self.ended |= c == ';';
        self.punct.push(c);
    }
}

/// Splits SQL into its words and punctuation outside strings, quoted names and comments, as
/// `r` reads it. An error for what doesn't end, or can't be told for certain.
fn tokens(sql: &str, r: Reading) -> Result<Tokens, String> {
    let mut t = Tokens::default();
    let c: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        match ch {
            '\'' | '"' => {
                // (`E` right before it, a word of its own.)
                let escapes = r.postgres && ch == '\'' && t.word.eq_ignore_ascii_case("e");
                if escapes {
                    t.word.clear();
                }
                t.punct('\'');
                i = quoted(&c, i + 1, ch, escapes, r.postgres && ch == '\'')?;
            }
            '[' if r.brackets => {
                t.punct('\'');
                i = quoted(&c, i + 1, ']', false, false)?;
            }
            '`' if r.ticks => {
                t.punct('\'');
                i = quoted(&c, i + 1, '`', false, false)?;
            }
            '-' if next == Some('-')
                && (!r.dash_space
                    || c.get(i + 2)
                        .is_none_or(|x| x.is_whitespace() || x.is_control())) =>
            {
                t.end_word();
                while i < c.len() && c[i] != '\n' {
                    // (Some servers end the comment there, some don't.)
                    if c[i] == '\r' && c.get(i + 1).is_some_and(|x| *x != '\n') {
                        return Err("a line of a `--` comment must end in a line feed".into());
                    }
                    i += 1;
                }
            }
            '/' if next == Some('*') => {
                t.end_word();
                i = after_comment(&c, i + 2, r.nested)?;
            }
            '$' if r.postgres
                && !t
                    .word
                    .starts_with(|f: char| f != '$' && !f.is_ascii_digit()) =>
            {
                // (Within a name it is a letter; after a number it may open a string or not,
                // by the server's version.)
                if !t.word.is_empty() {
                    return Err("a `$` right after a number isn't allowed".into());
                }
                if next.is_some_and(|n| n.is_ascii_digit()) {
                    t.word.push(ch); // a parameter
                    i += 1;
                    continue;
                }
                let n = dollar_tag(&c[i..]).ok_or("a `$` that opens no string")?;
                let (tag, rest) = c[i..].split_at(n);
                let end = rest
                    .windows(n)
                    .position(|w| w == tag)
                    .ok_or("a string isn't closed")?;
                t.punct('\'');
                i += n + end + n;
            }
            '#' => {
                return Err("`#` (a comment in MySQL) isn't allowed in a read-only query".into());
            }
            '\\' => return Err(BACKSLASH.into()),
            _ if word_char(ch, r) => {
                t.word.push(ch);
                i += 1;
            }
            _ => {
                if ch.is_whitespace() {
                    t.end_word();
                } else {
                    t.punct(ch);
                }
                i += 1;
            }
        }
    }
    t.end_word();
    Ok(t)
}

fn word_char(c: char, r: Reading) -> bool {
    if r.postgres {
        c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii()
    } else {
        c.is_alphanumeric() || "_@$".contains(c)
    }
}

/// Where what follows a string or a quoted name begins, its inside beginning at `i`: after
/// the `close` that isn't doubled. `escapes`: a backslash takes the next character with it;
/// `plain_only`: without that, one isn't allowed (whether it escapes is the server's setting).
fn quoted(
    c: &[char],
    mut i: usize,
    close: char,
    escapes: bool,
    plain_only: bool,
) -> Result<usize, String> {
    while let Some(&ch) = c.get(i) {
        if ch == '\\' && escapes {
            i += 2;
        } else if ch == '\\' && plain_only {
            return Err(BACKSLASH.into());
        } else if ch != close {
            i += 1;
        } else if c.get(i + 1) == Some(&close) {
            i += 2; // a doubled quote is one quote inside
        } else {
            return Ok(i + 1);
        }
    }
    Err("a string or a quoted name isn't closed".into())
}

/// Where what follows a comment begins, its inside beginning at `i`.
fn after_comment(c: &[char], mut i: usize, nested: bool) -> Result<usize, String> {
    let mut depth = 1;
    while depth > 0 {
        match (c.get(i), c.get(i + 1)) {
            (Some('*'), Some('/')) => {
                depth -= 1;
                i += 2;
            }
            (Some('/'), Some('*')) if nested => {
                depth += 1;
                i += 2;
            }
            (Some(_), _) => i += 1,
            (None, _) => return Err("a comment isn't closed".into()),
        }
    }
    Ok(i)
}

/// The length of the `$$` or `$tag$` that `c` begins with.
fn dollar_tag(c: &[char]) -> Option<usize> {
    let letter = |x: &char| x.is_ascii_alphabetic() || *x == '_' || !x.is_ascii();
    let mut n = 1;
    if c.get(n).is_some_and(letter) {
        while c.get(n).is_some_and(|x| letter(x) || x.is_ascii_digit()) {
            n += 1;
        }
    }
    (c.get(n) == Some(&'$')).then_some(n + 1)
}

/// One statement that only reads, for a server of `dialect`: it starts with SELECT or WITH
/// (so it is none that ends or changes the transaction it runs in), has nothing after a `;`,
/// and none of the words that write, change the schema or reach outside the database
/// (outside strings, quoted names and comments). The database account's own rights are
/// the real boundary; this keeps a mistake in the settings from ever writing.
pub fn read_only(sql: &str, dialect: Dialect) -> Result<(), String> {
    // MySQL's dialect reads more as code than this does: `/*! … */` runs, `#` starts a
    // comment, `\'` doesn't end a string; with them a write could hide in what looks
    // like a comment or a string here. Refused. (So is a zero byte, at which a driver may
    // cut the text.)
    if sql.contains("/*!") || sql.contains("/*M!") || sql.contains("/*m!") {
        return Err("`/*!` isn't allowed in a read-only query".into());
    }
    if sql.contains('\0') {
        return Err("a zero byte isn't allowed in a query".into());
    }
    if dialect != Dialect::Postgres && sql.contains('\\') {
        return Err(BACKSLASH.into());
    }
    for r in dialect.readings() {
        reads_only(&tokens(sql, *r)?)?;
    }
    Ok(())
}

fn reads_only(t: &Tokens) -> Result<(), String> {
    match t.words.first().map(String::as_str) {
        Some("SELECT" | "WITH") => {}
        _ => return Err("a query must start with SELECT or WITH".into()),
    }
    if t.more {
        return Err("one statement only (something follows a `;`)".into());
    }
    for w in &t.words {
        if WRITES.contains(&w.as_str()) || w.starts_with("XP_") || w.starts_with("SP_") {
            return Err(format!("`{w}` isn't allowed in a read-only query"));
        }
    }
    Ok(())
}

/// The number of `?` placeholders outside strings and comments (0 for a text the check
/// refuses).
pub(super) fn placeholders(sql: &str, dialect: Dialect) -> usize {
    tokens(sql, dialect.readings()[0])
        .map(|t| t.punct.iter().filter(|&&c| c == '?').count())
        .unwrap_or(0)
}
