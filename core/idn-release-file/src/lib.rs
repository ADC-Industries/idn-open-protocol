//! Signed releases (G10, idn-site-manager.md §SM.9): one file that carries a version's packages
//! for each system, signed with a release key kept offline. IDN makes no releases of its
//! own: a release is the carrying application's (the program that installs and updates
//! IDN on a machine, its "product", such as `example-player`), signed with that
//! application's key (IDN trusts no key of its own for them). The Site Manager
//! keeps the file (a [`Store`]) and hands each machine its package; every machine checks
//! the signature itself (the key its carrier registered) and the package
//! against the signed manifest before handing it to its carrier
//! (`idn_open_protocol::update::fetch_package`).
//!
//! The file: `IDNRELEASE/1\n`, the manifest's length (u32, big-endian), the manifest (JSON:
//! `version`, `notes`, `created`, `key`, `product` (the carrying application's name,
//! [`valid_product`]: a machine takes only its carrier's releases), `track` (`stable`, the
//! default, or `beta`), `packages`: `[{platform, name, size, sha256}]`), the Ed25519
//! signature (64 bytes) over the SHA-256 digest of the magic line and the manifest (32
//! bytes: what a YubiKey signs), then the packages one after another, in the manifest's
//! order.

use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Cryptographically random bytes (salts, nonces).
fn secure_random<const N: usize>() -> [u8; N] {
    use ring::rand::SecureRandom as _;
    let mut b = [0u8; N];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .expect("the system's random generator");
    b
}

/// The file's first line.
pub const MAGIC: &[u8] = b"IDNRELEASE/1\n";
/// The longest manifest taken.
const MAX_MANIFEST: u32 = 1 << 20;

fn bad(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::invalid_data(format!("release: {m}"))
}

/// A caller's or an uploader's mistake (a version that can't be a file's name, a file that
/// isn't a release this store takes): a panel answers it as the person's to fix.
fn invalid(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::invalid_input(format!("release: {m}"))
}

/// This build's system, as a release names its packages: `windows-x86_64`,
/// `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, ….
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// A carrying application's release key: the product it signs for (its releases only;
/// a release store and a carried machine take no other key for it), and the Ed25519 public key.
pub type CarrierKey = (String, [u8; 32]);

/// One `PRODUCT HEX` / `PRODUCT:HEX` entry: the product and its key; `None` when either
/// isn't one.
fn parse_product_key(entry: &str, sep: char) -> Option<CarrierKey> {
    let (p, k) = entry.trim().split_once(sep)?;
    let p = p.trim();
    valid_product(p).then_some(())?;
    Some((p.to_owned(), parse_key(k)?))
}

/// The carrier keys the environment gives (`IDN_RELEASE_KEYS`: `PRODUCT:HEX` entries,
/// separated by commas, each key signing that product's releases only); an entry that
/// isn't one is logged and left out.
pub fn env_keys() -> Vec<CarrierKey> {
    let Some(v) = idn_common::switches::value("IDN_RELEASE_KEYS") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for k in v.split(',').map(str::trim).filter(|k| !k.is_empty()) {
        match parse_product_key(k, ':') {
            Some(pk) => out.push(pk),
            None => idn_common::log::log(&format!(
                "IDN_RELEASE_KEYS: {k:?} isn't PRODUCT:KEY (a product's name, a colon, 64 hex digits): left out"
            )),
        }
    }
    out
}

/// A public key as hex (64 digits, any case, spaces around it taken off).
pub fn parse_key(hex: &str) -> Option<[u8; 32]> {
    idn_common::hex::unhex(hex.trim())?.try_into().ok()
}

/// The file in a Site Manager's folder that keeps the carrier keys set through its API
/// (one `PRODUCT HEXKEY` a line, `#` comments).
pub const CARRIER_KEYS: &str = "carrier-keys.txt";

