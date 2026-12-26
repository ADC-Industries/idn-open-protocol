//! idn-release: makes and checks the signed releases a Site Manager delivers (G10,
//! idn-site-manager.md §SM.9): a carrying application's (the program that installs IDN on
//! a machine; IDN makes none of its own), with the signing key on a YubiKey or in a file.
//! The carrier registers the key's public half on each machine (`idn-node update carrier
//! PRODUCT --key HEX`, as `pubkey` prints it).

mod card;

use idn_common::hex::{hex, unhex};
use idn_open_protocol::cli::Args;
use idn_open_protocol::release;
use std::path::PathBuf;

/// A PIN typed without showing it (or from the environment variable, for scripts).
fn pin(prompt: &str, var: &str) -> String {
    if !var.is_empty()
        && let Some(p) = idn_common::switches::value(var)
    {
        return p;
    }
    rpassword::prompt_password(prompt).unwrap_or_else(|e| fail(&format!("reading the PIN: {e}")))
}

const USAGE: &str = "usage: idn-release card-status [--card IDENT]
       idn-release card-pins [--card IDENT]
       idn-release card-keygen [--card IDENT]
       idn-release make (--card [IDENT] | --key KEYFILE) --product NAME[@beta] --version VERSION
                        [--notes TEXT] --package PLATFORM=FILE [--package …] OUT.idnrelease
       idn-release show FILE.idnrelease --key HEX
       idn-release keygen KEYFILE [--no-passphrase]
       idn-release pubkey (--card [IDENT] | --key KEYFILE)

  card-status lists the YubiKeys (OpenPGP cards) plugged in and their signing keys.
  card-pins changes the YubiKey's PIN (6+ characters) and admin PIN (8+): do it first,
  away from the factory 123456 and 12345678.
  card-keygen makes a new signing key on the YubiKey (Ed25519; it never leaves the key;
  each signature needs its PIN and a touch) and prints its public key for
  the carriers' registrations: asks for the YubiKey's admin PIN (IDN_CARD_ADMIN_PIN). make
  signs the carrying application's packages (PLATFORM: windows-x86_64, linux-x86_64, …;
  each its installer or package, handed to the carrier's install command as {package})
  into one release file of product NAME (the application's name: a-z, 0-9 and -; the
  name it registers with; @beta: on the beta track), on the YubiKey (asks for its PIN,
  IDN_CARD_PIN; then touch it), or with a key file (--key: asks its passphrase,
  IDN_KEY_PASSPHRASE). keygen makes a key in a file sealed with a passphrase
  (--no-passphrase: tests only) and prints its public key. pubkey prints the public key
  (hex) of a key file (no passphrase needed) or a YubiKey: what the carrier registers on
  each machine (idn-node update carrier PRODUCT --key HEX) and the Site Manager trusts
  for that product's releases (IDN_RELEASE_KEYS=PRODUCT:HEX, or its API). show checks a release against the
  carrier's key (--key).";

fn fail(m: &str) -> ! {
    eprintln!("idn-release: {m}");
    std::process::exit(1)
}

/// What a command was given.
#[derive(Default)]
struct Given {
    key: Option<String>,
    /// `--card`: the YubiKey with this ident, or (none said) the only one plugged in.
    card: Option<Option<String>>,
    product: Option<String>,
    version: Option<String>,
    notes: String,
    packages: Vec<(String, PathBuf)>,
    no_passphrase: bool,
    /// What isn't an option.
    file: Option<String>,
}

/// In what a command takes: a file, given without an option's name.
const FILE: &str = "FILE";

/// The rest of the arguments: the options in `takes`, and a file where [`FILE`] is there.
/// Anything else is refused, naming it. (A mistyped `--card` was passed over: the only
/// YubiKey plugged in was taken, not the one meant.)
fn given(a: &mut Args, takes: &[&str]) -> Given {
    let mut g = Given::default();
    let mut held = None;
    while let Some(x) = held.take().or_else(|| a.next()) {
        if x.starts_with('-') && !takes.contains(&x.as_str()) {
            a.fail(&format!("no such option here: {x}"));
        }
        match x.as_str() {
            "--key" => g.key = Some(a.value("--key")),
            "--card" => {
                // (Its IDENT may be left out: what follows is then the next option, or the
                // release file.)
                let next = a.next();
                let ident = (next.as_deref())
                    .is_some_and(|n| !n.starts_with('-') && !n.ends_with(".idnrelease"));
                if ident {
                    g.card = Some(next);
                } else {
                    g.card = Some(None);
                    held = next;
                }
            }
            "--product" => g.product = Some(a.value("--product")),
            "--version" => g.version = Some(a.value("--version")),
            "--notes" => g.notes = a.value("--notes"),
            "--package" => {
                let p: String = a.value("--package");
                match p.split_once('=') {
                    Some((platform, file)) => {
                        g.packages.push((platform.to_owned(), PathBuf::from(file)));
                    }
                    None => a.fail("--package PLATFORM=FILE"),
                }
            }
            "--no-passphrase" => g.no_passphrase = true,
            _ if takes.contains(&FILE) && g.file.is_none() => g.file = Some(x),
            _ => a.fail(&format!("one too many: {x}")),
        }
    }
    g
}

