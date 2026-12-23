//! What a raw rclone remote ([`crate::Remote::Rclone`]) may say. rclone's connection strings
//! (`:sftp,host=…,user=…:path`, `name,option=…:path`) can also name a folder of this
//! machine, start a program, or set rclone's own options: such a string is refused, read the
//! way rclone reads it.

/// The kinds of remote that are this machine's own disk, or stand for other remotes named in
/// ways not looked into here.
const KINDS: &[&str] = &["local", "alias", "union", "combine", "archive", "cache"];

/// Options refused besides those whose name ends in `command` (which rclone runs): a program
/// in the place of its own SSH, the kind of the remote itself, a list of other remotes, and
/// files of settings that may name a program to run.
const OPTIONS: &[&str] = &[
    "ssh",
    "type",
    "upstreams",
    "shared_credentials_file",
    "config_file",
];

/// How deep a remote may stand in another's options (a `crypt` over an `sftp`).
const DEEPEST: usize = 4;

/// Whether `fs` may be used. (The error repeats nothing of it: a sign-in is inside.)
pub(crate) fn check(fs: &str) -> Result<(), &'static str> {
    check_at(fs, 0)
}

fn check_at(fs: &str, depth: usize) -> Result<(), &'static str> {
    if depth > DEEPEST {
        return Err("fs: too many remotes in one another");
    }
    let (name, options) = parse(fs).ok_or(
        "fs: a remote as rclone writes one (:sftp,host=…,user=…:path), not a folder of this \
         machine (kind folder)",
    )?;
    match name.strip_prefix(':') {
        Some(kind) => {
            // (rclone knows a kind by its name without the spaces too.)
            let plain: String = kind.chars().filter(|c| *c != ' ').collect();
            if !name_ok(kind) || KINDS.contains(&plain.to_lowercase().as_str()) {
                return Err("fs: this kind of remote isn't allowed (a folder: kind folder)");
            }
        }
        // (One letter is a disk of Windows.)
        None if !name_ok(name) || name.chars().count() == 1 => {
            return Err("fs: a remote's name, not a folder of this machine (kind folder)");
        }
        None => {}
    }
    for (option, value) in &options {
        let option = option.to_ascii_lowercase();
        // (With a `.` in it, it would be one of rclone's own options: `global.…`.)
        if option.is_empty()
            || !option
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err("fs: an option's name has letters, digits and _ only");
        }
        if option.ends_with("command") || OPTIONS.contains(&option.as_str()) {
            return Err(
                "fs: an option that starts a program, or names other remotes or a file of \
                 settings, isn't allowed",
            );
        }
        if option == "remote" {
            check_at(value, depth + 1)?;
        }
    }
    Ok(())
}

/// Whether `name` can be a remote's.
fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', ' '])
        && !name.ends_with(' ')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '@' | ' '))
}

/// The remote's name (with the `:` before it, for one given by its kind) and its options, in
/// their order; `None`: a plain path, or nothing rclone could read.
fn parse(fs: &str) -> Option<(&str, Vec<(&str, String)>)> {
    let from = usize::from(fs.starts_with(':'));
    let end = from + fs[from..].find([':', ',', '/', '\\'])?;
    let (name, mut rest) = fs.split_at(end);
    let mut options = Vec::new();
    while let Some(r) = rest.strip_prefix(',') {
        let (option, after) = r.split_at(r.find([',', ':', '='])?);
        let (value, after) = match after.strip_prefix('=') {
            Some(v) => value_of(v)?,
            // (One said alone is on.)
            None => ("true".to_owned(), after),
        };
        options.push((option, value));
        rest = after;
    }
    rest.starts_with(':').then_some((name, options))
}