/// The carrier keys kept in `dir` ([`CARRIER_KEYS`]); none when there is no file. A line
/// that isn't `PRODUCT HEXKEY` is logged and left out.
pub fn read_carrier_keys(dir: &Path) -> io::Result<Vec<CarrierKey>> {
    match std::fs::read_to_string(dir.join(CARRIER_KEYS)) {
        Ok(t) => Ok(t
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| {
                let pk = parse_product_key(l, ' ');
                if pk.is_none() {
                    idn_common::log::log(&format!(
                        "{CARRIER_KEYS}: {l:?} isn't PRODUCT HEXKEY: left out"
                    ));
                }
                pk
            })
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Keeps `keys` as the carrier keys in `dir` ([`CARRIER_KEYS`]; none: the file removed).
/// A product that isn't a valid name is refused (`InvalidInput`), nothing written.
pub fn write_carrier_keys(dir: &Path, keys: &[CarrierKey]) -> io::Result<()> {
    if let Some((p, _)) = keys.iter().find(|(p, _)| !valid_product(p)) {
        return Err(invalid(format!("product {p:?}: 1 to 40 of a-z, 0-9 and -")));
    }
    let path = dir.join(CARRIER_KEYS);
    if keys.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(dir)?;
    let mut text = String::from(
        "# Release keys of the carrying applications (set through the API): PRODUCT HEXKEY\n",
    );
    for (p, k) in keys {
        text.push_str(p);
        text.push(' ');
        text.push_str(&idn_common::hex::hex(k));
        text.push('\n');
    }
    idn_common::fsutil::write_atomic(&path, text.as_bytes())
}

/// The carrier keys a Site Manager whose folder is `dir` checks releases against, each
/// bound to its product: the environment's ([`env_keys`]) and those set through its API
/// ([`read_carrier_keys`]; an unreadable file is logged and left out), each once.
pub fn site_keys(dir: &Path) -> Vec<CarrierKey> {
    let mut keys = env_keys();
    match read_carrier_keys(dir) {
        Ok(k) => keys.extend(k),
        Err(e) => idn_common::log::log(&format!(
            "release keys: {}: {e}",
            dir.join(CARRIER_KEYS).display()
        )),
    }
    let mut seen = Vec::new();
    keys.retain(|k| {
        let new = !seen.contains(k);
        seen.push(k.clone());
        new
    });
    keys
}

/// The largest release file a Site Manager takes unless `IDN_RELEASE_MAX_GB` says
/// otherwise: 8 GiB (a carrying application's release may carry several systems'
/// packages).
pub const RELEASE_MAX_GB: u64 = 8;

/// The largest release file a Site Manager takes (the LAN panel's upload, the link's
/// `PUT /api/releases`, a file added), in bytes: `IDN_RELEASE_MAX_GB` (whole GiB, 1–1024),
/// else [`RELEASE_MAX_GB`]; a value that isn't one is logged and the default kept.
pub fn release_max_size() -> u64 {
    let gb = match idn_common::switches::value("IDN_RELEASE_MAX_GB") {
        None => RELEASE_MAX_GB,
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if (1..=1024).contains(&n) => n,
            _ => {
                idn_common::log::log(&format!(
                    "IDN_RELEASE_MAX_GB={v:?}: not a size in GiB (1–1024); {RELEASE_MAX_GB} used"
                ));
                RELEASE_MAX_GB
            }
        },
    };
    gb << 30
}

/// How two versions compare, oldest first: the part before `+` (build metadata, only a
/// tie-break) split at the first `-` into the release and a pre-release; the release's
/// dot parts compared one by one (a leading `v` dropped; each part by its runs of digits
/// as numbers and the rest as text: `10` after `9`, `Alpha85` after `Alpha9`); a
/// pre-release before the same release without one; its dot parts compared the same way.
/// Equal by those, the whole text decides.
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn runs(s: &str) -> Vec<(bool, &str)> {
        let mut out = Vec::new();
        let mut start = 0;
        let b = s.as_bytes();
        for i in 1..=b.len() {
            if i == b.len() || b[i].is_ascii_digit() != b[start].is_ascii_digit() {
                out.push((b[start].is_ascii_digit(), &s[start..i]));
                start = i;
            }
        }
        out
    }
    fn part(a: &str, b: &str) -> Ordering {
        let (ra, rb) = (runs(a), runs(b));
        for (x, y) in ra.iter().zip(&rb) {
            let o = match (x.0, y.0) {
                (true, true) => {
                    let (x, y) = (x.1.trim_start_matches('0'), y.1.trim_start_matches('0'));
                    x.len().cmp(&y.len()).then_with(|| x.cmp(y))
                }
                // Digits before letters.
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => x.1.cmp(y.1),
            };
            if o != Ordering::Equal {
                return o;
            }
        }
        ra.len().cmp(&rb.len())
    }
    fn parts(a: &str, b: &str) -> Ordering {
        let (pa, pb): (Vec<&str>, Vec<&str>) = (a.split('.').collect(), b.split('.').collect());
        for (x, y) in pa.iter().zip(&pb) {
            let o = part(x, y);
            if o != Ordering::Equal {
                return o;
            }
        }
        pa.len().cmp(&pb.len())
    }
    let split = |v: &str| -> (String, Option<String>) {
        let core = v.split('+').next().unwrap_or(v);
        let core = match core.strip_prefix(['v', 'V']) {
            Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => r,
            _ => core,
        };
        match core.split_once('-') {
            Some((r, p)) => (r.to_owned(), Some(p.to_owned())),
            None => (core.to_owned(), None),
        }
    };
    let ((ra, pa), (rb, pb)) = (split(a), split(b));
    parts(&ra, &rb)
        .then_with(|| match (&pa, &pb) {
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(x), Some(y)) => parts(x, y),
        })
        .then_with(|| a.cmp(b))
}

