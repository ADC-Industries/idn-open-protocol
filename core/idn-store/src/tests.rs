//! The store's tests: one set run on redb always, and on Postgres when `IDN_TEST_POSTGRES`
//! names a database to test in (`postgres://user:password@host/db`; each run makes a
//! schema of its own and drops it).

use super::*;
use ::redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition};
use idn_common::testing::TempDir;

const BYTES: Table<str, [u8]> = Table::new("t_bytes");
const NUMS: Table<u64, [u8]> = Table::new("t_nums");
const MANY: Table<u64, u64> = Table::new("t_many");
const SEEN: Table<[u8], i64> = Table::new("t_seen");
const COUNTS: Table<str, u64> = Table::new("t_counts");
const TAGS: Table<u64, str> = Table::new("t_tags");
const RETRIES: Table<u64, u32> = Table::new("t_retries");
const CHANNELS: Table<u32, [u8]> = Table::new("t_channels");
const OUT: Table<[u8], [u8]> = Table::new("t_out");
const NEVER: Table<str, str> = Table::new("t_never_made");
const LATER: Table<str, str> = Table::new("t_made_later");

fn keys<K, V>(rows: Vec<(K, V)>) -> Vec<K> {
    rows.into_iter().map(|(k, _)| k).collect()
}

/// Everything IDN's programs do with their stores, on `s` (empty at the start).
fn exercise(s: &Store) {
    // Each type in and out; a write's reads see its own changes.
    s.write(|w| {
        w.insert(BYTES, "a", b"one".as_slice())?;
        w.insert(COUNTS, "inbox", &7)?;
        w.insert(SEEN, b"k1".as_slice(), &-5)?;
        w.insert(TAGS, &1, "plant=PD")?;
        w.insert(RETRIES, &3, &2)?;
        w.insert(CHANNELS, &9, b"ch".as_slice())?;
        assert_eq!(w.get(COUNTS, "inbox")?, Some(7));
        w.insert(COUNTS, "inbox", &8)?;
        assert_eq!(w.get(COUNTS, "inbox")?, Some(8));
        Ok(())
    })
    .unwrap();
    s.read(|r| {
        assert_eq!(r.get(BYTES, "a")?, Some(b"one".to_vec()));
        assert_eq!(r.get(BYTES, "b")?, None);
        assert_eq!(r.get(COUNTS, "inbox")?, Some(8));
        assert_eq!(r.get(SEEN, b"k1".as_slice())?, Some(-5));
        assert_eq!(r.get(TAGS, &1)?.as_deref(), Some("plant=PD"));
        assert_eq!(r.get(RETRIES, &3)?, Some(2));
        assert_eq!(r.get(CHANNELS, &9)?, Some(b"ch".to_vec()));
        Ok(())
    })
    .unwrap();

    // Integer keys in number order (big-endian in Postgres sorts as redb does).
    s.write(|w| {
        for k in [256u64, 1, u64::MAX, 65536, 255, 0] {
            w.insert(NUMS, &k, &k.to_be_bytes()[..])?;
        }
        Ok(())
    })
    .unwrap();
    s.read(|r| {
        assert_eq!(
            keys(r.range(NUMS, .., usize::MAX)?),
            [0, 1, 255, 256, 65536, u64::MAX]
        );
        assert_eq!(keys(r.range(NUMS, 2..=65536, 10)?), [255, 256, 65536]);
        assert_eq!(keys(r.range(NUMS, 2.., 2)?), [255, 256]);
        assert_eq!(keys(r.range_rev(NUMS, ..256, 2)?), [255, 1]);
        assert_eq!(r.first(NUMS)?.map(|(k, _)| k), Some(0));
        assert_eq!(r.last(NUMS)?.map(|(k, _)| k), Some(u64::MAX));
        assert_eq!(r.len(NUMS)?, 6);
        assert_eq!(r.count(NUMS, 1..u64::MAX)?, 4);
        assert!(!r.is_empty(NUMS)?);
        assert_eq!(r.get(NUMS, &65536)?, Some(65536u64.to_be_bytes().to_vec()));
        Ok(())
    })
    .unwrap();

    // Text keys as UTF-8 bytes; byte keys by prefix (a machine's down-link items).
    s.write(|w| {
        for k in ["b", "a", "ba", "é", "z", "B"] {
            w.insert(BYTES, k, k.as_bytes())?;
        }
        for (fp, seq) in [("m1", 2u64), ("m2", 1), ("m1", 1), ("m1", 3)] {
            let mut k = fp.as_bytes().to_vec();
            k.extend_from_slice(&seq.to_be_bytes());
            w.insert(OUT, k.as_slice(), b"item".as_slice())?;
        }
        Ok(())
    })
    .unwrap();
    s.read(|r| {
        assert_eq!(
            keys(r.range(BYTES, .., 100)?),
            ["B", "a", "b", "ba", "z", "é"]
        );
        let from = b"m1".to_vec();
        let mut to = from.clone();
        to.extend_from_slice(&[0xff; 8]);
        let m1 = keys(r.range(OUT, from.as_slice()..=to.as_slice(), 100)?);
        assert_eq!(m1.len(), 3);
        assert_eq!(&m1[0][2..], &1u64.to_be_bytes());
        assert_eq!(&m1[2][2..], &3u64.to_be_bytes());
        assert_eq!(r.count(OUT, from.as_slice()..=to.as_slice())?, 3);
        // The same ranges as a pair of bounds, and over text keys.
        let half_open = (
            Bound::Included(from.as_slice()),
            Bound::Excluded(to.as_slice()),
        );
        assert_eq!(r.count(OUT, half_open)?, 3);
        assert_eq!(keys(r.range(BYTES, "a".."b", 100)?), ["a"]);
        assert_eq!(keys(r.range(BYTES, "b"..="ba", 100)?), ["b", "ba"]);
        assert_eq!(keys(r.range_rev(BYTES, .."a", 1)?), ["B"]);
        Ok(())
    })
    .unwrap();

    // More rows than a page: scans, retain and ranges removed walk them all.
    s.write(|w| {
        for i in 0..1300u64 {
            w.insert(MANY, &i, &(i * 10))?;
        }
        Ok(())
    })
    .unwrap();
    s.read(|r| {
        let mut seen = Vec::new();
        r.scan(MANY, .., false, |k, v| {
            assert_eq!(v, k * 10);
            seen.push(k);
            Ok(true)
        })?;
        assert_eq!(seen, (0..1300).collect::<Vec<_>>());
        let mut back = Vec::new();
        r.scan(MANY, 100..700, true, |k, _| {
            back.push(k);
            Ok(true)
        })?;
        assert_eq!(back, (100..700).rev().collect::<Vec<_>>());
        let mut n = 0;
        r.scan(MANY, .., false, |_, _| {
            n += 1;
            Ok(n < 10)
        })?;
        assert_eq!(n, 10);
        Ok(())
    })
    .unwrap();
    let gone = s.write(|w| w.retain(MANY, |k, _| k % 2 == 0)).unwrap();
    assert_eq!(gone, 650);
    let gone = s.write(|w| w.remove_range(MANY, ..=99)).unwrap();
    assert_eq!(gone, 50);
    s.read(|r| {
        assert_eq!(r.len(MANY)?, 600);
        assert_eq!(r.first(MANY)?, Some((100, 1000)));
        Ok(())
    })
    .unwrap();
    let (first, last, old) = s
        .write(|w| Ok((w.pop_first(MANY)?, w.pop_last(MANY)?, w.remove(MANY, &500)?)))
        .unwrap();
    assert_eq!(first, Some((100, 1000)));
    assert_eq!(last, Some((1298, 12980)));
    assert_eq!(old, Some(5000));
    assert_eq!(s.write(|w| w.remove(MANY, &500)).unwrap(), None);
    assert_eq!(s.write(|w| w.clear(MANY)).unwrap(), 597);
    assert!(s.read(|r| r.is_empty(MANY)).unwrap());

    // An error or a panic keeps nothing of the write.
    let e = s.write(|w| {
        w.insert(BYTES, "lost", b"x".as_slice())?;
        Err::<(), _>(idn_common::err::other("refused"))
    });
    assert!(e.is_err());
    let s2 = s.clone();
    let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _ = s2.write(|w| -> io::Result<()> {
            w.insert(BYTES, "lost", b"x".as_slice())?;
            panic!("a bug mid-write")
        });
    }));
    assert!(p.is_err());
    assert_eq!(s.read(|r| r.get(BYTES, "lost")).unwrap(), None);
    // The store goes on after both.
    s.write(|w| w.insert(BYTES, "after", b"y".as_slice()))
        .unwrap();

    // A write inside a write is an error, not a wait for ever; a read inside one is fine.
    let r = s.write(|_| {
        assert!(s.write(|_| Ok(())).is_err());
        assert_eq!(s.read(|r| r.get(BYTES, "after"))?, Some(b"y".to_vec()));
        Ok(())
    });
    assert!(r.is_ok());
    // A read inside a read.
    s.read(|_| s.read(|r| r.get(BYTES, "after")).map(drop))
        .unwrap();

    // A read inside a write sees what is committed, the write's own reads its changes; and
    // threads holding every reader while they wait for the writer don't stop it (4: the
    // most readers a Postgres store has).
    let (tx, rx) = std::sync::mpsc::channel();
    let mut waiting = Vec::new();
    s.write(|w| {
        w.insert(BYTES, "inner", b"i".as_slice())?;
        for _ in 0..4 {
            let (s, tx) = (s.clone(), tx.clone());
            waiting.push(std::thread::spawn(move || {
                s.read(|_| {
                    let _ = tx.send(());
                    s.write(|w| w.insert(BYTES, "later", b"l".as_slice()))
                })
            }));
        }
        for _ in 0..4 {
            rx.recv().unwrap();
        }
        assert_eq!(s.read(|r| r.get(BYTES, "inner"))?, None);
        assert_eq!(w.get(BYTES, "inner")?, Some(b"i".to_vec()));
        Ok(())
    })
    .unwrap();
    for t in waiting {
        t.join().unwrap().unwrap();
    }
    assert_eq!(
        s.read(|r| r.get(BYTES, "later")).unwrap(),
        Some(b"l".to_vec())
    );

    // A write's reads of a table never written don't make it.
    s.write(|w| {
        assert_eq!(w.get(NEVER, "x")?, None);
        assert!(w.range(NEVER, .., 10)?.is_empty());
        assert_eq!(w.len(NEVER)?, 0);
        assert!(w.last(NEVER)?.is_none());
        Ok(())
    })
    .unwrap();
    // One read missing, then made in the same write: its rows read back there (what a
    // write knows of its tables follows what it makes), and again after.
    s.write(|w| {
        assert_eq!(w.get(LATER, "k")?, None);
        w.insert(LATER, "k", "v")?;
        assert_eq!(w.get(LATER, "k")?.as_deref(), Some("v"));
        assert_eq!(w.len(LATER)?, 1);
        w.insert(LATER, "l", "w")?;
        assert_eq!(keys(w.range(LATER, .., 10)?), ["k", "l"]);
        Ok(())
    })
    .unwrap();
    assert_eq!(s.read(|r| r.len(LATER)).unwrap(), 2);

    // A table never written reads as empty.
    s.read(|r| {
        assert_eq!(r.get(NEVER, "x")?, None);
        assert!(r.range(NEVER, .., 10)?.is_empty());
        assert_eq!(r.len(NEVER)?, 0);
        assert!(r.first(NEVER)?.is_none());
        let t = r.tables()?;
        assert!(t.iter().any(|n| n == "t_bytes"));
        assert!(!t.iter().any(|n| n == "t_never_made"));
        Ok(())
    })
    .unwrap();

    // Reads on other threads meanwhile see only what was committed.
    let s3 = s.clone();
    s.write(|w| {
        w.insert(BYTES, "pending", b"p".as_slice())?;
        let seen = std::thread::spawn(move || s3.read(|r| r.get(BYTES, "pending")))
            .join()
            .unwrap()?;
        assert_eq!(seen, None);
        Ok(())
    })
    .unwrap();
    assert!(s.read(|r| r.get(BYTES, "pending")).unwrap().is_some());
}

