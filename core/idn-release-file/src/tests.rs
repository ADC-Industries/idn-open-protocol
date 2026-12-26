use super::*;
use idn_common::testing::TempDir;

/// A carrying application's releases (any name the rules take).
const P: &str = "example-player";
/// Another carrying application's.
const Q: &str = "other-app";

#[test]
fn signed_released_and_checked() {
    let dir = TempDir::new("release");
    let key = dir.join("release.key");
    let public = keygen(&key, None).unwrap();
    assert!(keygen(&key, None).is_err(), "never over an existing key");
    let (win, lin) = (dir.join("example-player-setup.exe"), dir.join("idn.tar.gz"));
    std::fs::write(&win, vec![7u8; 300_000]).unwrap();
    std::fs::write(&lin, b"linux programs").unwrap();
    let out = dir.join("idn-0.3.0.idnrelease");
    let m = make(
        &key,
        None,
        P,
        "0.3.0",
        "Simple mode, starters",
        &[
            ("windows-x86_64".into(), win.clone()),
            ("linux-x86_64".into(), lin.clone()),
        ],
        &out,
    )
    .unwrap();
    assert_eq!(m.packages[0].size, 300_000);
    // Trusted: opened; each package where the manifest says.
    let r = Release::open(&out, &[public]).unwrap();
    assert_eq!(r.manifest, m);
    assert_eq!(
        r.read_package("linux-x86_64", 0, 1 << 20).unwrap(),
        b"linux programs"
    );
    assert_eq!(r.read_package("linux-x86_64", 6, 3).unwrap(), b"pro");
    let mut got = Vec::new();
    for off in (0..300_000).step_by(65_536) {
        got.extend(r.read_package("windows-x86_64", off, 65_536).unwrap());
    }
    let back = dir.join("got.exe");
    std::fs::write(&back, &got).unwrap();
    check_package(&back, m.package("windows-x86_64").unwrap()).unwrap();
    // A machine checks the manifest itself.
    verify(&r.manifest_bytes, &r.signature, &[public]).unwrap();
    // Not trusted: another key, or none.
    let other = keygen(&dir.join("other.key"), None).unwrap();
    assert!(
        Release::open(&out, &[other])
            .unwrap_err()
            .to_string()
            .contains("isn't a trusted carrier key")
    );
    assert!(
        Release::open(&out, &[])
            .unwrap_err()
            .to_string()
            .contains("no release key")
    );
    // Changed: the manifest (a byte of it), a package, cut short.
    let mut b = std::fs::read(&out).unwrap();
    let at = MAGIC.len() + 4 + 20;
    b[at] ^= 1;
    std::fs::write(dir.join("x1"), &b).unwrap();
    assert!(Release::open(&dir.join("x1"), &[public]).is_err());
    let mut b = std::fs::read(&out).unwrap();
    let last = b.len() - 1;
    b[last] ^= 1;
    std::fs::write(dir.join("x2"), &b).unwrap();
    let r2 = Release::open(&dir.join("x2"), &[public]).unwrap();
    let lin2 = dir.join("lin2");
    std::fs::write(&lin2, r2.read_package("linux-x86_64", 0, 1 << 20).unwrap()).unwrap();
    assert!(check_package(&lin2, m.package("linux-x86_64").unwrap()).is_err());
    b.pop();
    std::fs::write(dir.join("x3"), &b).unwrap();
    assert!(Release::open(&dir.join("x3"), &[public]).is_err());
    // A key file with a passphrase: its public key without it; signing only with it.
    let sealed = dir.join("sealed.key");
    let sp = keygen(&sealed, Some("a long passphrase")).unwrap();
    assert_eq!(key_file_info(&sealed).unwrap(), (true, sp));
    assert_eq!(key_file_info(&key).unwrap(), (false, public));
    let pk = [("linux-x86_64".to_owned(), lin.clone())];
    let o2 = dir.join("sealed.idnrelease");
    assert!(
        make(&sealed, None, P, "0.3.1", "", &pk, &o2)
            .unwrap_err()
            .to_string()
            .contains("passphrase")
    );
    assert!(
        make(&sealed, Some("wrong"), P, "0.3.1", "", &pk, &o2)
            .unwrap_err()
            .to_string()
            .contains("wrong passphrase")
    );
    make(&sealed, Some("a long passphrase"), P, "0.3.1", "", &pk, &o2).unwrap();
    Release::open(&o2, &[sp]).unwrap();
    assert!(platform().contains('-'));
}

