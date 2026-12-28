//! The program's one-shot commands (`backup`, `restore`, `admin-password`, `tokens`,
//! `revoke-token`, `restore-snapshot`): each run, its lines said, its exit code.

use super::*;

/// `backup FILE` and `restore FILE …`: a folder command's path and flags, or its usage.
pub(super) fn backup_or_restore_command(cmd: &str, rest: &[String]) -> ExitCode {
    let (usage, allowed) = if cmd == "backup" {
        ("backup FILE", NO_FLAGS)
    } else {
        (
            "restore FILE [--replace] [--keep-api-keys] [--keep-login-tokens]",
            RESTORE_FLAGS,
        )
    };
    let Some((file, flags)) = path_and_flags(rest, allowed) else {
        eprintln!("{NAME}: {usage}");
        return ExitCode::FAILURE;
    };
    let replace = flags.contains(&"--replace");
    let keep_keys = flags.contains(&"--keep-api-keys");
    let keep_logins = flags.contains(&"--keep-login-tokens");
    match backup_or_restore(cmd == "backup", file, replace, keep_keys, keep_logins) {
        Ok(m) => {
            println!("{m}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            fatal(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// `admin-password [--keep-tokens | --remove-tokens | --revoke-tokens ID,ID…]`: the site
/// password set, and what is done with the administrator's tokens.
pub(super) fn admin_password_command(rest: &[String]) -> ExitCode {
    let Some((keep, remove, revoke)) = admin_password_flags(rest) else {
        eprintln!(
            "{NAME}: admin-password [--keep-tokens | --remove-tokens | \
             --revoke-tokens ID,ID…]"
        );
        return ExitCode::FAILURE;
    };
    if revoke.as_ref().is_some_and(Vec::is_empty) {
        eprintln!("{NAME}: --revoke-tokens ID,ID… (the ids `tokens --user admin` lists)");
        return ExitCode::FAILURE;
    }
    if keep && remove {
        eprintln!("{NAME}: --keep-tokens or --remove-tokens, not both");
        return ExitCode::FAILURE;
    }
    if remove && revoke.is_some() {
        eprintln!(
            "{NAME}: --revoke-tokens or --remove-tokens, not both (--remove-tokens \
             withdraws them all)"
        );
        return ExitCode::FAILURE;
    }
    let pw = idn_site_manager::env_site_password()
        .or_else(|| {
            let mut l = String::new();
            std::io::stdin().read_line(&mut l).ok()?;
            Some(l.trim_end_matches(['\r', '\n']).to_owned())
        })
        .unwrap_or_default();
    let data = data_dir();
    // The administrator's tokens: kept unless asked otherwise;
    // the ones named or chosen revoked, each checked before anything is written.
    let choice = if remove {
        Ok(TokensChoice::Remove)
    } else if let Some(ids) = &revoke {
        idn_site_manager::chosen_tokens(&data, ids, Some(idn_site_manager::users::ADMIN))
            .map(TokensChoice::Revoke)
    } else if keep {
        Ok(TokensChoice::Keep)
    } else {
        tokens_choice_asked(&data)
    };
    let choice = match choice {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{NAME}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let r = std::fs::create_dir_all(&data).and_then(|_| match &choice {
        TokensChoice::Keep => idn_site_manager::set_password_choosing(&data, &pw, true),
        TokensChoice::Remove => idn_site_manager::set_password_choosing(&data, &pw, false),
        TokensChoice::Revoke(picks) => idn_site_manager::set_password_revoking(&data, &pw, picks),
    });
    match r {
        Ok(()) => {
            println!(
                "the administrator password is set; the administrator's tokens are {}",
                match &choice {
                    TokensChoice::Keep => "kept".to_owned(),
                    TokensChoice::Remove => {
                        "withdrawn (by the running Site Manager within 5 seconds, else \
                         at its next start)"
                            .to_owned()
                    }
                    TokensChoice::Revoke(picks) => format!(
                        "kept but {} revoked {} ({})",
                        picks.len(),
                        revoked_when(),
                        picks
                            .iter()
                            .map(|t| t.jti.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                }
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{NAME}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `tokens [--user NAME]`: the live login tokens listed.
pub(super) fn tokens_command(rest: &[String]) -> ExitCode {
    let user = match rest {
        [] => None,
        [flag, name] if flag == "--user" => Some(name.as_str()),
        [flag] if flag.starts_with("--user=") => Some(flag.trim_start_matches("--user=")),
        _ => {
            eprintln!("{NAME}: tokens [--user NAME]");
            return ExitCode::FAILURE;
        }
    };
    match idn_site_manager::live_tokens_stopped(&data_dir(), user) {
        Ok(live) if live.is_empty() => {
            println!(
                "no live login tokens{}",
                user.map(|u| format!(" of {u}")).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Ok(live) => {
            for l in idn_site_manager::token_lines(&live, false) {
                println!("{l}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            fatal(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// `revoke-token ID [ID…]`: the login tokens marked for revoking.
pub(super) fn revoke_token_command(ids: &[String]) -> ExitCode {
    let ids = token_ids(ids);
    if ids.is_empty() {
        eprintln!("{NAME}: revoke-token ID [ID…] (the ids `tokens` lists)");
        return ExitCode::FAILURE;
    }
    match idn_site_manager::revoke_tokens_stopped(&data_dir(), &ids, None) {
        Ok(picks) => {
            for l in idn_site_manager::token_lines(&picks, false) {
                println!("{l}");
            }
            println!(
                "{} login token(s) marked: revoked {}, before anything is served \
                 (every machine refuses them from then on)",
                picks.len(),
                revoked_when()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            fatal(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// `restore-snapshot DIR …`: a snapshot's files put in the folder.
pub(super) fn restore_snapshot_command(rest: &[String]) -> ExitCode {
    let Some((dir, flags)) = path_and_flags(rest, RESTORE_FLAGS) else {
        eprintln!(
            "{NAME}: restore-snapshot DIR [--replace] [--keep-api-keys] \
             [--keep-login-tokens]"
        );
        return ExitCode::FAILURE;
    };
    let replace = flags.contains(&"--replace");
    let keep_keys = flags.contains(&"--keep-api-keys");
    let keep_logins = flags.contains(&"--keep-login-tokens");
    let data = data_dir();
    match folder_commands_only_on_redb("restore-snapshot").and_then(|()| {
        let keep_keys = idn_site_manager::keep_api_keys_asked(keep_keys);
        let keep_logins = idn_site_manager::keep_login_tokens_asked(keep_logins);
        // (Marked as being restored until the end: cut off before, the folder doesn't start
        // as a site with half of this done.)
        let done = idn_site_manager::link::server::sidecar::put_snapshot(
            std::path::Path::new(dir),
            &data,
            replace,
            &idn_site_manager::restore_note(keep_keys, keep_logins),
        )?;
        let off = if keep_keys {
            0
        } else {
            idn_site_manager::switch_off_api_keys(&data)?
        };
        if !keep_logins {
            idn_site_manager::mark_logins_off(&data)?;
        }
        // Restored by root into a service's folder: the files (the marks too)
        // belong to the folder's owner, so the service can open them, as `restore`
        // gives them.
        #[cfg(unix)]
        same_owner_as_dir(&data)?;
        idn_site_manager::restore_ends(&data)?;
        Ok((done, off, !keep_logins))
    }) {
        Ok((done, off, logins_off)) => {
            println!(
                "restored {} files of {dir} into {}",
                done.files,
                data.display()
            );
            for line in done.said() {
                println!("{line}");
            }
            if logins_off {
                println!(
                    "its login tokens are switched off at the next start (people sign in again)"
                );
            }
            if off > 0 {
                println!("its {off} API keys switched off (make new ones)");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            fatal(&e.to_string());
            ExitCode::FAILURE
        }
    }
}