#[test]
fn redb_does_all_the_store_does() {
    let d = TempDir::new("kv-redb");
    let s = Store::open(&Backend::Redb(d.join("site.redb"))).unwrap();
    assert!(!s.is_postgres());
    exercise(&s);
    // A table made at the start is there while empty (and a snapshot copies it).
    const MADE: Table<u32, [u8]> = Table::new("t_made");
    s.write(|w| w.create_table(MADE)).unwrap();
    assert!(
        s.read(|r| r.tables())
            .unwrap()
            .iter()
            .any(|n| n == "t_made")
    );
    assert!(s.read(|r| r.is_empty(MADE)).unwrap());
    // Nothing for files on redb: the folder is the store.
    assert_eq!(s.files_sync(d.path()).unwrap(), 0);
    let now = std::time::Instant::now();
    assert_eq!(s.files_sync_last(d.path(), now).unwrap(), 0);
    assert!(!s.restored().unwrap());
    s.clear_restored().unwrap();
}

/// A key of `n` bytes that doesn't get shorter when it is compressed.
fn random_key(n: usize) -> String {
    let mut k = idn_open_protocol::random::token_hex(n.div_ceil(2));
    k.truncate(n);
    k
}

/// What a write keeps when one of its calls is refused or fails, on `s`: a key too long is
/// refused the same by every backend, whatever it holds, and the write goes on without it;
/// after a call the store itself failed nothing is kept, passed over or not.
fn refuses_and_fails(s: &Store) {
    s.write(|w| w.insert(BYTES, &random_key(KEY_MOST), b"longest".as_slice()))
        .unwrap();
    for k in [random_key(KEY_MOST + 1), random_key(3000), "a".repeat(3000)] {
        let e = s
            .write(|w| w.insert(BYTES, &k, b"x".as_slice()))
            .unwrap_err();
        assert_eq!(idn_common::code::code_of(&e), Code::TooLarge, "{e}");
        s.write(|w| {
            assert!(w.insert(BYTES, &k, b"x".as_slice()).is_err());
            w.insert(BYTES, "beside a long one", b"y".as_slice())
        })
        .unwrap();
        s.read(|r| {
            assert_eq!(r.get(BYTES, &k)?, None);
            assert!(r.get(BYTES, "beside a long one")?.is_some());
            Ok(())
        })
        .unwrap();
        s.write(|w| w.remove(BYTES, "beside a long one")).unwrap();
    }
    assert_eq!(s.failing_since_ms(), None, "a refusal isn't the store's");
}

#[test]
fn redb_refuses_a_long_key_and_keeps_nothing_after_a_failure() {
    let d = TempDir::new("kv-long-key");
    let s = Store::open_redb(&d.join("a.redb")).unwrap();
    refuses_and_fails(&s);
    // A call that fails in redb: the table opened as one of other types.
    const OTHER: Table<str, u64> = Table::new("t_bytes");
    let e = s
        .write(|w| {
            w.insert(TAGS, &1, "before")?;
            assert!(w.insert(OTHER, "a", &1).is_err());
            w.insert(TAGS, &2, "after")
        })
        .unwrap_err();
    assert!(e.to_string().contains(NOTHING_KEPT), "{e}");
    assert_eq!(s.read(|r| r.len(TAGS)).unwrap(), 0);
    s.write(|w| w.insert(TAGS, &1, "again")).unwrap();
    assert_eq!(s.failing_since_ms(), None);
}

/// A file from before keys had a limit is copied whole into another file.
#[test]
fn a_copy_into_a_file_has_every_row() {
    let d = TempDir::new("kv-long-copy");
    let path = d.join("a.redb");
    let long = random_key(3000);
    {
        let db = ::redb::Database::create(&path).unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(TableDefinition::<&str, &[u8]>::new("t_bytes"))
            .unwrap()
            .insert(long.as_str(), b"x".as_slice())
            .unwrap();
        w.commit().unwrap();
    }
    let a = Store::open_redb(&path).unwrap();
    let b = Store::open_redb(&d.join("b.redb")).unwrap();
    assert_eq!(a.read(|r| copy_table(r, &b, BYTES, 10)).unwrap(), 1);
    let c = Store::open_redb(&d.join("c.redb")).unwrap();
    a.read(|r| c.write(|w| copy_table_in(r, w, BYTES))).unwrap();
    for s in [&b, &c] {
        assert!(s.read(|r| r.get(BYTES, &long)).unwrap().is_some());
    }
}

/// A state folder written before the store existed opens through it unchanged, and what
/// the store writes reads back with the old definitions (an older Site Manager).
#[test]
fn redb_files_from_before_the_store_open_unchanged() {
    let d = TempDir::new("kv-redb-compat");
    let path = d.join("site.redb");
    {
        let db = ::redb::Database::create(&path).unwrap();
        let w = db.begin_write().unwrap();
        {
            let mut t = w
                .open_table(TableDefinition::<&str, &[u8]>::new("tokens"))
                .unwrap();
            t.insert("id1", b"rec".as_slice()).unwrap();
            let mut c = w
                .open_table(TableDefinition::<&str, u64>::new("counts"))
                .unwrap();
            c.insert("inbox", 41u64).unwrap();
            let mut i = w
                .open_table(TableDefinition::<u64, &[u8]>::new("inbox"))
                .unwrap();
            i.insert(5u64, b"x".as_slice()).unwrap();
            let mut s = w
                .open_table(TableDefinition::<&[u8], i64>::new("seen"))
                .unwrap();
            s.insert(b"k".as_slice(), -1i64).unwrap();
            let mut g = w
                .open_table(TableDefinition::<u64, &str>::new("inbox_tags"))
                .unwrap();
            g.insert(5u64, "a=b").unwrap();
            let mut r = w
                .open_table(TableDefinition::<u64, u32>::new("stream_retries"))
                .unwrap();
            r.insert(5u64, 2u32).unwrap();
        }
        w.commit().unwrap();
    }
    const TOKENS: Table<str, [u8]> = Table::new("tokens");
    const COUNTS: Table<str, u64> = Table::new("counts");
    const INBOX: Table<u64, [u8]> = Table::new("inbox");
    const SEEN: Table<[u8], i64> = Table::new("seen");
    const INBOX_TAGS: Table<u64, str> = Table::new("inbox_tags");
    const STREAM_RETRIES: Table<u64, u32> = Table::new("stream_retries");
    {
        let s = Store::open_redb(&path).unwrap();
        s.read(|r| {
            assert_eq!(r.get(TOKENS, "id1")?, Some(b"rec".to_vec()));
            assert_eq!(r.get(COUNTS, "inbox")?, Some(41));
            assert_eq!(r.get(INBOX, &5)?, Some(b"x".to_vec()));
            assert_eq!(r.get(SEEN, b"k".as_slice())?, Some(-1));
            assert_eq!(r.get(INBOX_TAGS, &5)?.as_deref(), Some("a=b"));
            assert_eq!(r.get(STREAM_RETRIES, &5)?, Some(2));
            Ok(())
        })
        .unwrap();
        s.write(|w| {
            w.insert(COUNTS, "inbox", &42)?;
            w.insert(INBOX, &6, b"y".as_slice())
        })
        .unwrap();
    }
    let db = ::redb::Database::open(&path).unwrap();
    let r = db.begin_read().unwrap();
    let c = r
        .open_table(TableDefinition::<&str, u64>::new("counts"))
        .unwrap();
    assert_eq!(c.get("inbox").unwrap().map(|v| v.value()), Some(42));
    let i = r
        .open_table(TableDefinition::<u64, &[u8]>::new("inbox"))
        .unwrap();
    assert_eq!(
        i.get(6u64).unwrap().map(|v| v.value().to_vec()),
        Some(b"y".to_vec())
    );
}

#[test]
fn tables_copy_between_stores() {
    let d = TempDir::new("kv-copy");
    let a = Store::open_redb(&d.join("a.redb")).unwrap();
    let b = Store::open_redb(&d.join("b.redb")).unwrap();
    a.write(|w| {
        for i in 0..1000u64 {
            w.insert(MANY, &i, &i)?;
        }
        Ok(())
    })
    .unwrap();
    let n = a.read(|r| copy_table(r, &b, MANY, 300)).unwrap();
    assert_eq!(n, 1000);
    assert_eq!(b.read(|r| r.len(MANY)).unwrap(), 1000);
    assert_eq!(b.read(|r| r.last(MANY)).unwrap(), Some((999, 999)));
}

#[test]
fn encodings_sort_as_redb_sorts() {
    let mut nums = [0u64, 1, 255, 256, 1 << 40, u64::MAX];
    let mut enc: Vec<Vec<u8>> = nums.iter().map(u64::encode).collect();
    enc.sort();
    nums.sort();
    assert_eq!(enc, nums.iter().map(u64::encode).collect::<Vec<_>>());
    assert_eq!(u64::decode(&u64::encode(&77)).unwrap(), 77);
    assert_eq!(i64::decode(&i64::encode(&-77)).unwrap(), -77);
    assert_eq!(u32::decode(&u32::encode(&7)).unwrap(), 7);
    assert!(u64::decode(&[1, 2, 3]).is_err());
    assert!(str::decode(&[0xff]).is_err());
    assert_eq!(str::decode("é".as_bytes()).unwrap(), "é");
}