#[test]
fn a_release_says_its_product_and_track() {
    let m = Manifest {
        version: "0.3.0".into(),
        notes: String::new(),
        created: 1,
        key: "00".repeat(32),
        product: P.into(),
        packages: vec![],
        track: STABLE.into(),
    };
    assert_eq!(m.to_json()["product"], P);
    assert_eq!(m.to_json()["track"], STABLE);
    assert_eq!(Manifest::from_json(&m.to_json()).unwrap(), m);
    let i = Manifest {
        product: Q.into(),
        track: BETA.into(),
        ..m.clone()
    };
    assert_eq!(Manifest::from_json(&i.to_json()).unwrap(), i);
    // A manifest that names no product, or not one a carrier can be named, is refused.
    let mut v = m.to_json();
    v.as_object_mut().unwrap().remove("product");
    assert!(Manifest::from_json(&v).is_err());
    let long = "a".repeat(41);
    for bad in ["", "Example", "a b", "x/y", "a_b", long.as_str()] {
        v["product"] = json!(bad);
        assert!(Manifest::from_json(&v).is_err(), "{bad:?}");
    }
    // No track: stable.
    let mut v = m.to_json();
    v.as_object_mut().unwrap().remove("track");
    assert_eq!(Manifest::from_json(&v).unwrap().track, STABLE);
}

/// A release of `product`/`version` with one Linux package, made in `dir`: its path.
fn a_release(dir: &Path, key: &Path, product: &str, version: &str) -> PathBuf {
    let pkg = dir.join(format!("pkg-{version}"));
    std::fs::write(&pkg, format!("programs of {version}")).unwrap();
    let out = dir.join(format!("made-{version}"));
    make(
        key,
        None,
        product,
        version,
        "",
        &[("linux-x86_64".into(), pkg)],
        &out,
    )
    .unwrap();
    out
}

#[test]
fn versions_as_file_names() {
    for v in [
        "0.3.0",
        "0.3.0-rv9",
        "1.0.0+build.5",
        "v2_beta",
        "0.2.0-Ind4",
        // Only like a device name: a longer stem, or one after the first dot.
        "CONSOLE",
        "com10",
        "COMX",
        "LPT",
        "1.0.nul",
        "v1.CON",
    ] {
        assert!(safe_version(v), "{v}");
    }
    let long = "1".repeat(61);
    for v in [
        "",
        "../x",
        "a/b",
        ".hidden",
        "a b",
        "x\\y",
        "é",
        long.as_str(),
        // Windows device names, any case, as the stem before the first dot.
        "CON",
        "con",
        "Prn.1",
        "aux.2.0",
        "NUL",
        "nul.idnrelease",
        "COM1",
        "com9.0",
        "COM0",
        "lpt1",
        "LPT9.1.0",
        "Lpt0",
        "COM¹",
    ] {
        assert!(!safe_version(v), "{v}");
    }
}