/// One system's package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// `windows-x86_64`, `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, … (what the
    /// carrier's install command takes on that system: its installer, its package).
    pub platform: String,
    /// Its file's name as it was given.
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// SHA-256, hex.
    pub sha256: String,
}

/// What a release says of itself (signed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The version, as the release machine named it (`0.3.0-rv9`).
    pub version: String,
    /// What is new, for the Site Manager's Updates page.
    pub notes: String,
    /// Unix seconds.
    pub created: u64,
    /// The public key that signed it, hex.
    pub key: String,
    /// The carrying application it is of ([`valid_product`]): a machine takes only the
    /// releases of the application that carries its IDN Node.
    pub product: String,
    /// A package for each system.
    pub packages: Vec<Package>,
    /// Its release track: `stable` (manifests without one are) or
    /// `beta`. A machine on the stable track takes stable releases only.
    pub track: String,
}

/// The stable release track (every machine takes it).
pub const STABLE: &str = "stable";
/// The beta release track (machines set to it only).
pub const BETA: &str = "beta";

/// Whether a release of `track` may go to a machine on `machine_track`.
pub fn track_fits(track: &str, machine_track: &str) -> bool {
    track == STABLE || machine_track == BETA
}

/// Whether `product` may name a carrying application's releases: 1 to 40 of `a`–`z`,
/// `0`–`9` and `-`.
pub fn valid_product(product: &str) -> bool {
    (1..=40).contains(&product.len())
        && product
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Manifest {
    /// As the file keeps it.
    pub fn to_json(&self) -> Value {
        let track = if self.track.is_empty() {
            STABLE
        } else {
            self.track.as_str()
        };
        json!({
            "version": self.version, "notes": self.notes, "created": self.created, "key": self.key,
            "product": self.product, "track": track,
            "packages": self.packages.iter().map(|p| json!({"platform": p.platform, "name": p.name, "size": p.size, "sha256": p.sha256})).collect::<Vec<_>>(),
        })
    }

    /// From [`Manifest::to_json`].
    pub fn from_json(v: &Value) -> io::Result<Manifest> {
        let s = |k: &str| {
            v[k].as_str()
                .map(str::to_owned)
                .ok_or_else(|| bad(format!("no {k}")))
        };
        let packages = v["packages"]
            .as_array()
            .ok_or_else(|| bad("no packages"))?
            .iter()
            .map(|p| {
                Ok(Package {
                    platform: p["platform"]
                        .as_str()
                        .ok_or_else(|| bad("a package's platform"))?
                        .to_owned(),
                    name: p["name"].as_str().unwrap_or("").to_owned(),
                    size: p["size"].as_u64().ok_or_else(|| bad("a package's size"))?,
                    sha256: p["sha256"]
                        .as_str()
                        .ok_or_else(|| bad("a package's sha256"))?
                        .to_owned(),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Manifest {
            version: s("version")?,
            notes: v["notes"].as_str().unwrap_or("").to_owned(),
            created: v["created"].as_u64().unwrap_or(0),
            key: s("key")?,
            product: s("product").and_then(|p| {
                if valid_product(&p) {
                    Ok(p)
                } else {
                    Err(bad(format!("product {p:?}: 1 to 40 of a-z, 0-9 and -")))
                }
            })?,
            track: match v["track"].as_str() {
                None | Some("") | Some(STABLE) => STABLE.to_owned(),
                Some(BETA) => BETA.to_owned(),
                Some(t) => return Err(bad(format!("track {t:?}: stable or beta"))),
            },
            packages,
        })
    }

    /// This system's package.
    pub fn package(&self, platform: &str) -> Option<&Package> {
        self.packages.iter().find(|p| p.platform == platform)
    }
}

/// A key file with a passphrase: `IDNRELEASEKEY/1\n`, the public key (32 bytes, so it can be
/// read without the passphrase), a 16-byte salt, a 12-byte nonce, then the PKCS#8 key
/// sealed with ChaCha20-Poly1305 under Argon2id of the passphrase (256 MiB, 3 passes: a
/// stolen file is slow to guess at).
const KEY_MAGIC: &[u8] = b"IDNRELEASEKEY/1\n";

fn file_key(passphrase: &str, salt: &[u8]) -> io::Result<ring::aead::LessSafeKey> {
    let params = argon2::Params::new(256 * 1024, 3, 1, Some(32)).map_err(bad)?;
    let mut k = [0u8; 32];
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, &mut k)
        .map_err(bad)?;
    Ok(ring::aead::LessSafeKey::new(
        ring::aead::UnboundKey::new(&ring::aead::CHACHA20_POLY1305, &k).expect("a 32-byte key"),
    ))
}

/// Makes a signing key in a file (readable by this account only), sealed with `passphrase`
/// if given (plain PKCS#8 otherwise: tests), and returns its public key (what
/// the carrier registers). Never over an existing file.
pub fn keygen(path: &Path, passphrase: Option<&str>) -> io::Result<[u8; 32]> {
    let rng = ring::rand::SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| bad("making the key"))?;
    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the key file is there already",
        ));
    }
    let k = Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|_| bad("the new key"))?;
    let public: [u8; 32] = k.public_key().as_ref().try_into().expect("32 bytes");
    let bytes = match passphrase {
        None => doc.as_ref().to_vec(),
        Some(p) => {
            let salt = secure_random::<16>();
            let nonce = secure_random::<12>();
            let mut sealed = doc.as_ref().to_vec();
            file_key(p, &salt)?
                .seal_in_place_append_tag(
                    ring::aead::Nonce::assume_unique_for_key(nonce),
                    ring::aead::Aad::from(KEY_MAGIC),
                    &mut sealed,
                )
                .map_err(|_| bad("sealing the key"))?;
            [KEY_MAGIC, &public, &salt, &nonce, &sealed].concat()
        }
    };
    idn_common::fsutil::write_private(path, &bytes)?;
    Ok(public)
}