#[test]
fn the_backend_comes_from_the_environment() {
    // Unset in the tests' environment: the redb file given.
    if idn_common::switches::value("IDN_STORE").is_none() {
        let b = Backend::from_env(Path::new("/x/site.redb")).unwrap();
        match &b {
            Backend::Redb(p) => assert_eq!(p, Path::new("/x/site.redb")),
            #[cfg(feature = "postgres")]
            Backend::Postgres(_) => panic!("redb expected"),
        }
        // Another part's store beside it: its own file.
        match b
            .sibling(Path::new("/x/voice/voice.redb"), "voice")
            .unwrap()
        {
            Backend::Redb(p) => assert_eq!(p, Path::new("/x/voice/voice.redb")),
            #[cfg(feature = "postgres")]
            Backend::Postgres(_) => panic!("redb expected"),
        }
    }
}

/// The database the Postgres tests use; none: the test skips.
#[cfg(feature = "postgres")]
fn test_postgres() -> Option<PgConfig> {
    let url = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES")?;
    let schema = format!("idn_test_{}", idn_open_protocol::random::token_hex(6));
    Some(PgConfig::new(&url, &schema).unwrap().migrate(true))
}

/// A database with TLS on to test against (`IDN_TEST_POSTGRES_TLS`, a URL whose
/// `sslrootcert` names the server's authority); none: the test skips.
#[cfg(feature = "postgres")]
fn test_postgres_tls() -> Option<String> {
    idn_common::testing::need_value("postgres-tls", "IDN_TEST_POSTGRES_TLS")
}

/// `url` with its TLS parameters replaced by these.
#[cfg(feature = "postgres")]
fn with_tls(url: &str, mode: &str, ca: Option<&Path>) -> String {
    let mut out = super::pgtls::settings(url).unwrap().url;
    let sep = |s: &str| if s.contains('?') { '&' } else { '?' };
    out = format!("{out}{}sslmode={mode}", sep(&out));
    if let Some(ca) = ca {
        out = format!("{out}&sslrootcert={}", ca.display());
    }
    out
}

/// Opens a store on `url` and reads from it: TLS is settled by then (the connection is
/// made when the store opens). It names itself `program` to the server, so this test can
/// ask about its connections and no other's.
#[cfg(feature = "postgres")]
fn open_on(url: &str, program: &str) -> io::Result<Store> {
    let schema = format!("idn_tls_{}", idn_open_protocol::random::token_hex(6));
    let cfg = PgConfig::new(url, &schema)?.migrate(true).program(program);
    let s = Store::open_postgres(&cfg)?;
    s.write(|w| w.insert(BYTES, "tls", b"yes".as_slice()))?;
    assert_eq!(s.read(|r| r.get(BYTES, "tls"))?, Some(b"yes".to_vec()));
    Ok(s)
}

/// The server checked as `sslmode` asks: its own authority passes `verify-full`, another
/// doesn't, and `disable` connects without TLS at all.
#[cfg(feature = "postgres")]
#[test]
fn postgres_over_tls() {
    let Some(url) = test_postgres_tls() else {
        return;
    };
    let dir = TempDir::new("kv-pg-tls");
    // The authority the URL names (the server's own).
    let given = super::pgtls::settings(&url).unwrap();
    let ca = given
        .ca
        .expect("IDN_TEST_POSTGRES_TLS: no sslrootcert in it");
    // Checked in full: the name and the chain.
    let s = open_on(&with_tls(&url, "verify-full", Some(&ca)), "idn-store-tls").unwrap();
    drop_schema(&s);
    drop(s);
    // The chain only.
    let s = open_on(&with_tls(&url, "verify-ca", Some(&ca)), "idn-store-tls").unwrap();
    drop_schema(&s);
    drop(s);
    // Another authority: refused for that reason, and nothing of the URL in the message.
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let other = params.self_signed(&key).unwrap();
    let wrong = dir.join("wrong-ca.pem");
    std::fs::write(&wrong, other.pem()).unwrap();
    let e = open_on(
        &with_tls(&url, "verify-full", Some(&wrong)),
        "idn-store-tls",
    )
    .unwrap_err();
    let said = e.to_string();
    assert!(said.to_lowercase().contains("tls"), "{said}");
    assert!(
        !said.contains("password") && !said.contains("://"),
        "{said}"
    );
    // The same authority, but the certificate isn't for the name used: verify-full
    // refuses it, verify-ca takes it.
    let by_address = url.replace("localhost", "127.0.0.1");
    if by_address != url {
        let e = open_on(
            &with_tls(&by_address, "verify-full", Some(&ca)),
            "idn-store-tls",
        )
        .unwrap_err();
        assert!(e.to_string().to_lowercase().contains("tls"), "{e}");
        let s = open_on(
            &with_tls(&by_address, "verify-ca", Some(&ca)),
            "idn-store-tls",
        )
        .unwrap();
        drop_schema(&s);
        drop(s);
    }
    // No checks: encrypted all the same (the server says so).
    let s = open_on(&with_tls(&url, "require", None), "idn-store-tls-on").unwrap();
    assert!(encrypted_sessions(&url, "idn-store-tls-on") > 0);
    drop_schema(&s);
    drop(s);
    // And no TLS at all.
    let s = open_on(&with_tls(&url, "disable", None), "idn-store-tls-off").unwrap();
    assert_eq!(encrypted_sessions(&url, "idn-store-tls-off"), 0);
    drop_schema(&s);
}

/// How many of the store's connections the server sees inside TLS (`pg_stat_ssl`), asked
/// over a connection of this test's own, outside TLS.
#[cfg(feature = "postgres")]
fn encrypted_sessions(url: &str, program: &str) -> i64 {
    let mut c = postgres::Client::connect(&with_tls(url, "disable", None), postgres::NoTls)
        .expect("the test's own connection");
    let n: i64 = c
        .query_one(
            "SELECT count(*) FROM pg_stat_ssl s JOIN pg_stat_activity a ON a.pid = s.pid \
             WHERE a.application_name = $1 AND s.ssl",
            &[&program],
        )
        .and_then(|r| r.try_get(0))
        .expect("pg_stat_ssl");
    n
}

#[cfg(feature = "postgres")]
fn drop_schema(s: &Store) {
    if let Kept::Pg(p) = &s.0.kept {
        let _ = p.drop_schema();
    }
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_does_all_the_store_does() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    assert!(s.is_postgres());
    exercise(&s);
    // A second program on the same schema is refused.
    let e = Store::open_postgres(&cfg).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
    // From inside a tokio runtime (a server's workers): no runtime started inside
    // another.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let s2 = s.clone();
    let got = rt.block_on(async move {
        tokio::spawn(async move { s2.read(|r| r.get(BYTES, "after")) })
            .await
            .unwrap()
    });
    assert_eq!(got.unwrap(), Some(b"y".to_vec()));
    drop(rt);
    // Opened again at once after it is dropped: the server may still hold the lock a
    // moment.
    drop(s);
    let s = Store::open_postgres(&cfg).unwrap();
    assert_eq!(
        s.read(|r| r.get(BYTES, "after")).unwrap(),
        Some(b"y".to_vec())
    );
    drop_schema(&s);
}

/// The connections `program` has to the database of `cfg` now, asked over one of this test's
/// own.
#[cfg(feature = "postgres")]
fn connections_of(cfg: &PgConfig, program: &str) -> i64 {
    let mut c = postgres::Client::connect(&with_tls(&cfg.url, "disable", None), postgres::NoTls)
        .expect("the test's own connection");
    c.query_one(
        "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1",
        &[&program],
    )
    .and_then(|r| r.try_get(0))
    .expect("pg_stat_activity")
}

/// A store at rest has two connections; reads at once open more, up to its most, and those
/// are closed once unused, the first reader and the writer never. A read long after works as
/// any.
#[cfg(feature = "postgres")]
#[test]
fn postgres_connections_are_opened_as_needed_and_closed_when_unused() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    opened_as_needed(cfg.clone(), "idn-store-idle");
    // The same with readers of its own.
    opened_as_needed(cfg.pool(0), "idn-store-idle-own");
}