/// The value at the start of `v`, out of its quotes, and what follows it.
fn value_of(v: &str) -> Option<(String, &str)> {
    let Some(quote) = v.chars().next().filter(|c| matches!(c, '\'' | '"')) else {
        let (value, after) = v.split_at(v.find([',', ':'])?);
        // (A quote inside one that isn't quoted: nothing to be guessed at.)
        return (!value.contains(['\'', '"'])).then(|| (value.to_owned(), after));
    };
    let mut value = String::new();
    let mut rest = &v[1..];
    loop {
        let (part, after) = rest.split_once(quote)?;
        value.push_str(part);
        match after.strip_prefix(quote) {
            // (Twice: one that belongs to the value.)
            Some(more) => {
                value.push(quote);
                rest = more;
            }
            None => return Some((value, after)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_with_its_sign_in_is_taken() {
        for fs in [
            "nas:",
            "nas:a/b",
            "my nas-2.old:a",
            ":sftp:backups",
            ":sftp,host=h.lan,user=u,pass=abc-DEF_1:backups",
            ":sftp,host='h:22',user=\"a,b\",pass='it''s, so':backups",
            ":webdav,url='https://dav.example/x',vendor=other,user=u:",
            ":s3,provider=Other,env_auth:bucket/x",
            ":crypt,remote=':sftp,host=''h.lan'',user=u:enc',password=x:",
        ] {
            assert_eq!(check(fs), Ok(()), "{fs}");
        }
    }

    #[test]
    fn a_folder_of_this_machine_is_refused() {
        for fs in [
            "",
            "backups",
            "/etc",
            "./x:y",
            "a/b:c",
            "C:\\idn",
            "C:/idn",
            "c:",
            "\\\\server\\share",
            ":",
            "::x",
            ":local:/etc",
            ":Local:/etc",
            ":local,copy_links=true:/etc",
            ":alias,remote='/etc':",
            ":union,upstreams='/etc /srv':",
            ":combine,upstreams='a=/etc':",
            ":archive:/srv/x.zip",
            ":crypt,remote=/etc:",
            ":crypt,remote='/etc':",
            ":crypt,remote=':local:/etc':",
            ":crypt,remote=\":chunker,remote=':alias,remote=/etc:':\":",
            "nas,type=local:/etc",
            "nas,remote='/etc':",
        ] {
            assert!(check(fs).is_err(), "{fs}");
        }
    }

    #[test]
    fn an_option_that_starts_a_program_is_refused_however_it_is_hidden() {
        for fs in [
            ":sftp,ssh='touch /tmp/x':",
            ":sftp,host=h,ssh=x:",
            ":sftp,host=h,SSH=x:",
            ":sftp,host='h:',ssh=x:",
            ":sftp,host='it''s:x',ssh=x:",
            ":sftp,host=\"a'b\",ssh=x:",
            ":sftp,host=a'b,ssh=x,c=d':",
            ":webdav,url='http://h',bearer_token_command=x:",
            ":webdav,bearer_token_command:",
            ":sftp,server_command=x:",
            "nas,ssh=x:",
            ":crypt,remote=':sftp,ssh=x:':",
            ":s3,env_auth=true,shared_credentials_file=/srv/x:b",
            ":sftp,global.password_command=x:",
            ":sftp,global.metadata_mapper=x:",
            ":sftp,override.metadata_mapper=x:",
            "--config=/srv/x:",
            // Not to be read at all: an open quote, text after a quote, no end.
            ":sftp,host='h:",
            ":sftp,host='h'x:",
            ":sftp,host=h",
            ":sftp,=x:",
            ":sftp,:",
        ] {
            assert!(check(fs).is_err(), "{fs}");
        }
        let deep = (0..10).fold("nas:".to_owned(), |r, _| {
            format!(":crypt,remote='{}':", r.replace('\'', "''"))
        });
        assert!(check(&deep).is_err());
    }

    #[test]
    fn an_error_repeats_nothing_of_the_string() {
        for fs in [
            ":sftp,pass=hunter2hunter2,ssh=x:",
            ":sftp,pass=a,hunter2hunter2!:",
            "hunter2hunter2",
        ] {
            assert!(!check(fs).unwrap_err().contains("hunter2"), "{fs}");
        }
    }
}