/// Whether a key file needs a passphrase, and its public key (read without one).
pub fn key_file_info(path: &Path) -> io::Result<(bool, [u8; 32])> {
    let b = std::fs::read(path)?;
    if let Some(rest) = b.strip_prefix(KEY_MAGIC) {
        let public: [u8; 32] = rest
            .get(..32)
            .and_then(|p| p.try_into().ok())
            .ok_or_else(|| bad("the key file is cut short"))?;
        return Ok((true, public));
    }
    let k = Ed25519KeyPair::from_pkcs8(&b).map_err(|_| bad("not a release key file"))?;
    Ok((false, k.public_key().as_ref().try_into().expect("32 bytes")))
}

/// The key in a file, opened with its passphrase if it has one.
fn load_key(path: &Path, passphrase: Option<&str>) -> io::Result<Ed25519KeyPair> {
    let b = std::fs::read(path)?;
    let Some(rest) = b.strip_prefix(KEY_MAGIC) else {
        return Ed25519KeyPair::from_pkcs8(&b)
            .map_err(|_| bad("the key file isn't an Ed25519 key"));
    };
    let p = passphrase.ok_or_else(|| bad("the key file has a passphrase"))?;
    if rest.len() < 32 + 16 + 12 + 16 {
        return Err(bad("the key file is cut short"));
    }
    let (salt, nonce) = (&rest[32..48], &rest[48..60]);
    let mut sealed = rest[60..].to_vec();
    let plain = file_key(p, salt)?
        .open_in_place(
            ring::aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| bad("the key file"))?,
            ring::aead::Aad::from(KEY_MAGIC),
            &mut sealed,
        )
        .map_err(|_| bad("wrong passphrase (or the key file is damaged)"))?;
    let k =
        Ed25519KeyPair::from_pkcs8(plain).map_err(|_| bad("the key file isn't an Ed25519 key"))?;
    if k.public_key().as_ref() != &rest[..32] {
        return Err(bad("the key file's two halves don't match"));
    }
    Ok(k)
}

/// What a release's signature covers: SHA-256 of the magic line and the manifest.
pub fn signed_digest(manifest: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(MAGIC);
    h.update(manifest);
    h.finalize().into()
}

/// Writes a release of `packages` (platform, file) signed with the key in `key_file` (its
/// passphrase if it has one).
pub fn make(
    key_file: &Path,
    passphrase: Option<&str>,
    product: &str,
    version: &str,
    notes: &str,
    packages: &[(String, PathBuf)],
    out: &Path,
) -> io::Result<Manifest> {
    let key = load_key(key_file, passphrase)?;
    let public: [u8; 32] = key.public_key().as_ref().try_into().expect("32 bytes");
    make_signed(
        public,
        &mut |digest| Ok(key.sign(digest).as_ref().to_vec()),
        product,
        version,
        notes,
        packages,
        out,
    )
}