#[cfg(feature = "postgres")]
fn opened_as_needed(cfg: PgConfig, program: &str) {
    let cfg = cfg
        .program(program)
        .reader_idle(std::time::Duration::from_millis(500));
    let s = Store::open_postgres(&cfg).unwrap();
    s.write(|w| w.insert(BYTES, "a", b"1".as_slice())).unwrap();
    let rest = super::pg::CONNECTIONS_IDLE as i64;
    assert_eq!(connections_of(&cfg, program), rest);
    // One read after the other: no more.
    for _ in 0..10 {
        s.read(|r| r.get(BYTES, "a")).unwrap();
    }
    assert_eq!(connections_of(&cfg, program), rest);
    // More reads at once than there are readers.
    let gate = std::sync::Arc::new(std::sync::Barrier::new(super::pg::READERS + 1));
    let reads: Vec<_> = (0..super::pg::READERS)
        .map(|_| {
            let (s, gate) = (s.clone(), gate.clone());
            std::thread::spawn(move || {
                s.read(|r| {
                    let v = r.get(BYTES, "a")?;
                    gate.wait();
                    gate.wait();
                    // (In a transaction for longer than an unused one stays open.)
                    assert_eq!(r.get(BYTES, "a")?, v);
                    Ok(v)
                })
            })
        })
        .collect();
    gate.wait();
    assert_eq!(connections_of(&cfg, program), super::pg::READERS as i64 + 1);
    std::thread::sleep(std::time::Duration::from_millis(1_200));
    gate.wait();
    for t in reads {
        assert_eq!(t.join().unwrap().unwrap(), Some(b"1".to_vec()));
    }
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while connections_of(&cfg, program) > rest {
        assert!(std::time::Instant::now() < until, "unused ones stay open");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(s.read(|r| r.get(BYTES, "a")).unwrap(), Some(b"1".to_vec()));
    assert_eq!(connections_of(&cfg, program), rest);
    drop_schema(&s);
}

/// Waits until `program` has `n` connections, 10 s at most.
#[cfg(feature = "postgres")]
fn until_connections(cfg: &PgConfig, program: &str, n: i64) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let now = connections_of(cfg, program);
        if now == n {
            return;
        }
        assert!(std::time::Instant::now() < until, "{now} connections");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `n` stores in schemas of their own in one database, each with its number in `COUNTS`; none
/// when there is no database to test on.
#[cfg(feature = "postgres")]
fn stores_beside(program: &str, pool: usize, n: u64) -> Option<(PgConfig, Vec<Store>)> {
    let cfg = test_postgres()?.program(program).pool(pool);
    let stores = (0..n)
        .map(|i| {
            let cfg = cfg.sibling(&format!("s{i}")).unwrap();
            let s = Store::open_postgres(&cfg).unwrap();
            s.write(|w| w.insert(COUNTS, "me", &i)).unwrap();
            s
        })
        .collect();
    Some((cfg, stores))
}

/// Two stores read their own rows through one pool, one inside the other too; every
/// connection is gone once both are dropped.
#[cfg(feature = "postgres")]
#[test]
fn postgres_stores_share_their_readers() {
    const PROGRAM: &str = "idn-store-share";
    let Some((cfg, stores)) = stores_beside(PROGRAM, 4, 2) else {
        return;
    };
    let me = |s: &Store| s.read(|r| r.get(COUNTS, "me")).unwrap();
    for _ in 0..20 {
        assert_eq!((me(&stores[0]), me(&stores[1])), (Some(0), Some(1)));
    }
    // Two writers and one reader.
    assert_eq!(connections_of(&cfg, PROGRAM), 3);
    let (a, b) = (&stores[0], &stores[1]);
    a.read(|r| {
        // (A read's view begins at its first statement.)
        assert_eq!(r.get(COUNTS, "me")?, Some(0));
        assert_eq!(me(b), Some(1));
        // What was written meanwhile is seen by a read begun after it, in the other store;
        // this one's view stays.
        b.write(|w| w.insert(COUNTS, "me", &11))?;
        a.write(|w| w.insert(COUNTS, "me", &10))?;
        assert_eq!(me(b), Some(11));
        assert_eq!(r.get(COUNTS, "me")?, Some(0));
        Ok(())
    })
    .unwrap();
    assert_eq!((me(a), me(b)), (Some(10), Some(11)));
    assert_eq!(a.read(|r| r.len(COUNTS)).unwrap(), 1);
    assert_eq!(a.read(|r| r.tables()).unwrap(), ["t_counts"]);
    // One store less: the other reads on.
    let mut stores = stores;
    let b = stores.pop().unwrap();
    drop_schema(&b);
    drop(b);
    assert_eq!(me(&stores[0]), Some(10));
    // (Its writer went; the read inside the other had a second reader made.)
    until_connections(&cfg, PROGRAM, 3);
    stores.iter().for_each(drop_schema);
    drop(stores);
    until_connections(&cfg, PROGRAM, 0);
}

/// Eight stores read at once, with more threads than the pool has connections: never more
/// than the pool's most beside the writers.
#[cfg(feature = "postgres")]
#[test]
fn postgres_the_pool_has_a_most() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const PROGRAM: &str = "idn-store-most";
    const N: usize = 4;
    const THREADS: usize = 3;
    let Some((cfg, stores)) = stores_beside(PROGRAM, N, 8) else {
        return;
    };
    let left = AtomicUsize::new(stores.len() * THREADS);
    let mut most = 0;
    std::thread::scope(|t| {
        for (i, s) in stores.iter().enumerate() {
            for _ in 0..THREADS {
                let left = &left;
                t.spawn(move || {
                    for _ in 0..10 {
                        let got = s.read(|r| {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            r.get(COUNTS, "me")
                        });
                        assert_eq!(got.unwrap(), Some(i as u64));
                    }
                    left.fetch_sub(1, Ordering::SeqCst);
                });
            }
        }
        // (The time limit: a thread that failed takes nothing off `left`.)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while left.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
            most = most.max(connections_of(&cfg, PROGRAM));
        }
    });
    let all = (stores.len() + N) as i64;
    assert!(most <= all, "{most} connections");
    assert!(connections_of(&cfg, PROGRAM) <= all);
    stores.iter().for_each(drop_schema);
}

/// Every connection of the pool taken by reads that each read another store inside, and by
/// one inside a write: none waits for another.
#[cfg(feature = "postgres")]
#[test]
fn postgres_a_read_inside_another_never_waits_for_the_pool() {
    const PROGRAM: &str = "idn-store-nested";
    let Some((cfg, stores)) = stores_beside(PROGRAM, 2, 2) else {
        return;
    };
    let gate = std::sync::Barrier::new(2);
    let began = std::time::Instant::now();
    std::thread::scope(|t| {
        for (i, j) in [(0, 1), (1, 0)] {
            let (gate, stores) = (&gate, &stores);
            t.spawn(move || {
                stores[i]
                    .read(|r| {
                        gate.wait();
                        let other = stores[j].read(|r| r.get(COUNTS, "me"))?;
                        assert_eq!(other, Some(j as u64));
                        gate.wait();
                        assert_eq!(r.get(COUNTS, "me")?, Some(i as u64));
                        Ok(())
                    })
                    .unwrap();
            });
        }
    });
    stores[0]
        .write(|w| {
            w.insert(COUNTS, "me", &5)?;
            // (What is committed, not what this write has done.)
            assert_eq!(stores[0].read(|r| r.get(COUNTS, "me"))?, Some(0));
            Ok(())
        })
        .unwrap();
    assert!(began.elapsed() < std::time::Duration::from_secs(20));
    // Those beyond the most are closed at once.
    until_connections(&cfg, PROGRAM, 4);
    stores.iter().for_each(drop_schema);
}

/// A store that reads for long, with more reads waiting, leaves the others a connection.
#[cfg(feature = "postgres")]
#[test]
fn postgres_a_long_read_leaves_room_for_other_stores() {
    let Some((_, stores)) = stores_beside("idn-store-long", 2, 2) else {
        return;
    };
    let (a, b) = (&stores[0], &stores[1]);
    let (began, has) = std::sync::mpsc::channel();
    let (end, held) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|t| {
        t.spawn(move || {
            a.read(|r| {
                began.send(()).unwrap();
                // (Let go of too when the test fails and `end` is dropped.)
                let _ = held.recv();
                r.get(COUNTS, "me")
            })
            .unwrap()
        });
        has.recv().unwrap();
        let more = t.spawn(move || a.read(|r| r.get(COUNTS, "me")).unwrap());
        let start = std::time::Instant::now();
        for _ in 0..20 {
            assert_eq!(b.read(|r| r.get(COUNTS, "me")).unwrap(), Some(1));
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        assert!(!more.is_finished(), "the store has its most");
        drop(end);
        assert_eq!(more.join().unwrap(), Some(0));
    });
    stores.iter().for_each(drop_schema);
}

/// With sharing off each store has a reader of its own.
#[cfg(feature = "postgres")]
#[test]
fn postgres_stores_with_readers_of_their_own() {
    const PROGRAM: &str = "idn-store-own";
    let Some((cfg, stores)) = stores_beside(PROGRAM, 0, 3) else {
        return;
    };
    let rest = (stores.len() * super::pg::CONNECTIONS_IDLE) as i64;
    assert_eq!(connections_of(&cfg, PROGRAM), rest);
    for (i, s) in stores.iter().enumerate() {
        let me = s.read(|r| r.get(COUNTS, "me")).unwrap();
        assert_eq!(me, Some(i as u64));
    }
    stores.iter().for_each(drop_schema);
    drop(stores);
    until_connections(&cfg, PROGRAM, 0);
}

/// The threads of this process with `name` (Linux; names are cut to 15 bytes there).
#[cfg(all(feature = "postgres", target_os = "linux"))]
fn threads_named(name: &str) -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|n| n.trim_end() == name)
        .count()
}

#[cfg(all(feature = "postgres", target_os = "linux"))]
#[test]
fn postgres_threads_end_with_the_store() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let d = TempDir::new("kv-pg-threads");
    // A pass far away: the thread ends for the store being gone, not for the time.
    s.files_sync_every(d.path().to_path_buf(), std::time::Duration::from_secs(3600));
    assert_eq!(threads_named("idn-store-files"), 1);
    assert_eq!(threads_named("idn-store-pg-w"), 1);
    drop(s);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while threads_named("idn-store-files") + threads_named("idn-store-pg-w") > 0 {
        assert!(
            std::time::Instant::now() < until,
            "a store's thread is left"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_keeps_the_state_folders_files() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-files-a");
    std::fs::create_dir_all(a.join("authority")).unwrap();
    std::fs::write(a.join("authority/ca.key"), b"key").unwrap();
    std::fs::write(a.join("settings.json"), b"{}").unwrap();
    std::fs::write(a.join("site.redb"), b"not a file to keep").unwrap();
    // The first start sends the folder.
    assert_eq!(s.files_start(a.path()).unwrap(), 2);
    assert_eq!(s.files_sync(a.path()).unwrap(), 0);
    std::fs::write(a.join("settings.json"), b"{\"hold_days\":3}").unwrap();
    std::fs::remove_file(a.join("authority/ca.key")).unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 2);
    std::fs::write(a.join("authority/ca.key"), b"key2").unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    // A new, empty volume gets them back.
    let b = TempDir::new("kv-pg-files-b");
    assert_eq!(s.files_start(b.path()).unwrap(), 2);
    assert_eq!(std::fs::read(b.join("authority/ca.key")).unwrap(), b"key2");
    assert_eq!(
        std::fs::read(b.join("settings.json")).unwrap(),
        b"{\"hold_days\":3}"
    );
    assert!(!b.join("site.redb").exists());
    // A folder lacking a file gets that one only: its own newer file stays, and is sent.
    std::fs::write(b.join("settings.json"), b"{\"hold_days\":4}").unwrap();
    std::fs::remove_file(b.join("authority/ca.key")).unwrap();
    s.files_start(b.path()).unwrap();
    assert_eq!(std::fs::read(b.join("authority/ca.key")).unwrap(), b"key2");
    assert_eq!(
        std::fs::read(b.join("settings.json")).unwrap(),
        b"{\"hold_days\":4}"
    );
    let c = TempDir::new("kv-pg-files-c");
    s.files_start(c.path()).unwrap();
    assert_eq!(
        std::fs::read(c.join("settings.json")).unwrap(),
        b"{\"hold_days\":4}"
    );
    // Temp files and files gone meanwhile are left out.
    std::fs::write(b.join(".tmpAbC123"), b"t").unwrap();
    assert_eq!(s.files_sync(b.path()).unwrap(), 0);
    // The restore mark: it stays until cleared.
    assert!(!s.restored().unwrap());
    if let Kept::Pg(p) = &s.0.kept {
        p.on_writer(|c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('restored', '1') \
                 ON CONFLICT (key) DO NOTHING",
                &[],
            )
            .map(drop)
        })
        .unwrap();
    }
    assert!(s.restored().unwrap());
    // A restore: the folder takes the database's files, and loses those it didn't have.
    std::fs::write(b.join("extra.txt"), b"not in the backup").unwrap();
    std::fs::write(b.join("settings.json"), b"{\"hold_days\":9}").unwrap();
    s.files_start(b.path()).unwrap();
    assert!(!b.join("extra.txt").exists());
    assert_eq!(
        std::fs::read(b.join("settings.json")).unwrap(),
        b"{\"hold_days\":4}"
    );
    assert!(s.restored().unwrap());
    s.clear_restored().unwrap();
    assert!(!s.restored().unwrap());
    drop_schema(&s);
}