#[test]
fn a_store_keeps_checked_releases_by_product_and_version() {
    let dir = TempDir::new("release-store");
    let key = dir.join("release.key");
    let public = keygen(&key, None).unwrap();
    let store = Store::new(dir.join("releases"))
        .with_keys(vec![public])
        .max_piece(4);
    assert!(store.list().is_empty());
    // Added: kept as its product's version's file, the upload gone.
    let up = a_release(&dir, &key, P, "0.3.0");
    assert_eq!(store.add(&up).unwrap().version, "0.3.0");
    assert!(!up.exists() && store.path(P, "0.3.0").unwrap().is_file());
    let r = store.open(P, "0.3.0").unwrap();
    assert_eq!(r.manifest.product, P);
    // Pieces: at most the store's largest.
    assert_eq!(
        store.piece(P, "0.3.0", "linux-x86_64", 0, 100).unwrap(),
        b"prog"
    );
    assert_eq!(store.piece(P, "0.3.0", "linux-x86_64", 4, 0).unwrap(), b"r");
    assert!(store.piece(P, "0.3.0", "windows-x86_64", 0, 4).is_err());
    assert_eq!(
        store
            .piece(P, "0.9.9", "linux-x86_64", 0, 4)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    // Another product's same version: not this one.
    assert_eq!(
        store.open(Q, "0.3.0").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    // Newest first by version; the newest for a product and track.
    store.add(&a_release(&dir, &key, P, "0.3.1")).unwrap();
    let versions: Vec<String> = store
        .list()
        .into_iter()
        .map(|r| r.manifest.version)
        .collect();
    assert_eq!(versions, ["0.3.1", "0.3.0"]);
    assert_eq!(
        store.newest_for(P, STABLE).unwrap().manifest.version,
        "0.3.1"
    );
    assert!(store.newest_for(Q, STABLE).is_none());
    // A file renamed by hand: not offered under the name it was given.
    std::fs::copy(
        store.path(P, "0.3.0").unwrap(),
        store.path(P, "0.4.0").unwrap(),
    )
    .unwrap();
    assert!(
        store
            .open(P, "0.4.0")
            .unwrap_err()
            .to_string()
            .contains("not example-player 0.4.0")
    );
    // Moved to another product's folder by hand: not that product's.
    std::fs::create_dir_all(store.dir().join(Q)).unwrap();
    std::fs::copy(
        store.path(P, "0.3.0").unwrap(),
        store.path(Q, "0.3.0").unwrap(),
    )
    .unwrap();
    assert!(store.open(Q, "0.3.0").is_err());
    assert_eq!(store.list().len(), 2);
    // Names that leave the folder: refused before any file is touched.
    for v in ["../x", "a/b", ""] {
        assert_eq!(
            store.open(P, v).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{v}"
        );
        assert!(
            store.remove(P, v).is_err() && store.path(P, v).is_none(),
            "{v}"
        );
    }
    for p in ["..", "a/b", "", "Example"] {
        assert!(store.path(p, "1.0").is_none(), "{p}");
        assert!(store.open(p, "1.0").is_err(), "{p}");
    }
    // Removed: once.
    assert!(store.remove(P, "0.4.0").unwrap());
    assert!(!store.remove(P, "0.4.0").unwrap());
}

/// Two carrying applications' releases of the same version: each kept, opened and
/// served as its own.
#[test]
fn two_products_same_version_kept_apart() {
    let dir = TempDir::new("release-store-two");
    let key = dir.join("release.key");
    let public = keygen(&key, None).unwrap();
    let store = Store::new(dir.join("releases")).with_keys(vec![public]);
    let pkg = |name: &str, body: &str| {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    };
    for (product, body) in [(P, "player's programs"), (Q, "other app's")] {
        let out = dir.join(format!("{product}.idnrelease"));
        make(
            &key,
            None,
            product,
            "1.0.0",
            "",
            &[("linux-x86_64".into(), pkg(&format!("pkg-{product}"), body))],
            &out,
        )
        .unwrap();
        store.add(&out).unwrap();
    }
    assert_eq!(store.list().len(), 2);
    assert_eq!(
        store.piece(P, "1.0.0", "linux-x86_64", 0, 100).unwrap(),
        b"player's programs"
    );
    assert_eq!(
        store.piece(Q, "1.0.0", "linux-x86_64", 0, 100).unwrap(),
        b"other app's"
    );
    assert!(store.remove(P, "1.0.0").unwrap());
    assert!(store.open(Q, "1.0.0").is_ok(), "the other product's kept");
}

#[test]
fn versions_compare_as_versions() {
    use std::cmp::Ordering::*;
    for (a, b) in [
        ("0.10.0", "0.9.0"),
        ("1.0.0", "1.0.0-rc1"),
        ("1.0.0-rc2", "1.0.0-rc1"),
        ("1.0.0-rc10", "1.0.0-rc9"),
        ("0.3.9-Beta29", "0.3.8-Beta18"),
        ("0.2.0-Alpha85", "0.2.0-Alpha9"),
        ("v2.0", "1.9"),
        ("1.0.1", "1.0"),
        ("10-beta", "2"),
    ] {
        assert_eq!(compare_versions(a, b), Greater, "{a} > {b}");
        assert_eq!(compare_versions(b, a), Less, "{b} < {a}");
    }
    assert_eq!(compare_versions("1.0.0", "1.0.0"), Equal);
    assert_ne!(
        compare_versions("1.0.0+a", "1.0.0+b"),
        Equal,
        "text breaks a tie"
    );
}

/// Newest is the highest version, not the latest signed.
#[test]
fn newest_by_version_not_by_signing_time() {
    let dir = TempDir::new("release-store-newest");
    let key = dir.join("release.key");
    let public = keygen(&key, None).unwrap();
    let store = Store::new(dir.join("releases")).with_keys(vec![public]);
    // 2.0.0 signed first, a fix to 1.9.1 signed after it.
    store.add(&a_release(&dir, &key, P, "2.0.0")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    store.add(&a_release(&dir, &key, P, "1.9.1")).unwrap();
    assert_eq!(
        store.newest_for(P, STABLE).unwrap().manifest.version,
        "2.0.0"
    );
    let versions: Vec<String> = store
        .list()
        .into_iter()
        .map(|r| r.manifest.version)
        .collect();
    assert_eq!(versions, ["2.0.0", "1.9.1"]);
}

#[test]
fn a_store_refuses_what_doesnt_check_out() {
    let dir = TempDir::new("release-store-refused");
    let key = dir.join("release.key");
    let public = keygen(&key, None).unwrap();
    let store = Store::new(dir.join("releases")).with_keys(vec![public]);
    // Signed with a key the store doesn't trust.
    let other = dir.join("other.key");
    keygen(&other, None).unwrap();
    let up = a_release(&dir, &other, Q, "0.3.0");
    assert_eq!(
        store.add(&up).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(!up.exists());
    // Changed after it was signed (its last byte): refused at once, not offered.
    let up = a_release(&dir, &key, Q, "0.3.0");
    let mut b = std::fs::read(&up).unwrap();
    *b.last_mut().unwrap() ^= 1;
    std::fs::write(&up, &b).unwrap();
    let e = store.add(&up).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    assert!(e.to_string().contains("doesn't match"), "{e}");
    assert!(!up.exists());
    assert!(store.open(Q, "0.3.0").is_err());
    // Whole: taken.
    let up = a_release(&dir, &key, Q, "0.3.0");
    store.add(&up).unwrap();
    // Larger than the store takes.
    let small = store.clone().max_size(10);
    let up = a_release(&dir, &key, Q, "0.3.1");
    assert!(small.add(&up).unwrap_err().to_string().contains("larger"));
    assert!(!up.exists());
    // A kept file signed with a key the store doesn't trust (put there by hand): not
    // opened, not listed.
    let stray = a_release(&dir, &other, P, "0.5.0");
    let to = store.path(P, "0.5.0").unwrap();
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(&stray, &to).unwrap();
    assert!(store.open(P, "0.5.0").is_err());
    assert_eq!(store.list().len(), 1);
}

#[test]
fn any_carriers_product_and_a_sites_carrier_keys() {
    let dir = TempDir::new("release-store-carriers");
    let (k1, k2) = (dir.join("one.key"), dir.join("two.key"));
    let (p1, p2) = (keygen(&k1, None).unwrap(), keygen(&k2, None).unwrap());
    // Product names: the carrying application's, kept short and plain.
    let (forty, long) = ("a".repeat(40), "a".repeat(41));
    for good in ["example-player", "a", "app2", forty.as_str()] {
        assert!(valid_product(good), "{good:?}");
    }
    for bad in ["", "Example", "a b", "a_b", "x/y", "é", long.as_str()] {
        assert!(!valid_product(bad), "{bad:?}");
    }
    let pkg = dir.join("pkg");
    std::fs::write(&pkg, b"x").unwrap();
    let one = [("linux-x86_64".to_owned(), pkg.clone())];
    assert!(make(&k1, None, "Bad Name", "1.0", "", &one, &dir.join("o")).is_err());
    assert!(make(&k1, None, "", "1.0", "", &one, &dir.join("o")).is_err());
    // Two carriers' releases in one store, each signed with its own key.
    let site = dir.join("site");
    assert!(read_carrier_keys(&site).unwrap().is_empty());
    let both = vec![(P.to_owned(), p1), (Q.to_owned(), p2)];
    write_carrier_keys(&site, &both).unwrap();
    assert_eq!(read_carrier_keys(&site).unwrap(), both);
    assert!(write_carrier_keys(&site, &[("Bad Name".into(), p1)]).is_err());
    assert_eq!(
        read_carrier_keys(&site).unwrap(),
        both,
        "a refused change writes nothing"
    );
    let keys = site_keys(&site);
    assert_eq!(keys, both, "each once, with its product");
    let store = Store::new(site.join("releases")).with_product_keys(keys);
    assert_eq!(store.key_count(), 2);
    store.add(&a_release(&dir, &k1, P, "1.0.0")).unwrap();
    store.add(&a_release(&dir, &k2, Q, "2.0.0")).unwrap();
    assert_eq!(store.list().len(), 2);
    assert_eq!(
        store.newest_for(P, STABLE).unwrap().manifest.version,
        "1.0.0"
    );
    assert_eq!(
        store.newest_for(Q, STABLE).unwrap().manifest.version,
        "2.0.0"
    );
    // A carrier's key used for another product's release: refused as it comes.
    let up = a_release(&dir, &k1, Q, "3.0.0");
    let e = store.add(&up).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    assert!(e.to_string().contains("another product's key"), "{e}");
    assert!(!up.exists() && store.open(Q, "3.0.0").is_err());
    // The keys taken away: the releases no longer open.
    write_carrier_keys(&site, &[]).unwrap();
    assert!(!site.join(CARRIER_KEYS).exists());
    let store = store.with_product_keys(site_keys(&site));
    assert!(store.list().is_empty());
    // A key as hex; a keys file line that isn't PRODUCT HEXKEY left out.
    assert_eq!(
        parse_key(&format!(" {} ", idn_common::hex::hex(&p1))),
        Some(p1)
    );
    assert_eq!(parse_key("abcd"), None);
    std::fs::write(
        site.join(CARRIER_KEYS),
        format!(
            "# c\n{}\n{P} {}\n",
            idn_common::hex::hex(&p2),
            idn_common::hex::hex(&p1)
        ),
    )
    .unwrap();
    assert_eq!(read_carrier_keys(&site).unwrap(), vec![(P.to_owned(), p1)]);
    assert_eq!(
        parse_product_key(&format!("{Q}:{}", idn_common::hex::hex(&p2)), ':'),
        Some((Q.to_owned(), p2))
    );
    assert_eq!(parse_product_key(&idn_common::hex::hex(&p2), ':'), None);
}

#[test]
fn a_store_takes_uploads_in_order() {
    let dir = TempDir::new("release-store-upload");
    let key = dir.join("release.key");
    let public = keygen(&key, None).unwrap();
    let store = Store::new(dir.join("releases")).with_keys(vec![public]);
    let part = store.dir().join(Store::UPLOAD);
    store.upload_piece(0, b"abc").unwrap();
    assert!(store.upload_piece(10, b"x").is_err());
    store.upload_piece(3, b"def").unwrap();
    assert_eq!(std::fs::read(&part).unwrap(), b"abcdef");
    // Not a release: refused, and gone.
    assert!(store.upload_done().is_err());
    assert!(!part.exists());
    // (Checked under a name of its own, which is gone too.)
    assert_eq!(std::fs::read_dir(store.dir()).unwrap().count(), 0);
    // A release in pieces.
    let b = std::fs::read(a_release(&dir, &key, P, "0.3.0")).unwrap();
    for (i, c) in b.chunks(100).enumerate() {
        store.upload_piece(i as u64 * 100, c).unwrap();
    }
    assert_eq!(store.upload_done().unwrap().version, "0.3.0");
    assert!(store.open(P, "0.3.0").is_ok() && !part.exists());
    // Larger than the store takes: refused before it is written.
    let small = store.clone().max_size(5);
    assert!(small.upload_piece(0, b"123456").is_err());
}

/// Uploads left half checked by a crash go at the start, whichever process left them; the
/// one coming in and the releases stay.
#[test]
fn uploads_a_crash_left_are_swept() {
    let dir = TempDir::new("release-store-sweep");
    let store = Store::new(dir.join("releases"));
    assert_eq!(store.sweep_uploads(), 0, "no folder yet");
    store.upload_piece(0, b"abc").unwrap();
    let mine = format!("upload.{}.0.part", std::process::id());
    let stays = [Store::UPLOAD, "upload.x.1.part", "app-1.0.0.idnrelease"];
    for n in [mine.as_str(), "upload.1.7.part", stays[1], stays[2]] {
        std::fs::write(store.dir().join(n), b"x").unwrap();
    }
    assert_eq!(store.sweep_uploads(), 2);
    assert!(stays.iter().all(|n| store.dir().join(n).exists()));
    assert_eq!(std::fs::read_dir(store.dir()).unwrap().count(), 3);
}

/// A release and a key file put together here byte by byte, as the format says, are read;
/// and one made is these bytes too. (Made and read by one build only, a changed format
/// would go unseen, and the machines and keys out there refuse it.)
#[test]
fn a_release_from_before_still_opens() {
    use idn_common::hex::{hex, unhex};
    let dir = TempDir::new("release-fixed");
    // RFC 8032's first test key, and SHA-256's "abc".
    let seed = unhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").unwrap();
    const PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let public: [u8; 32] = unhex(PUBLIC).unwrap().try_into().unwrap();
    let key = Ed25519KeyPair::from_seed_and_public_key(&seed, &public).unwrap();
    let sign = |manifest: &[u8]| {
        let signed = [&b"IDNRELEASE/1\n"[..], manifest].concat();
        let digest = ring::digest::digest(&ring::digest::SHA256, &signed);
        key.sign(digest.as_ref()).as_ref().to_vec()
    };
    let whole = |manifest: &[u8]| {
        let len = (manifest.len() as u32).to_be_bytes();
        [
            &b"IDNRELEASE/1\n"[..],
            &len,
            manifest,
            &sign(manifest),
            b"abc",
        ]
        .concat()
    };
    let manifest = format!(
        r#"{{"version":"0.3.0","notes":"What is new","created":1700000000,"key":"{PUBLIC}","product":"example-player","track":"beta","packages":[{{"platform":"linux-x86_64","name":"idn.tar.gz","size":3,"sha256":"{ABC}"}}]}}"#
    );
    let file = dir.join("before.idnrelease");
    std::fs::write(&file, whole(manifest.as_bytes())).unwrap();
    let r = Release::open(&file, &[public]).unwrap();
    let want = Manifest {
        version: "0.3.0".into(),
        notes: "What is new".into(),
        created: 1_700_000_000,
        key: PUBLIC.into(),
        product: P.into(),
        packages: vec![Package {
            platform: "linux-x86_64".into(),
            name: "idn.tar.gz".into(),
            size: 3,
            sha256: ABC.into(),
        }],
        track: "beta".into(),
    };
    assert_eq!(r.manifest, want);
    r.check_packages().unwrap();
    assert_eq!(r.read_package("linux-x86_64", 0, 100).unwrap(), b"abc");
    // The key in a file with no passphrase (PKCS#8, version 2), and the head of one with
    // (its public key is read without the passphrase).
    let plain = [
        &unhex("3051020101300506032b657004220420").unwrap()[..],
        &seed,
        &unhex("812100").unwrap(),
        &public,
    ]
    .concat();
    let (key_file, sealed) = (dir.join("plain.key"), dir.join("sealed.key"));
    std::fs::write(&key_file, plain).unwrap();
    assert_eq!(key_file_info(&key_file).unwrap(), (false, public));
    let head = [&b"IDNRELEASEKEY/1\n"[..], &public, &[0u8; 76]].concat();
    std::fs::write(&sealed, head).unwrap();
    assert_eq!(key_file_info(&sealed).unwrap(), (true, public));
    // One made with that key: the same layout, names and signature.
    let package = dir.join("idn.tar.gz");
    std::fs::write(&package, b"abc").unwrap();
    let out = dir.join("now.idnrelease");
    let packages = [("linux-x86_64".to_owned(), package)];
    let m = make(
        &key_file,
        None,
        "example-player@beta",
        "0.3.0",
        "What is new",
        &packages,
        &out,
    )
    .unwrap();
    assert_eq!(m.key, hex(&public));
    let made = std::fs::read(&out).unwrap();
    let len = u32::from_be_bytes(made[13..17].try_into().unwrap()) as usize;
    let manifest_made = &made[17..17 + len];
    assert_eq!(made, whole(manifest_made));
    let mut v: Value = serde_json::from_slice(manifest_made).unwrap();
    v["created"] = 1_700_000_000.into();
    let before: Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(v, before);
}