/// [`make`] with the signature made elsewhere (a YubiKey): `sign` gets the 32-byte digest
/// and gives its Ed25519 signature by the key whose public half is `public`. The signature
/// is checked before the file is written.
pub fn make_signed(
    public: [u8; 32],
    sign: &mut dyn FnMut(&[u8; 32]) -> io::Result<Vec<u8>>,
    product: &str,
    version: &str,
    notes: &str,
    packages: &[(String, PathBuf)],
    out: &Path,
) -> io::Result<Manifest> {
    if version.trim().is_empty() || packages.is_empty() {
        return Err(bad("a version and at least one package"));
    }
    let mut list = Vec::new();
    for (platform, path) in packages {
        if list.iter().any(|p: &Package| &p.platform == platform) {
            return Err(bad(format!("two packages for {platform}")));
        }
        let (size, sha256) = hash_file(path)?;
        list.push(Package {
            platform: platform.clone(),
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size,
            sha256,
        });
    }
    // `product@beta`: a release on the beta track.
    let (product, track) = match product.split_once('@') {
        Some((p, BETA)) => (p, BETA),
        Some((_, t)) => return Err(bad(format!("track {t:?}: stable or beta"))),
        None => (product, STABLE),
    };
    if !valid_product(product) {
        return Err(bad(format!(
            "product {product:?}: the carrying application's name, 1 to 40 of a-z, 0-9 and -"
        )));
    }
    let m = Manifest {
        version: version.trim().to_owned(),
        notes: notes.to_owned(),
        created: idn_common::epoch::now().as_secs(),
        key: idn_common::hex::hex(&public),
        product: product.to_owned(),
        packages: list,
        track: track.to_owned(),
    };
    let mbytes = m.to_json().to_string().into_bytes();
    let sig = sign(&signed_digest(&mbytes))?;
    UnparsedPublicKey::new(&ED25519, public)
        .verify(&signed_digest(&mbytes), &sig)
        .map_err(|_| bad("the signature made doesn't match the key"))?;
    // Written beside `out` and put in its place only once every package copied is the
    // one signed: a package changed during the PIN and the touch (a build still writing
    // it) was signed over other bytes, and `out` the same as a package was emptied before
    // it was read.
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    if packages
        .iter()
        .any(|(_, p)| canon(p).is_some() && canon(p) == canon(out))
    {
        return Err(bad("the release file can't be one of its packages"));
    }
    let mut tmp_name = out.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".part");
    let tmp = out.with_file_name(tmp_name);
    let written = (|| -> io::Result<()> {
        let mut o = io::BufWriter::new(File::create(&tmp)?);
        o.write_all(MAGIC)?;
        o.write_all(&(mbytes.len() as u32).to_be_bytes())?;
        o.write_all(&mbytes)?;
        o.write_all(sig.as_ref())?;
        let mut buf = vec![0u8; 1 << 20];
        for ((_, path), p) in packages.iter().zip(&m.packages) {
            let mut f = File::open(path)?;
            let (mut h, mut size) = (Sha256::new(), 0u64);
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                size += n as u64;
                o.write_all(&buf[..n])?;
            }
            if size != p.size || idn_common::hex::hex(&h.finalize()) != p.sha256 {
                return Err(bad(format!(
                    "{} changed while the release was signed: make it again",
                    p.name
                )));
            }
        }
        o.flush()?;
        o.get_ref().sync_all()
    })();
    match written {
        Ok(()) => std::fs::rename(&tmp, out)?,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    Ok(m)
}

/// Checks a manifest's signature against `keys`: the manifest, if it is signed by one.
pub fn verify(manifest: &[u8], signature: &[u8], keys: &[[u8; 32]]) -> io::Result<Manifest> {
    let m = Manifest::from_json(&serde_json::from_slice(manifest).map_err(bad)?)?;
    let key: [u8; 32] = idn_common::hex::unhex(&m.key)
        .and_then(|k| k.try_into().ok())
        .ok_or_else(|| bad("its key"))?;
    if !keys.contains(&key) {
        return Err(bad(if keys.is_empty() {
            "no release key is trusted here (no carrier key registered)".to_owned()
        } else {
            format!(
                "signed with a key that isn't a trusted carrier key ({}…)",
                &m.key[..16]
            )
        }));
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&signed_digest(manifest), signature)
        .map_err(|_| bad("the signature doesn't match: changed, or not ours"))?;
    Ok(m)
}

/// A release file, its signature checked.
#[derive(Debug, Clone)]
pub struct Release {
    /// What it says of itself.
    pub manifest: Manifest,
    /// The manifest as signed (for a machine to check it itself).
    pub manifest_bytes: Vec<u8>,
    /// Its signature (Ed25519, 64 bytes).
    pub signature: Vec<u8>,
    path: PathBuf,
    data_start: u64,
}