/// An old copy of the state folder put back is told by its number: the database's files are
/// taken, the folder's own that differ set aside, and nothing of it is sent.
#[cfg(feature = "postgres")]
#[test]
fn postgres_takes_no_files_of_an_older_folder() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-older");
    std::fs::write(a.join("users.json"), b"old").unwrap();
    std::fs::write(a.join("ca.key"), b"key").unwrap();
    s.files_start(a.path()).unwrap();
    // The volume copied, then used on.
    let copy = TempDir::new("kv-pg-older-copy");
    for e in std::fs::read_dir(a.path()).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), copy.join(e.file_name())).unwrap();
    }
    std::fs::write(copy.join("removed.pending"), b"").unwrap();
    std::fs::write(a.join("users.json"), b"new").unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    s.files_start(copy.path()).unwrap();
    assert_eq!(std::fs::read(copy.join("users.json")).unwrap(), b"new");
    assert!(!copy.join("removed.pending").exists());
    assert_eq!(file_rows(&s)["users.json"], b"new");
    assert_eq!(file_rows(&s).len(), 2);
    let aside = std::fs::read_dir(copy.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains("old-files.bad-"))
        .expect("set aside");
    assert_eq!(std::fs::read(aside.join("users.json")).unwrap(), b"old");
    assert!(aside.join("removed.pending").exists());
    assert!(!aside.join("ca.key").exists(), "the same in both");
    // As new as the database from then on: what changes in it is sent.
    std::fs::write(copy.join("users.json"), b"newer").unwrap();
    s.files_start(copy.path()).unwrap();
    assert_eq!(file_rows(&s)["users.json"], b"newer");
    drop_schema(&s);
}

/// While the folder's copy isn't whole, since when is known; no longer once it is.
#[cfg(feature = "postgres")]
#[test]
fn postgres_says_since_when_the_files_are_behind() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-behind");
    std::fs::write(a.join("users.json"), b"{}").unwrap();
    s.files_start(a.path()).unwrap();
    assert_eq!(s.files_behind(), None);
    // Held back: the folder is empty.
    std::fs::rename(a.join("users.json"), a.join("away.tmp")).unwrap();
    assert!(s.files_sync(a.path()).is_err());
    let since = s.files_behind().expect("behind").since_ms;
    assert!(s.files_sync(a.path()).is_err());
    assert_eq!(s.files_behind().expect("behind").since_ms, since);
    std::fs::rename(a.join("away.tmp"), a.join("users.json")).unwrap();
    s.files_sync(a.path()).unwrap();
    assert_eq!(s.files_behind(), None);
    drop_schema(&s);
}

/// A move into Postgres cut off partway is made again, whole, at the next start.
#[cfg(feature = "postgres")]
#[test]
fn postgres_makes_a_move_cut_off_again() {
    const ROWS: Table<u64, str> = Table::new("t_moved");
    let Some(cfg) = test_postgres() else {
        return;
    };
    let d = TempDir::new("kv-pg-move-again");
    let file = d.join("site.redb");
    let from = Store::open_redb(&file).unwrap();
    from.write(|w| (0..5u64).try_for_each(|n| w.insert(ROWS, &n, "x")))
        .unwrap();
    drop(from);
    let s = Store::open_postgres(&cfg).unwrap();
    // As a stop leaves it: marked, and some of the rows there, one not the file's.
    s.meta_set("moved_from_redb", "copying").unwrap();
    s.write(|w| {
        w.insert(ROWS, &1, "x")?;
        w.insert(ROWS, &99, "not in the file")
    })
    .unwrap();
    assert_eq!(
        snapshot::move_from_redb(&s, &file, &[&ROWS]).unwrap(),
        Some(5)
    );
    s.read(|r| {
        assert_eq!(r.len(ROWS)?, 5);
        assert_eq!(r.get(ROWS, &99)?, None);
        Ok(())
    })
    .unwrap();
    assert!(!file.exists());
    drop_schema(&s);
}

/// As on redb; and a file with a row whose key is too long moves in without that row.
#[cfg(feature = "postgres")]
#[test]
fn postgres_refuses_a_long_key_and_keeps_nothing_after_a_failure() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    refuses_and_fails(&s);
    drop_schema(&s);
    drop(s);
    let d = TempDir::new("kv-pg-long-key");
    let file = d.join("mqtt.redb");
    {
        let db = ::redb::Database::create(&file).unwrap();
        let w = db.begin_write().unwrap();
        {
            let mut t = w
                .open_table(TableDefinition::<&str, &[u8]>::new("t_bytes"))
                .unwrap();
            t.insert(random_key(3000).as_str(), b"x".as_slice())
                .unwrap();
            t.insert("short", b"y".as_slice()).unwrap();
        }
        w.commit().unwrap();
    }
    let s = Store::open_postgres(&cfg).unwrap();
    assert_eq!(
        snapshot::move_from_redb(&s, &file, &[&BYTES]).unwrap(),
        Some(1)
    );
    assert_eq!(
        s.read(|r| r.get(BYTES, "short")).unwrap(),
        Some(b"y".to_vec())
    );
    assert!(!file.exists());
    drop_schema(&s);
}

/// A file caught while it is being written is whole in the store after the next sync, and
/// after the last one of a stop at the latest; the thread that syncs now and then ends with
/// that one. With no time left nothing is sent, and it is said.
#[cfg(feature = "postgres")]
#[test]
fn postgres_has_the_files_whole_after_the_last_sync() {
    use std::io::Write as _;
    use std::time::{Duration, Instant};
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-last-a");
    std::fs::create_dir_all(a.join("voice/rec")).unwrap();
    std::fs::write(a.join("users.json"), b"{}").unwrap();
    s.files_start(a.path()).unwrap();
    // (Its stop's channel ends the thread; the pass itself is asked for below.)
    s.files_sync_every(a.path().to_path_buf(), Duration::from_secs(3600));
    let in_store = |s: &Store| file_rows(s)["voice/rec/1.vfr"].clone();
    let mut f = std::fs::File::create(a.join("voice/rec/1.vfr")).unwrap();
    f.write_all(b"half").unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    assert_eq!(in_store(&s), b"half");
    f.write_all(b" and half").unwrap();
    assert_eq!(
        s.files_sync(a.path()).unwrap(),
        1,
        "the next sync corrects it"
    );
    f.write_all(b", whole").unwrap();
    drop(f);
    // No time: nothing sent.
    let e = s.files_sync_last(a.path(), Instant::now()).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    assert_eq!(in_store(&s), b"half and half");
    let until = Instant::now() + Duration::from_secs(30);
    assert_eq!(s.files_sync_last(a.path(), until).unwrap(), 1);
    assert_eq!(in_store(&s), b"half and half, whole");
    // One made now and then that was about to begin sends nothing more.
    std::fs::write(a.join("voice/rec/2.vfr"), b"half").unwrap();
    let Kept::Pg(p) = &s.0.kept else {
        unreachable!()
    };
    assert_eq!(files::sync_now_and_then(p, a.path()).unwrap(), 0);
    assert!(p.files_stop.lock().unwrap().is_empty());
    drop_schema(&s);
}

/// A file whose mode alone changed is sent with the new one, and a restore gives it back; a
/// key is kept and written private, whatever its mode in the folder; a file that can't be
/// read is named, the others sent all the same.
#[cfg(all(feature = "postgres", unix))]
#[test]
fn postgres_keeps_modes_and_names_unreadable_files() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(cfg) = test_postgres() else {
        return;
    };
    let set = |p: &std::path::Path, mode: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-modes-a");
    std::fs::write(a.join("ca.key"), b"key").unwrap();
    std::fs::write(a.join("devices.tsv"), b"d").unwrap();
    set(&a.join("ca.key"), 0o644);
    set(&a.join("devices.tsv"), 0o644);
    assert_eq!(s.files_start(a.path()).unwrap(), 2);
    set(&a.join("devices.tsv"), 0o600);
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    assert_eq!(s.files_sync(a.path()).unwrap(), 0);
    let b = TempDir::new("kv-pg-modes-b");
    assert_eq!(s.files_start(b.path()).unwrap(), 2);
    assert_eq!(mode(&b.join("ca.key")), 0o600);
    assert_eq!(mode(&b.join("devices.tsv")), 0o600);
    // A restore: the same data in the folder, its mode as it was kept.
    set(&b.join("ca.key"), 0o644);
    set(&b.join("devices.tsv"), 0o644);
    if let Kept::Pg(p) = &s.0.kept {
        p.mark_restored().unwrap();
    }
    s.files_start(b.path()).unwrap();
    assert_eq!(mode(&b.join("ca.key")), 0o600);
    assert_eq!(mode(&b.join("devices.tsv")), 0o600);
    s.clear_restored().unwrap();

    std::fs::write(a.join("closed.txt"), b"x").unwrap();
    std::fs::write(a.join("open.txt"), b"y").unwrap();
    set(&a.join("closed.txt"), 0);
    if std::fs::read(a.join("closed.txt")).is_ok() {
        idn_common::testing::skip("a user whose access is checked", "this one reads any file");
    } else {
        assert_eq!(s.files_sync(a.path()).unwrap(), 1, "the other one");
        let u = s.files_unread();
        assert_eq!(u.len(), 1, "{u:?}");
        assert_eq!(u[0].0, "closed.txt");
        set(&a.join("closed.txt"), 0o600);
        assert_eq!(s.files_sync(a.path()).unwrap(), 1);
        assert!(s.files_unread().is_empty());
    }
    drop_schema(&s);
}

/// A connection ended by the server while idle (the server started again) is no error for
/// the next statement that only reads: made anew, and asked once more.
#[cfg(feature = "postgres")]
#[test]
fn postgres_asks_again_when_an_idle_connection_went() {
    let (Some(cfg), Some(other)) = (test_postgres(), test_postgres()) else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let ender = Store::open_postgres(&other).unwrap();
    s.set_note("site.name", "Hall").unwrap();
    let (Kept::Pg(p), Kept::Pg(e)) = (&s.0.kept, &ender.0.kept) else {
        panic!("postgres expected")
    };
    let end = || {
        let pid: i32 = p
            .on_writer(|c| c.query_one("SELECT pg_backend_pid()", &[])?.try_get(0))
            .unwrap();
        let ended: bool = e
            .on_writer(move |c| {
                c.query_one("SELECT pg_terminate_backend($1)", &[&pid])?
                    .try_get(0)
            })
            .unwrap();
        assert!(ended);
    };
    end();
    assert_eq!(
        s.notes("site.").unwrap(),
        [("site.name".to_owned(), "Hall".to_owned())]
    );
    end();
    assert!(!s.restored().unwrap());
    drop_schema(&s);
    drop_schema(&ender);
}