fn main() {
    let mut a = Args::new(USAGE);
    match a.next().as_deref() {
        // A key in a file, sealed with a passphrase (until the YubiKeys come; --no-passphrase:
        // tests only).
        Some("keygen") => {
            let g = given(&mut a, &["--no-passphrase", FILE]);
            let plain = g.no_passphrase;
            let path = g.file.unwrap_or_else(|| a.fail("keygen: KEYFILE"));
            let pass = (!plain).then(|| {
                let p = pin(
                    "A passphrase for the key file (12 characters or more): ",
                    "",
                );
                if p.chars().count() < 12 {
                    fail("the passphrase: 12 characters or more");
                }
                if pin("The passphrase again: ", "") != p {
                    fail("the two passphrases differ");
                }
                p
            });
            match release::keygen(&PathBuf::from(&path), pass.as_deref()) {
                Ok(k) => {
                    println!("{}", hex(&k));
                    eprintln!(
                        "idn-release: the key is in {path}{}; the carrier registers the public key above",
                        if plain {
                            " (no passphrase: for tests only)"
                        } else {
                            ", sealed with the passphrase"
                        }
                    );
                }
                Err(e) => fail(&e.to_string()),
            }
        }
        // The public key a carrier registers (`idn-node update carrier … --key HEX`).
        Some("pubkey") => {
            let g = given(&mut a, &["--key", "--card"]);
            match (g.key, g.card) {
                (Some(key), None) => match release::key_file_info(&PathBuf::from(key)) {
                    Ok((sealed, k)) => {
                        println!("{}", hex(&k));
                        eprintln!(
                            "idn-release: {}",
                            if sealed {
                                "a passphrase protects the key file"
                            } else {
                                "the key file has no passphrase"
                            }
                        );
                    }
                    Err(e) => fail(&e.to_string()),
                },
                (None, Some(ident)) => match card::public(ident.as_deref()) {
                    Ok(k) => println!("{}", hex(&k)),
                    Err(e) => fail(&e.to_string()),
                },
                _ => a.fail("pubkey: --card (a YubiKey) or --key KEYFILE"),
            }
        }
        Some("card-status") => {
            let ident = given(&mut a, &["--card"]).card.flatten();
            let ident = ident.as_deref();
            match card::list() {
                Ok(l) if l.is_empty() => fail("no YubiKey (OpenPGP card) plugged in"),
                Ok(l) if ident.is_none() => {
                    for (id, _) in &l {
                        match card::status(Some(id)) {
                            Ok(s) => println!("{s}"),
                            Err(e) => println!("{id}: {e}"),
                        }
                    }
                }
                Ok(_) => println!(
                    "{}",
                    card::status(ident).unwrap_or_else(|e| fail(&e.to_string()))
                ),
                Err(e) => fail(&e.to_string()),
            }
        }
        Some("card-pins") => {
            let ident = given(&mut a, &["--card"]).card.flatten();
            // (The one meant from here on, whatever is plugged in meanwhile.)
            let ident = card::ident(ident.as_deref()).unwrap_or_else(|e| fail(&e.to_string()));
            eprintln!("idn-release: the YubiKey {ident}");
            for (admin, what, min, factory) in [
                (false, "PIN", 6, "123456"),
                (true, "admin PIN", 8, "12345678"),
            ] {
                let old = pin(
                    &format!("The YubiKey's {what} now (factory {factory}): "),
                    "",
                );
                let new = pin(&format!("Its new {what} ({min} characters or more): "), "");
                let again = pin(&format!("The new {what} again: "), "");
                if new != again {
                    fail(&format!("the two new {what}s differ: nothing changed"));
                }
                if new.chars().count() < min {
                    fail(&format!("the {what}: {min} characters or more"));
                }
                card::change_pin(Some(&ident), admin, old, new)
                    .unwrap_or_else(|e| fail(&e.to_string()));
                eprintln!("idn-release: the {what} is changed");
            }
        }
        Some("card-keygen") => {
            let ident = given(&mut a, &["--card"]).card.flatten();
            // (The one meant from here on, whatever is plugged in meanwhile.)
            let ident = card::ident(ident.as_deref()).unwrap_or_else(|e| fail(&e.to_string()));
            eprintln!(
                "idn-release: this makes a NEW signing key on the YubiKey {ident}; one there now is gone for good.\n\
                 Releases signed with it would no longer install anywhere it isn't trusted. Type yes to go on:"
            );
            let mut yes = String::new();
            let _ = std::io::stdin().read_line(&mut yes);
            if yes.trim() != "yes" {
                fail("nothing changed");
            }
            let admin = pin(
                "The YubiKey's admin PIN (OpenPGP; factory 12345678): ",
                "IDN_CARD_ADMIN_PIN",
            );
            match card::keygen(Some(&ident), admin) {
                Ok(k) => {
                    println!("{}", hex(&k));
                    eprintln!(
                        "idn-release: the key is made on the YubiKey; each signature needs its PIN and a touch.\n\
                         The carrier registers the public key above on its machines."
                    );
                }
                Err(e) => fail(&e.to_string()),
            }
        }
        Some("make") => {
            let g = given(
                &mut a,
                &[
                    "--key",
                    "--card",
                    "--product",
                    "--version",
                    "--notes",
                    "--package",
                    FILE,
                ],
            );
            let (notes, packages) = (g.notes, g.packages);
            let (Some(version), Some(out)) = (g.version, g.file.map(PathBuf::from)) else {
                a.fail("make: --version VERSION and OUT.idnrelease")
            };
            // The carrying application's name: no default (IDN makes no releases of its
            // own).
            let Some(product) = g.product else {
                fail("--product NAME: the carrying application's releases (a-z, 0-9 and -)")
            };
            let made = match (g.key.map(PathBuf::from), g.card) {
                (Some(key), None) => {
                    let (sealed, _) =
                        release::key_file_info(&key).unwrap_or_else(|e| fail(&e.to_string()));
                    let pass =
                        sealed.then(|| pin("The key file's passphrase: ", "IDN_KEY_PASSPHRASE"));
                    release::make(
                        &key,
                        pass.as_deref(),
                        &product,
                        &version,
                        &notes,
                        &packages,
                        &out,
                    )
                }
                (None, Some(ident)) => {
                    let ident = ident.as_deref();
                    let public = card::public(ident).unwrap_or_else(|e| fail(&e.to_string()));
                    let p = pin(
                        "The YubiKey's PIN (OpenPGP; factory 123456): ",
                        "IDN_CARD_PIN",
                    );
                    release::make_signed(
                        public,
                        &mut |digest| card::sign(ident, p.clone(), digest),
                        &product,
                        &version,
                        &notes,
                        &packages,
                        &out,
                    )
                }
                _ => fail("give --card (a YubiKey) or --key KEYFILE"),
            };
            match made {
                Ok(m) => {
                    println!(
                        "{} {} ({}): {}",
                        out.display(),
                        m.version,
                        m.product,
                        m.packages
                            .iter()
                            .map(|p| format!("{} ({} bytes)", p.platform, p.size))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                Err(e) => fail(&e.to_string()),
            }
        }
        Some("show") => {
            let g = given(&mut a, &["--key", FILE]);
            let file = g.file.unwrap_or_else(|| a.fail("show: FILE.idnrelease"));
            let key =
                (g.key).unwrap_or_else(|| fail("show: --key HEX (the release's carrier key)"));
            let key = unhex(&key)
                .and_then(|b| b.try_into().ok())
                .unwrap_or_else(|| fail("--key: 64 hex digits"));
            match release::Release::open(&PathBuf::from(&file), &[key]) {
                Ok(r) => {
                    let m = &r.manifest;
                    println!(
                        "{} {} {} (signed by {}…), {}",
                        m.product,
                        m.version,
                        m.track,
                        &m.key[..16],
                        m.notes
                    );
                    for p in &m.packages {
                        println!(
                            "  {}: {} ({} bytes, sha256 {})",
                            p.platform, p.name, p.size, p.sha256
                        );
                    }
                }
                Err(e) => fail(&e.to_string()),
            }
        }
        Some("--help" | "-h") => a.help(),
        Some(other) => a.fail(&format!("no such command: {other}")),
        None => a.fail("a command is needed"),
    }
}