impl Release {
    /// Opens `path`, checking the signature against `keys` and the file's length.
    pub fn open(path: &Path, keys: &[[u8; 32]]) -> io::Result<Release> {
        let mut f = File::open(path)?;
        let mut magic = vec![0u8; MAGIC.len()];
        f.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(bad("not an IDN release"));
        }
        let mut n = [0u8; 4];
        f.read_exact(&mut n)?;
        let n = u32::from_be_bytes(n);
        if n > MAX_MANIFEST {
            return Err(bad("a manifest too long"));
        }
        let mut manifest_bytes = vec![0u8; n as usize];
        f.read_exact(&mut manifest_bytes)?;
        let mut signature = vec![0u8; 64];
        f.read_exact(&mut signature)?;
        let manifest = verify(&manifest_bytes, &signature, keys)?;
        let data_start = (MAGIC.len() + 4 + n as usize + 64) as u64;
        let total: u64 = manifest.packages.iter().map(|p| p.size).sum();
        if f.metadata()?.len() != data_start + total {
            return Err(bad("cut short, or more than its packages"));
        }
        Ok(Release {
            manifest,
            manifest_bytes,
            signature,
            path: path.to_owned(),
            data_start,
        })
    }

    /// Each package's bytes checked against the signed manifest (size and SHA-256), the
    /// file read once: for a release taken in ([`Store::add`]), so a damaged one is never
    /// offered to every machine, each fetching it whole before refusing it.
    pub fn check_packages(&self) -> io::Result<()> {
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(self.data_start))?;
        let mut buf = vec![0u8; 1 << 20];
        for p in &self.manifest.packages {
            let mut h = Sha256::new();
            let mut left = p.size;
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                let n = f.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(bad("cut short"));
                }
                h.update(&buf[..n]);
                left -= n as u64;
            }
            if idn_common::hex::hex(&h.finalize()) != p.sha256 {
                return Err(bad(format!(
                    "its package {} doesn't match the signed manifest (damaged)",
                    p.name
                )));
            }
        }
        Ok(())
    }

    /// Where `platform`'s package starts in the file, and its size.
    pub fn span(&self, platform: &str) -> Option<(u64, u64)> {
        let mut at = self.data_start;
        for p in &self.manifest.packages {
            if p.platform == platform {
                return Some((at, p.size));
            }
            at += p.size;
        }
        None
    }

    /// Up to `len` bytes of `platform`'s package from `offset` (a machine fetches it in
    /// pieces).
    pub fn read_package(&self, platform: &str, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let (start, size) = self
            .span(platform)
            .ok_or_else(|| bad(format!("no package for {platform}")))?;
        if offset >= size {
            return Ok(Vec::new());
        }
        let n = (size - offset).min(len as u64) as usize;
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(start + offset))?;
        let mut b = vec![0u8; n];
        f.read_exact(&mut b)?;
        Ok(b)
    }
}

/// A file's size and SHA-256 (hex), read in pieces (a package is too large to hold whole).
fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    let mut f = File::open(path)?;
    let (mut h, mut size, mut buf) = (Sha256::new(), 0u64, vec![0u8; 1 << 20]);
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, idn_common::hex::hex(&h.finalize())))
}

/// Checks a downloaded package against its manifest entry (size and SHA-256).
pub fn check_package(path: &Path, p: &Package) -> io::Result<()> {
    let (size, sha256) = hash_file(path)?;
    if size != p.size || sha256 != p.sha256 {
        return Err(bad(
            "the package doesn't match its release (changed, or cut short)",
        ));
    }
    Ok(())
}

/// Whether `version` may name a release's file: 1 to 60 of letters, digits, `.`, `-`, `_`
/// and `+`, not starting with `.` (no folder, nothing hidden, the same on every system),
/// and not a Windows device name before its first dot (`CON`, `PRN`, `AUX`, `NUL`,
/// `COM0`–`COM9`, `LPT0`–`LPT9`, any case: `nul.idnrelease` is the null device there, not
/// a file).
pub fn safe_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 60
        && !version.starts_with('.')
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_+".contains(c))
        && !idn_common::fsutil::windows_device(version.split('.').next().unwrap_or(version))
}

/// The releases a Site Manager keeps, one file each: `DIR/<product>/<version>.idnrelease`
/// (two carrying applications' releases of the same version kept apart). Every file is
/// checked as it comes in ([`Store::add`]) and again each time it is opened: signed by one
/// of the store's keys allowed for its product (a carrier's key its own product's only), whole, and holding the product and version its name says (a
/// file renamed or moved by hand is refused, not offered under another name). Each release
/// goes only to the machines its application carries. The machines fetch their packages
/// from it in pieces ([`Store::piece`]).
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    /// Keys that sign any product's releases (none unless a test sets them).
    keys: Vec<[u8; 32]>,
    /// Keys that sign one product's releases (the carriers').
    product_keys: Vec<CarrierKey>,
    max_piece: usize,
    max_size: u64,
}

impl Store {
    /// The largest piece sent unless [`Store::max_piece`] says otherwise (the LAN API's
    /// uploads take up to 5 MB a request), and what a machine asks for at a time over the
    /// site's trust connection.
    pub const PIECE: usize = 4 << 20;
    /// The upload [`Store::upload_piece`] writes, in the store's folder.
    pub const UPLOAD: &'static str = "upload.part";