/// A file over the cap (256 MB in a deployment, a few bytes here) stays in the state
/// folder: it is never sent, never written over or removed at a restore, and a copy of it
/// from when it was smaller is taken out of the store.
#[cfg(feature = "postgres")]
#[test]
fn postgres_leaves_a_file_over_the_cap_in_the_folder() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    s.set_files_cap(16);
    let a = TempDir::new("kv-pg-files-cap");
    std::fs::write(a.join("settings.json"), b"{}").unwrap();
    std::fs::write(a.join("big.bin"), b"small").unwrap();
    // Both under the cap: both sent.
    assert_eq!(s.files_start(a.path()).unwrap(), 2);
    assert_eq!(s.files_sync(a.path()).unwrap(), 0);
    // A file exactly at the cap is still sent (the cap is the largest kept).
    std::fs::write(a.join("edge.bin"), vec![b'e'; 16]).unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    // Grown past it: never sent again, and the copy from when it was smaller goes.
    std::fs::write(a.join("big.bin"), vec![b'x'; 64]).unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 1, "the row is taken out");
    assert_eq!(
        s.files_sync(a.path()).unwrap(),
        0,
        "the row is already gone"
    );
    // A fresh folder gets the files under the cap, and nothing of the big one.
    let b = TempDir::new("kv-pg-files-cap-b");
    s.files_start(b.path()).unwrap();
    assert!(b.join("settings.json").exists());
    assert!(b.join("edge.bin").exists());
    assert!(!b.join("big.bin").exists());
    // A row for the big file as it was when it was smaller, so the restore below has one
    // to write back: raised, sent, lowered again.
    s.set_files_cap(1024);
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    s.set_files_cap(16);
    std::fs::write(a.join("big.bin"), vec![b'y'; 80]).unwrap();
    // A restore: the big file is neither written over nor removed, though the store holds
    // an older, smaller copy of it.
    if let Kept::Pg(p) = &s.0.kept {
        p.on_writer(|c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('restored', '1') \
                 ON CONFLICT (key) DO NOTHING",
                &[],
            )
            .map(drop)
        })
        .unwrap();
    }
    std::fs::write(a.join("settings.json"), b"{\"x\":1}").unwrap();
    s.files_start(a.path()).unwrap();
    assert_eq!(
        std::fs::read(a.join("big.bin")).unwrap(),
        vec![b'y'; 80],
        "the folder's big file stands"
    );
    assert_eq!(std::fs::read(a.join("settings.json")).unwrap(), b"{}");
    // And the next sync takes that stale row out again.
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    s.clear_restored().unwrap();
    drop_schema(&s);
}

/// A state folder emptied while the program runs (its volume gone, the mount point left):
/// nothing is taken out of the store, however often it is looked at, and a start writes the
/// files back. A share set higher lets a large removal through.
#[cfg(feature = "postgres")]
#[test]
fn postgres_keeps_its_files_when_the_folder_is_emptied() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-files-emptied");
    std::fs::create_dir_all(a.join("authority")).unwrap();
    let names: Vec<String> = ["authority/ca.key", "authority/ca.crt", "users.json"]
        .into_iter()
        .map(str::to_owned)
        .chain((3..12).map(|n| format!("{n}.json")))
        .collect();
    for n in &names {
        std::fs::write(a.join(n), n.as_bytes()).unwrap();
    }
    assert_eq!(s.files_start(a.path()).unwrap(), 12);
    let rows = file_rows(&s);
    std::fs::remove_dir_all(a.path()).unwrap();
    std::fs::create_dir_all(a.path()).unwrap();
    for _ in 0..2 {
        let e = s.files_sync(a.path()).unwrap_err().to_string();
        assert!(e.contains("12 of the 12 files"), "{e}");
    }
    // A file made there since: neither sent nor taken for the folder being back.
    std::fs::write(a.join("settings.json"), b"{}").unwrap();
    assert!(s.files_sync(a.path()).is_err());
    assert_eq!(file_rows(&s), rows);
    // A start brings them back, and sends the new one.
    assert_eq!(s.files_start(a.path()).unwrap(), 13);
    assert_eq!(
        std::fs::read(a.join("authority/ca.key")).unwrap(),
        b"authority/ca.key"
    );
    // Seven of thirteen removed: more than half, unless more is allowed.
    for n in &names[..7] {
        std::fs::remove_file(a.join(n)).unwrap();
    }
    let e = s.files_sync(a.path()).unwrap_err().to_string();
    assert!(e.contains("7 of the 13 files"), "{e}");
    s.set_files_hold_back(60);
    assert_eq!(s.files_sync(a.path()).unwrap(), 7);
    assert_eq!(file_rows(&s).len(), 6);
    drop_schema(&s);
}

/// Files kept by a rule stay in the store and come back into an empty folder; many it no
/// longer keeps go at once without the sync being held back, one it keeps that is gone
/// from the folder still counts.
#[cfg(feature = "postgres")]
#[test]
fn postgres_keeps_the_files_a_rule_says() {
    use idn_common::sync::LockOk as _;
    use std::sync::Mutex;
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-files-rule");
    std::fs::create_dir_all(a.join("rec")).unwrap();
    std::fs::write(a.join("settings.json"), b"{}").unwrap();
    for n in 0..20 {
        std::fs::write(a.join(format!("rec/{n}")), b"sound").unwrap();
    }
    assert_eq!(s.files_start(a.path()).unwrap(), 21);
    let kept: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec!["1".into(), "2".into()]));
    let asked = kept.clone();
    s.files_keep_if("/rec/", move |file, _| {
        asked.lock_ok().iter().any(|k| k == file)
    });
    // Eighteen of twenty-one gone from the folder, none of them kept.
    for n in (0..20).filter(|n| !(1..=2).contains(n)) {
        std::fs::remove_file(a.join(format!("rec/{n}"))).unwrap();
    }
    assert_eq!(s.files_sync(a.path()).unwrap(), 18);
    // A file not kept isn't sent, and stays in the folder.
    std::fs::write(a.join("rec/30"), b"sound").unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 0);
    assert!(a.join("rec/30").exists());
    let b = TempDir::new("kv-pg-files-rule-b");
    assert_eq!(s.files_start(b.path()).unwrap(), 3);
    assert!(b.join("rec/1").exists() && b.join("rec/2").exists());
    // The folder emptied while they are kept: held back.
    let c = TempDir::new("kv-pg-files-rule-c");
    std::fs::create_dir_all(c.path()).unwrap();
    assert!(s.files_sync(c.path()).is_err());
    // None kept any more: their rows go.
    kept.lock_ok().clear();
    assert_eq!(s.files_sync(b.path()).unwrap(), 2);
    assert_eq!(file_rows(&s).len(), 1);
    drop_schema(&s);
}

/// A folder the opener keeps out: its rows already in the store go at the next sync, its
/// files are never sent, and a restore neither writes into it nor removes from it.
#[cfg(feature = "postgres")]
#[test]
fn postgres_leaves_a_folder_kept_out_alone() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let a = TempDir::new("kv-pg-files-skip");
    std::fs::create_dir_all(a.join("voice/rec")).unwrap();
    std::fs::write(a.join("voice/rec/1.vfr"), b"one").unwrap();
    std::fs::write(a.join("voice/keys.json"), b"{}").unwrap();
    // Kept at first, as any other folder.
    assert_eq!(s.files_start(a.path()).unwrap(), 2);
    // Kept out from now on: the row goes, the file stays.
    s.files_skip(vec!["/voice/rec/".to_owned()]);
    assert_eq!(s.files_sync(a.path()).unwrap(), 1, "the row is taken out");
    assert!(a.join("voice/rec/1.vfr").exists());
    std::fs::write(a.join("voice/rec/2.vfr"), b"two").unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 0, "a new file isn't sent");
    // A fresh folder gets the rest, and nothing under the folder kept out.
    let b = TempDir::new("kv-pg-files-skip-b");
    s.files_start(b.path()).unwrap();
    assert!(b.join("voice/keys.json").exists());
    assert!(!b.join("voice/rec").exists());
    // A restore leaves the folder's own files under it.
    if let Kept::Pg(p) = &s.0.kept {
        p.on_writer(|c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('restored', '1') \
                 ON CONFLICT (key) DO NOTHING",
                &[],
            )
            .map(drop)
        })
        .unwrap();
    }
    s.files_start(a.path()).unwrap();
    assert_eq!(std::fs::read(a.join("voice/rec/1.vfr")).unwrap(), b"one");
    assert_eq!(std::fs::read(a.join("voice/rec/2.vfr")).unwrap(), b"two");
    assert!(a.join("voice/keys.json").exists());
    s.clear_restored().unwrap();
    drop_schema(&s);
}

#[test]
fn either_form_of_a_postgres_connection_string_is_postgres() {
    for v in [
        "postgres://u@db/idn",
        "POSTGRESQL://db/idn",
        "host=/var/run/postgresql dbname=idn user=idn sslmode=verify-full",
        "dbname=idn host=db",
        " user = idn host=db",
    ] {
        assert!(is_postgres_conn(v.trim()), "{v}");
    }
    for v in ["redb", "site.redb", "mysql://db/x", "colour=blue", ""] {
        assert!(!is_postgres_conn(v), "{v}");
    }
}

/// A redb store has no notes and is never opened beside its program (its command line
/// has the folder, and the program holds the file while it runs).
#[test]
fn redb_has_no_notes_and_no_store_beside_it() {
    let d = TempDir::new("kv-redb-notes");
    let path = d.join("site.redb");
    let s = Store::open_redb(&path).unwrap();
    assert_eq!(s.notes("").unwrap(), Vec::new());
    assert_eq!(
        s.set_note("x", "1").unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert!(!s.take_note("x", "1").unwrap());
    let e = Store::open_beside(&Backend::Redb(path)).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Unsupported);
}

/// A store opened beside the program that owns the schema, while it runs: it reads what
/// the program wrote, never writes, and its notes reach the program, which takes them
/// only as they were when it looked.
#[cfg(feature = "postgres")]
#[test]
fn postgres_beside_its_program_reads_and_leaves_notes() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    // Nothing made beside: the schema needs the program's tables first.
    let e = Store::open_beside(&Backend::Postgres(cfg.clone())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
    let s = Store::open_postgres(&cfg).unwrap();
    s.write(|w| w.insert(BYTES, "a", b"one".as_slice()))
        .unwrap();
    let b = Store::open_beside(&Backend::Postgres(cfg.clone())).unwrap();
    assert!(b.is_postgres());
    assert_eq!(
        b.read(|r| r.get(BYTES, "a")).unwrap(),
        Some(b"one".to_vec())
    );
    // Every write refused, the restore mark too.
    let e = b
        .write(|w| w.insert(BYTES, "b", b"two".as_slice()))
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert!(b.restored().is_err());
    assert!(b.clear_restored().is_err());
    assert_eq!(s.read(|r| r.get(BYTES, "b")).unwrap(), None);
    // The program writes on as before.
    s.write(|w| w.insert(BYTES, "c", b"three".as_slice()))
        .unwrap();
    // Notes left beside reach the program, by their prefix.
    b.set_note("tokens.revoke.aa", "10").unwrap();
    b.set_note("tokens.revoke.bb", "20").unwrap();
    b.set_note("admin-password", "{}").unwrap();
    assert_eq!(
        s.notes("tokens.revoke.").unwrap(),
        vec![
            ("tokens.revoke.aa".to_owned(), "10".to_owned()),
            ("tokens.revoke.bb".to_owned(), "20".to_owned())
        ]
    );
    assert_eq!(s.notes("").unwrap().len(), 3);
    // Taken only as it was seen: one set again meanwhile stays.
    b.set_note("tokens.revoke.aa", "11").unwrap();
    assert!(!s.take_note("tokens.revoke.aa", "10").unwrap());
    assert!(s.take_note("tokens.revoke.aa", "11").unwrap());
    assert!(s.take_note("tokens.revoke.bb", "20").unwrap());
    assert!(s.take_note("admin-password", "{}").unwrap());
    assert_eq!(b.notes("").unwrap(), Vec::new());
    // The store's own meta rows are no notes.
    assert!(
        s.notes("")
            .unwrap()
            .iter()
            .all(|(k, _)| k != "schema_version")
    );
    drop(b);
    drop_schema(&s);
}

/// The `files` rows' data as the database keeps it, by path.
#[cfg(feature = "postgres")]
fn file_rows(s: &Store) -> std::collections::BTreeMap<String, Vec<u8>> {
    let Kept::Pg(p) = &s.0.kept else {
        panic!("postgres expected")
    };
    p.on_writer(|c| {
        c.query("SELECT path, data FROM files", &[])?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect()
    })
    .unwrap()
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_seals_the_state_folders_files_under_a_key() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let (k1, k2) = ([7u8; 32], [9u8; 32]);
    let a = TempDir::new("kv-pg-seal-a");
    std::fs::create_dir_all(a.join("authority")).unwrap();
    std::fs::write(a.join("authority/ca.key"), b"the private key").unwrap();
    std::fs::write(a.join("users.json"), b"{}").unwrap();
    let plain = |rows: &std::collections::BTreeMap<String, Vec<u8>>| {
        rows["authority/ca.key"] == b"the private key" && rows["users.json"] == b"{}"
    };
    let sealed = |rows: &std::collections::BTreeMap<String, Vec<u8>>| {
        rows.len() == 2 && rows.values().all(|d| d.starts_with(b"IDNSEAL1"))
    };
    let back = |s: &Store, name: &str| {
        let d = TempDir::new(name);
        assert_eq!(s.files_start(d.path()).unwrap(), 2);
        assert_eq!(
            std::fs::read(d.join("authority/ca.key")).unwrap(),
            b"the private key"
        );
        assert_eq!(std::fs::read(d.join("users.json")).unwrap(), b"{}");
    };

    // Kept as they are without a key.
    let s = Store::open_postgres(&cfg).unwrap();
    assert_eq!(s.files_start(a.path()).unwrap(), 2);
    assert!(plain(&file_rows(&s)));
    drop(s);

    // A key given: the rows already there are sealed at the start, new ones as sent.
    let c1 = cfg.clone().files_key(k1, None);
    let s = Store::open_postgres(&c1).unwrap();
    assert_eq!(s.files_start(a.path()).unwrap(), 0);
    let rows = file_rows(&s);
    assert!(sealed(&rows));
    assert_eq!(s.files_sync(a.path()).unwrap(), 0);
    std::fs::write(a.join("users.json"), b"{\"ann\":1}").unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    assert!(sealed(&file_rows(&s)));
    std::fs::write(a.join("users.json"), b"{}").unwrap();
    assert_eq!(s.files_sync(a.path()).unwrap(), 1);
    // An empty volume gets them back, opened.
    back(&s, "kv-pg-seal-b");
    drop(s);

    // No key, or another: the start refuses, saying which, and nothing is changed.
    for (wrong, said) in [
        (cfg.clone(), "a key is needed"),
        (cfg.clone().files_key(k2, None), "another key"),
    ] {
        let s = Store::open_postgres(&wrong).unwrap();
        let e = s
            .files_start(TempDir::new("kv-pg-seal-x").path())
            .unwrap_err();
        assert!(e.to_string().contains(said), "{e}");
        assert!(sealed(&file_rows(&s)));
        drop(s);
    }

    // A new key beside the old: sealed again under the new one.
    let c2 = cfg.clone().files_key(k2, Some(k1));
    let s = Store::open_postgres(&c2).unwrap();
    assert_eq!(s.files_start(a.path()).unwrap(), 0);
    let again = file_rows(&s);
    assert!(sealed(&again));
    assert_ne!(again, rows);
    drop(s);
    let s = Store::open_postgres(&cfg.clone().files_key(k2, None)).unwrap();
    back(&s, "kv-pg-seal-c");

    // A change cut off partway (one row still under the old key, the way marked) is
    // taken up at the next start with both keys, and refused without the old one.
    let Kept::Pg(p) = &s.0.kept else {
        panic!("postgres expected")
    };
    let old_row = rows["users.json"].clone();
    let (to, from) = (
        crate::files::Sealer::new(&k2),
        crate::files::Sealer::new(&k1),
    );
    let mark = format!("{}+{}", to.check(), from.check());
    p.on_writer(move |c| {
        c.execute(
            "UPDATE files SET data = $1 WHERE path = 'users.json'",
            &[&old_row],
        )?;
        c.execute(
            "UPDATE meta SET value = $1 WHERE key = 'files_sealed'",
            &[&mark],
        )
        .map(drop)
    })
    .unwrap();
    drop(s);
    let s = Store::open_postgres(&cfg.clone().files_key(k2, None)).unwrap();
    assert!(s.files_start(TempDir::new("kv-pg-seal-y").path()).is_err());
    drop(s);
    let s = Store::open_postgres(&c2).unwrap();
    back(&s, "kv-pg-seal-d");
    drop(s);

    // A change to a new key begun while an earlier sealing was cut off partway: one
    // row unsealed still, one under the first key, the mark naming both. Without the
    // first key nothing is touched; with it every row ends under the new one, and the
    // first key's row is never taken for a file's own bytes.
    let set = |s: &Store, mark: String, path: &'static str, data: Vec<u8>| {
        let Kept::Pg(p) = &s.0.kept else {
            panic!("postgres expected")
        };
        p.on_writer(move |c| {
            // (The digest as an unsealed row has it: right for the rows put back
            // unsealed here, and written over for the others.)
            let sum = crate::files::sha256(&data);
            c.execute(
                "UPDATE files SET data = $1, sha256 = $3 WHERE path = $2",
                &[&data, &path, &sum],
            )?;
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('files_sealed', $1) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&mark],
            )
            .map(drop)
        })
        .unwrap();
    };
    let s = Store::open_postgres(&c2).unwrap();
    set(
        &s,
        format!("{}++{}", to.check(), from.check()),
        "users.json",
        b"{}".to_vec(),
    );
    set(
        &s,
        format!("{}++{}", to.check(), from.check()),
        "authority/ca.key",
        rows["authority/ca.key"].clone(),
    );
    drop(s);
    let s = Store::open_postgres(&cfg.clone().files_key(k2, None)).unwrap();
    let e = s
        .files_start(TempDir::new("kv-pg-seal-f").path())
        .unwrap_err();
    assert!(e.to_string().contains("another key"), "{e}");
    assert_eq!(file_rows(&s)["users.json"], b"{}");
    drop(s);
    let s = Store::open_postgres(&c2).unwrap();
    back(&s, "kv-pg-seal-g");
    assert!(sealed(&file_rows(&s)));
    drop(s);

    // The old key alone: opened, and kept unsealed from then on. Cut off partway (one
    // row opened already, the way marked), it is taken up at the next start.
    let s = Store::open_postgres(&cfg.clone().files_key(k2, None)).unwrap();
    set(&s, format!("+{}", to.check()), "users.json", b"{}".to_vec());
    drop(s);
    let s = Store::open_postgres(&cfg.clone().files_key_old(k2)).unwrap();
    assert_eq!(s.files_start(a.path()).unwrap(), 0);
    assert!(plain(&file_rows(&s)));
    drop(s);
    let s = Store::open_postgres(&cfg).unwrap();
    back(&s, "kv-pg-seal-e");
    drop_schema(&s);
}