    /// The releases in `dir` (made when the first is added), each signed by its product's
    /// carrier key ([`Store::with_product_keys`]); at most [`release_max_size`] each.
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store {
            dir: dir.into(),
            keys: Vec::new(),
            product_keys: Vec::new(),
            max_piece: Self::PIECE,
            max_size: release_max_size(),
        }
    }

    /// Keys that sign any product's releases (a test's).
    pub fn with_keys(mut self, keys: Vec<[u8; 32]>) -> Store {
        self.keys = keys;
        self
    }

    /// The carrying applications' keys, each for its own product's releases only: a Site
    /// Manager's [`site_keys`].
    pub fn with_product_keys(mut self, keys: Vec<CarrierKey>) -> Store {
        self.product_keys = keys;
        self
    }

    /// The largest piece [`Store::piece`] sends (at least 1 byte).
    pub fn max_piece(mut self, bytes: usize) -> Store {
        self.max_piece = bytes.max(1);
        self
    }

    /// The largest release file taken (an upload, a file added); [`release_max_size`]
    /// unless set.
    pub fn max_size(mut self, bytes: u64) -> Store {
        self.max_size = bytes;
        self
    }

    /// The folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How many keys the store trusts.
    pub fn key_count(&self) -> usize {
        self.keys.len() + self.product_keys.len()
    }

    /// Every key, whatever its product (a signature checked first; the product after).
    fn all_keys(&self) -> Vec<[u8; 32]> {
        let mut k = self.keys.clone();
        k.extend(self.product_keys.iter().map(|(_, k)| *k));
        k
    }

    /// Whether `m`'s signing key may sign its product's releases here.
    fn allowed(&self, m: &Manifest) -> bool {
        let Some(key) = parse_key(&m.key) else {
            return false;
        };
        self.keys.contains(&key)
            || self
                .product_keys
                .iter()
                .any(|(p, k)| *k == key && *p == m.product)
    }

    /// Where `product`'s `version` file is (or would be); `None` for a product that isn't
    /// a valid name ([`valid_product`]) or a version that can't be a file's name
    /// ([`safe_version`]).
    pub fn path(&self, product: &str, version: &str) -> Option<PathBuf> {
        (valid_product(product) && safe_version(version))
            .then(|| self.dir.join(product).join(format!("{version}.idnrelease")))
    }

    /// `product`'s `version` release, checked. Not one: `InvalidInput` for a name that
    /// can't be a product or a version, `NotFound` for none kept, `InvalidData` for a file
    /// that doesn't check out (or whose key isn't allowed for its product).
    pub fn open(&self, product: &str, version: &str) -> io::Result<Release> {
        let p = self.path(product, version).ok_or_else(|| {
            invalid("not a product (a-z, 0-9 and -) and version (letters, digits and . - _ +)")
        })?;
        let r = Release::open(&p, &self.all_keys())?;
        if r.manifest.version != version || r.manifest.product != product {
            return Err(bad(format!(
                "{} holds {} {}, not {product} {version}",
                p.display(),
                r.manifest.product,
                r.manifest.version
            )));
        }
        if !self.allowed(&r.manifest) {
            return Err(bad(format!(
                "signed with a key that isn't {product}'s ({}…)",
                r.manifest.key.get(..16).unwrap_or("")
            )));
        }
        Ok(r)
    }

    /// The releases kept that check out: by product, then newest first (by version,
    /// [`compare_versions`]; the same version by its signed time). A file that doesn't
    /// check out is left out of the list, not removed, and said in the log once for each
    /// reason. (It was missing from the list without a word.)
    pub fn list(&self) -> Vec<Release> {
        let mut v: Vec<Release> = Vec::new();
        for d in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let Ok(product) = d.file_name().into_string() else {
                continue;
            };
            if !valid_product(&product) || !d.path().is_dir() {
                continue;
            }
            for e in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let Ok(n) = e.file_name().into_string() else {
                    continue;
                };
                let Some(version) = n.strip_suffix(".idnrelease") else {
                    continue;
                };
                let path = e.path();
                match self.open(&product, version) {
                    Ok(r) => {
                        idn_common::log::file_trouble(&path, None);
                        v.push(r);
                    }
                    // (Removed since the folder was read.)
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        if idn_common::log::file_trouble(&path, Some(&e.to_string())) {
                            idn_common::log::log(&format!(
                                "releases: {} is left out: {e}",
                                path.display()
                            ));
                        }
                    }
                }
            }
        }
        v.sort_by(|a, b| {
            a.manifest
                .product
                .cmp(&b.manifest.product)
                .then_with(|| compare_versions(&b.manifest.version, &a.manifest.version))
                .then_with(|| b.manifest.created.cmp(&a.manifest.created))
        });
        v
    }

    /// The newest release (by version, [`compare_versions`]) kept of `product` that a
    /// machine on `track` may take.
    pub fn newest_for(&self, product: &str, track: &str) -> Option<Release> {
        self.list()
            .into_iter()
            .find(|r| r.manifest.product == product && track_fits(&r.manifest.track, track))
    }

    /// Takes the release file at `from` (an upload, in the same file system): kept as its
    /// product's version's file (one there already is replaced) if it checks out. Refused
    /// (removed, `InvalidInput` with the reason): not signed by one of the store's keys, a
    /// carrier's key used for another product's release, damaged (a package's bytes
    /// checked against the signed manifest, once, here), larger than [`Store::max_size`],
    /// or a version that can't be a file's name. Its manifest.
    pub fn add(&self, from: &Path) -> io::Result<Manifest> {
        let checked = (|| -> io::Result<(Manifest, PathBuf)> {
            if std::fs::metadata(from)?.len() > self.max_size {
                return Err(invalid(format!("larger than {} MB", self.max_size >> 20)));
            }
            let r =
                Release::open(from, &self.all_keys()).map_err(idn_common::err::invalid_input)?;
            if !self.allowed(&r.manifest) {
                return Err(invalid(format!(
                    "a release of {} signed with another product's key ({}…): each carrier's key signs its own product's releases only",
                    r.manifest.product,
                    r.manifest.key.get(..16).unwrap_or("")
                )));
            }
            r.check_packages().map_err(idn_common::err::invalid_input)?;
            let to = self
                .path(&r.manifest.product, &r.manifest.version)
                .ok_or_else(|| {
                    invalid(format!(
                        "its version {:?} can't be a file's name (letters, digits and . - _ +)",
                        r.manifest.version
                    ))
                })?;
            Ok((r.manifest, to))
        })();
        let (m, to) = match checked {
            Ok(x) => x,
            Err(e) => {
                let _ = std::fs::remove_file(from);
                return Err(e);
            }
        };
        let folder = to.parent().unwrap_or(&self.dir);
        std::fs::create_dir_all(folder)?;
        // (Its bytes on the disk before its name: a power cut just after an upload left a file
        // of the right name with nothing in it, in place of the one before.)
        idn_common::fsutil::sync_file(from)?;
        std::fs::rename(from, &to)?;
        // (There from here on: a folder that can't be synced doesn't undo that.)
        for d in [folder, &self.dir] {
            if let Err(e) = idn_common::fsutil::sync_dir(d) {
                idn_common::log::log(&format!("releases: {}: {e}", d.display()));
            }
        }
        Ok(m)
    }

    /// Removes `product`'s `version` file: `false` when there was none.
    pub fn remove(&self, product: &str, version: &str) -> io::Result<bool> {
        let p = self.path(product, version).ok_or_else(|| {
            invalid("not a product (a-z, 0-9 and -) and version (letters, digits and . - _ +)")
        })?;
        match std::fs::remove_file(p) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Up to `len` bytes (at most [`Store::max_piece`], at least 1) of `product`'s
    /// `version` package for `platform` from `offset`, for a machine fetching it
    /// (`idn_open_protocol::update::fetch_package`). Who may ask is the caller's to check.
    pub fn piece(
        &self,
        product: &str,
        version: &str,
        platform: &str,
        offset: u64,
        len: usize,
    ) -> io::Result<Vec<u8>> {
        self.open(product, version)?
            .read_package(platform, offset, len.clamp(1, self.max_piece))
    }

    /// A piece of an upload ([`Store::UPLOAD`]) at `offset`: 0 starts it again; any other
    /// must be where the upload ends (pieces in order only). [`Store::upload_done`] takes it.
    pub fn upload_piece(&self, offset: u64, body: &[u8]) -> io::Result<()> {
        if offset.saturating_add(body.len() as u64) > self.max_size {
            return Err(invalid(format!(
                "a release is at most {} MB",
                self.max_size >> 20
            )));
        }
        std::fs::create_dir_all(&self.dir)?;
        let part = self.dir.join(Self::UPLOAD);
        let mut f = if offset == 0 {
            File::create(&part)?
        } else {
            std::fs::OpenOptions::new().write(true).open(&part)?
        };
        if f.metadata()?.len() != offset {
            return Err(invalid(
                "the upload's pieces came out of order: start again",
            ));
        }
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(body)
    }

    /// Removes the uploads a stop or a crash left while they were checked
    /// ([`Store::upload_done`]'s own names, each up to a whole release); how many. Only at
    /// the program's start: while it runs, one may be being checked. The upload still
    /// coming in ([`Store::UPLOAD`]) stays: the next one started writes over it.
    pub fn sweep_uploads(&self) -> usize {
        let Ok(dir) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        dir.flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_prefix("upload.")?.strip_suffix(".part"))
                    .and_then(|n| n.split_once('.'))
                    .is_some_and(|(pid, n)| digits(pid) && digits(n))
            })
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter(|e| std::fs::remove_file(e.path()).is_ok())
            .count()
    }

    /// The upload whole: [`Store::add`]ed.
    pub fn upload_done(&self) -> io::Result<Manifest> {
        // Checked under a name of its own: an upload started meanwhile (a piece at 0)
        // makes a new file instead of cutting this one short, and this one's refusal
        // removes this one only. (A `.part` name: left out of backups.)
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let checking = self
            .dir
            .join(format!("upload.{}.{n}.part", std::process::id()));
        std::fs::rename(self.dir.join(Self::UPLOAD), &checking)?;
        let r = self.add(&checking);
        if r.is_err() {
            let _ = std::fs::remove_file(&checking);
        }
        r
    }
}

#[cfg(test)]
mod tests;