/// The database's mark that the files are sealed taken out (or made to allow rows in the
/// clear), and a file of one's own put in: the start is refused and the folder stays as it is,
/// with the key and without. The application that says so has them taken and sealed again.
#[cfg(feature = "postgres")]
#[test]
fn postgres_refuses_rows_no_longer_marked_sealed() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let a = TempDir::new("kv-pg-unmarked");
    std::fs::write(a.join("users.json"), b"{}").unwrap();
    let keyed = cfg.clone().files_key([7u8; 32], None);
    let s = Store::open_postgres(&keyed).unwrap();
    s.files_start(a.path()).unwrap();
    // (Started again: known to the folder from the first start on.)
    s.files_start(a.path()).unwrap();
    let check = crate::files::Sealer::new(&[7u8; 32]).check().to_owned();
    let Kept::Pg(p) = &s.0.kept else {
        panic!("postgres expected")
    };
    p.on_writer(|c| {
        let (data, sum) = (b"theirs".to_vec(), crate::files::sha256(b"theirs"));
        c.execute(
            "UPDATE files SET data = $1, sha256 = $2 WHERE path = 'users.json'",
            &[&data, &sum],
        )?;
        c.execute(
            "INSERT INTO meta (key, value) VALUES ('restored', '1') \
             ON CONFLICT (key) DO NOTHING",
            &[],
        )
        .map(drop)
    })
    .unwrap();
    for mark in ["", &format!("{check}+")] {
        let mark = mark.to_owned();
        p.on_writer(move |c| {
            c.execute("DELETE FROM meta WHERE key = 'files_sealed'", &[])?;
            if !mark.is_empty() {
                c.execute(
                    "INSERT INTO meta (key, value) VALUES ('files_sealed', $1)",
                    &[&mark],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let e = s.files_start(a.path()).unwrap_err();
        assert!(e.to_string().contains("no longer marked so"), "{e}");
        assert_eq!(std::fs::read(a.join("users.json")).unwrap(), b"{}");
        assert_eq!(file_rows(&s)["users.json"], b"theirs");
    }
    drop(s);
    let s = Store::open_postgres(&keyed.files_seal_again(true)).unwrap();
    s.files_start(a.path()).unwrap();
    assert_eq!(std::fs::read(a.join("users.json")).unwrap(), b"theirs");
    assert!(file_rows(&s)["users.json"].starts_with(b"IDNSEAL1"));
    drop_schema(&s);
}

/// An error the server answers with comes with its own words, not the client's "db
/// error".
#[cfg(feature = "postgres")]
#[test]
fn postgres_errors_carry_the_servers_words() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    let Kept::Pg(p) = &s.0.kept else {
        panic!("postgres expected")
    };
    let e = p
        .on_writer(|c| c.batch_execute("SELECT * FROM no_such_table"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("no_such_table"), "{e}");
    assert!(e.contains("42P01"), "{e}");
    assert!(!e.contains("db error"), "{e}");
    drop_schema(&s);
}

/// The restore mark set from outside the program: refused while it runs on the schema,
/// seen at its next start once set.
#[cfg(feature = "postgres")]
#[test]
fn postgres_restore_mark_set_by_the_host() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let s = Store::open_postgres(&cfg).unwrap();
    assert!(!s.restored().unwrap());
    // Running on the schema: refused.
    let e = Store::mark_restored(&Backend::Postgres(cfg.clone())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
    drop(s);
    Store::mark_restored(&Backend::Postgres(cfg.clone())).unwrap();
    // Twice is the same as once.
    Store::mark_restored(&Backend::Postgres(cfg.clone())).unwrap();
    let s = Store::open_postgres(&cfg).unwrap();
    assert!(s.restored().unwrap());
    s.clear_restored().unwrap();
    assert!(!s.restored().unwrap());
    drop_schema(&s);
}

/// A schema without the store's tables is never marked (nothing is made for it).
#[cfg(feature = "postgres")]
#[test]
fn postgres_restore_mark_needs_the_tables() {
    let Some(cfg) = test_postgres() else {
        return;
    };
    let e = Store::mark_restored(&Backend::Postgres(cfg.clone())).unwrap_err();
    assert!(e.to_string().contains("no store tables"), "{e}");
}

#[test]
fn redb_has_no_restore_mark_to_set() {
    let e = Store::mark_restored(&Backend::Redb(PathBuf::from("x.redb"))).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Unsupported);
}

#[cfg(feature = "postgres")]
#[test]
fn a_files_key_is_sixty_four_hex_digits() {
    assert_eq!(key_from_hex(&"0a".repeat(32)), Some([0x0a; 32]));
    assert_eq!(key_from_hex(&"0A".repeat(32)), Some([0x0a; 32]));
    assert_eq!(key_from_hex(&"0a".repeat(31)), None);
    assert_eq!(key_from_hex(&"0a".repeat(33)), None);
    assert_eq!(key_from_hex(&"zz".repeat(32)), None);
    assert_eq!(key_from_hex(""), None);
}

/// A store's probe says closed only once the last clone is dropped, wherever it went (a
/// thread of its own here), and then the redb file opens again at once.
#[test]
fn the_probe_says_closed_only_once_the_file_can_be_opened_again() {
    let d = TempDir::new("kv-probe");
    let path = d.join("site.redb");
    for _ in 0..20 {
        let s = Store::open_redb(&path).unwrap();
        s.write(|w| w.insert(BYTES, "a", b"one".as_slice()))
            .unwrap();
        let probe = s.probe();
        let held = s.clone();
        drop(s);
        assert!(!probe.is_closed(), "a clone still holds it");
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            let _ = wait.recv();
            drop(held);
        });
        assert!(!probe.is_closed());
        drop(go);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !probe.is_closed() {
            assert!(std::time::Instant::now() < until, "never closed");
            std::thread::yield_now();
        }
        // Closed: the file is free the moment the probe says so.
        let again = Store::open_redb(&path).expect("opened again at once");
        assert_eq!(
            again.read(|r| r.get(BYTES, "a")).unwrap(),
            Some(b"one".to_vec())
        );
        drop(again);
        t.join().unwrap();
    }
}

/// What stands between a store and its database and can be told to pass nothing on, every
/// connection kept open: a network that loses everything, or a frozen server.
#[cfg(feature = "postgres")]
struct Between {
    port: u16,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(feature = "postgres")]
impl Between {
    fn start(host: String, port: u16) -> Between {
        use std::io::{Read as _, Write as _};
        use std::net::{TcpListener, TcpStream};
        use std::sync::atomic::{AtomicBool, Ordering};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let here = l.local_addr().unwrap().port();
        let stopped = Arc::new(AtomicBool::new(false));
        let held = |stopped: &AtomicBool| {
            while stopped.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let off = stopped.clone();
        std::thread::spawn(move || {
            for a in l.incoming() {
                let (Ok(a), off, host) = (a, off.clone(), host.clone()) else {
                    return;
                };
                std::thread::spawn(move || {
                    held(&off);
                    let Ok(b) = TcpStream::connect((host.as_str(), port)) else {
                        return;
                    };
                    let (a2, b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
                    let pass = move |mut from: TcpStream, mut to: TcpStream, off: &AtomicBool| {
                        let mut buf = [0u8; 16 * 1024];
                        while let Ok(n) = from.read(&mut buf) {
                            held(off);
                            if n == 0 || to.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    };
                    let off2 = off.clone();
                    std::thread::spawn(move || pass(a2, b2, &off2));
                    pass(b, a, &off);
                });
            }
        });
        Between {
            port: here,
            stopped,
        }
    }
}

/// A database that goes without a word: a call waiting fails in seconds, the next ones at
/// once, and the store works again soon after it is back. A statement that is only slow is
/// waited for.
#[cfg(feature = "postgres")]
#[test]
fn postgres_gone_without_a_word_is_noticed_in_seconds() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let Some(url) = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES") else {
        return;
    };
    let c: postgres::Config = super::pgtls::settings(&url).unwrap().url.parse().unwrap();
    let Some(postgres::config::Host::Tcp(host)) = c.get_hosts().first() else {
        // (Over a socket there is no network to lose.)
        return;
    };
    let port = c.get_ports().first().copied().unwrap_or(5432);
    let between = Between::start(host.clone(), port);
    let word = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
    let mut by = format!("host=127.0.0.1 port={}", between.port);
    for (k, v) in [
        ("user", c.get_user().map(str::to_owned)),
        ("dbname", c.get_dbname().map(str::to_owned)),
        (
            "password",
            c.get_password()
                .map(|p| String::from_utf8_lossy(p).into_owned()),
        ),
    ] {
        if let Some(v) = v {
            by.push_str(&format!(" {k}={}", word(&v)));
        }
    }
    let schema = format!("idn_gone_{}", idn_open_protocol::random::token_hex(6));
    let cfg = PgConfig::new(&by, &schema).unwrap().migrate(true);
    let s = Store::open_postgres(&cfg).unwrap();
    s.write(|w| w.insert(COUNTS, "a", &1)).unwrap();
    // Slower than the time after which the server is asked.
    let Kept::Pg(p) = &s.0.kept else {
        panic!("postgres expected");
    };
    p.on_writer(|c| c.batch_execute("SELECT pg_sleep(9)"))
        .unwrap();
    assert_eq!(s.unreachable_since_ms(), None);
    between.stopped.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let e = s.write(|w| w.insert(COUNTS, "a", &2)).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted, "{e}");
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "{:?}",
        began.elapsed()
    );
    assert!(s.unreachable_since_ms().is_some());
    let began = Instant::now();
    assert!(s.read(|r| r.get(COUNTS, "a")).is_err());
    assert!(s.write(|w| w.insert(COUNTS, "a", &3)).is_err());
    assert!(began.elapsed() < Duration::from_secs(2));
    between.stopped.store(false, Ordering::SeqCst);
    let began = Instant::now();
    while s.write(|w| w.insert(COUNTS, "a", &4)).is_err() {
        assert!(began.elapsed() < Duration::from_secs(30), "not back");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(s.unreachable_since_ms(), None);
    assert_eq!(s.read(|r| r.get(COUNTS, "a")).unwrap(), Some(4));
    drop_schema(&s);
}

/// A schema whose table another program holds locked: opening the store fails after the
/// statement timeout (it waited as long as the other's transaction stayed open, and a stop
/// during a start with it).
#[cfg(feature = "postgres")]
#[test]
fn postgres_a_locked_schema_check_ends_at_the_statement_timeout() {
    use std::time::{Duration, Instant};
    let Some(url) = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES") else {
        return;
    };
    let schema = format!("idn_held_{}", idn_open_protocol::random::token_hex(6));
    let cfg = PgConfig::new(&url, &schema).unwrap().migrate(true);
    drop(Store::open_postgres(&cfg).unwrap());
    let c: postgres::Config = super::pgtls::settings(&url).unwrap().url.parse().unwrap();
    let mut other = c.connect(postgres::NoTls).unwrap();
    other
        .batch_execute(&format!("BEGIN; LOCK TABLE \"{schema}\".meta"))
        .unwrap();
    // SAFETY: test-only; another store opened meanwhile gets a shorter timeout, no more.
    unsafe { std::env::set_var("IDN_STORE_STATEMENT_TIMEOUT", "2") };
    let began = Instant::now();
    let e = Store::open_postgres(&cfg).map(drop).unwrap_err();
    // SAFETY: as above.
    unsafe { std::env::remove_var("IDN_STORE_STATEMENT_TIMEOUT") };
    assert!(began.elapsed() >= Duration::from_secs(1), "{e}");
    assert!(began.elapsed() < Duration::from_secs(20), "{e}");
    other.batch_execute("ROLLBACK").unwrap();
    drop_schema(&Store::open_postgres(&cfg).unwrap());
}

/// Since when the store fails: its own errors alone, the reads and the writes apart.
#[test]
fn a_failing_store_says_since_when() {
    const T: Table<u64, str> = Table::new("t_failing");
    let d = TempDir::new("kv-failing");
    let s = Store::open_redb(&d.join("a.redb")).unwrap();
    let probe = s.probe();
    let fail = |why: &str| s.write(|_| Err::<(), _>(std::io::Error::other(why.to_owned())));
    // A caller's own error isn't the store's.
    fail("no such machine").unwrap_err();
    assert_eq!(s.failing_since_ms(), None);
    fail("database: no space left").unwrap_err();
    let since = s.failing_since_ms().expect("failing");
    assert_eq!(probe.failing_since_ms(), Some(since));
    // Neither a read that works nor another failure moves it.
    s.read(|r| r.get(T, &1)).unwrap();
    fail("database: no space left").unwrap_err();
    assert_eq!(s.failing_since_ms(), Some(since));
    s.write(|w| w.create_table(T)).unwrap();
    assert_eq!(s.failing_since_ms(), None);
    drop(s);
    assert_eq!(probe.failing_since_ms(), None);
}
