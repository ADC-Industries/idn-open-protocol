//! Tests in a real store, when one is named.

use super::*;

/// A store to test in, when `IDN_TEST_S3` names one.
fn live() -> Option<Client> {
    let v = idn_common::testing::need_value("s3", "IDN_TEST_S3")?;
    let p: Vec<&str> = v.split(',').map(str::trim).collect();
    assert_eq!(
        p.len(),
        5,
        "IDN_TEST_S3: endpoint,region,bucket,access key,secret key"
    );
    Some(
        Client::new(Settings {
            endpoint: p[0].into(),
            region: p[1].into(),
            bucket: p[2].into(),
            access_key: p[3].into(),
            secret_key: p[4].into(),
            part_mb: 5,
            ..Default::default()
        })
        .unwrap(),
    )
}

fn unique(part: &str) -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("idn-test/{part}-{n}")
}

#[test]
fn objects_are_put_read_listed_and_deleted_in_a_real_store() {
    let Some(c) = live() else {
        return;
    };
    c.check().unwrap();
    let dir = unique("small");
    let key = format!("{dir}/a b+c~é/clip 1.opus");
    assert_eq!(c.get(&key).unwrap(), None);
    assert_eq!(c.head(&key).unwrap(), None);
    assert_eq!(c.get_range(&key, 0, 4).unwrap(), None);
    c.put(&key, b"0123456789", "audio/ogg").unwrap();
    assert_eq!(c.get(&key).unwrap().as_deref(), Some(&b"0123456789"[..]));
    assert_eq!(c.head(&key).unwrap(), Some(10));
    assert_eq!(
        c.get_range(&key, 2, 3).unwrap(),
        Some((b"234".to_vec(), 10))
    );
    assert_eq!(
        c.get_range(&key, 8, 100).unwrap(),
        Some((b"89".to_vec(), 10))
    );
    assert_eq!(c.get_range(&key, 10, 5).unwrap(), Some((Vec::new(), 10)));
    c.put(&format!("{dir}/z"), b"", "").unwrap();
    let listed = c.list(&format!("{dir}/"), 10).unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|o| (o.key.as_str(), o.size))
            .collect::<Vec<_>>(),
        vec![(key.as_str(), 10), (format!("{dir}/z").as_str(), 0)]
    );
    let now = Client::now();
    for o in &listed {
        assert!(o.modified.is_some_and(|t| t.abs_diff(now) < 3600), "{o:?}");
        assert!(!o.etag.is_empty() && !o.etag.contains('"'), "{o:?}");
    }
    let head = c.head_object(&key).unwrap().unwrap();
    assert_eq!(head.size, 10);
    assert_eq!(head.etag, listed[0].etag);
    assert!(
        head.modified.is_some_and(|t| t.abs_diff(now) < 3600),
        "{head:?}"
    );
    assert_eq!(c.head_object(&format!("{dir}/none")).unwrap(), None);

    // Every object, one at a time; an error from the caller stops the listing.
    let mut all = Vec::new();
    c.list_all(&format!("{dir}/"), &mut |o| {
        all.push(o);
        Ok(())
    })
    .unwrap();
    assert_eq!(all, listed);
    let mut calls = 0;
    let e = c
        .list_all(&format!("{dir}/"), &mut |_| {
            calls += 1;
            Err(io::Error::other("enough"))
        })
        .unwrap_err();
    assert_eq!((calls, e.to_string().as_str()), (1, "enough"));

    // Folders directly under a prefix, with or without its trailing slash.
    c.put(&format!("{dir}/f1/x"), b"x", "").unwrap();
    c.put(&format!("{dir}/f2/y/z"), b"z", "").unwrap();
    let folders = vec!["a b+c~é".to_owned(), "f1".into(), "f2".into()];
    assert_eq!(c.list_folders(&dir).unwrap(), folders);
    assert_eq!(c.list_folders(&format!("{dir}/")).unwrap(), folders);
    assert_eq!(
        c.list_folders(&format!("{dir}/f2")).unwrap(),
        vec!["y".to_owned()]
    );
    assert!(c.list_folders(&format!("{dir}/f1")).unwrap().is_empty());

    // A copy inside the bucket, its key encoded in the copy's source.
    let copied = format!("{dir}/copy 2+é#?");
    c.copy(&key, &copied).unwrap();
    assert_eq!(c.get(&copied).unwrap().as_deref(), Some(&b"0123456789"[..]));
    let e = c.copy(&format!("{dir}/none"), &copied).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");

    // A streamed read; an error from the sink stops it.
    let mut got = Vec::new();
    let n = c
        .get_stream(&copied, &mut |p| {
            got.extend_from_slice(p);
            Ok(())
        })
        .unwrap();
    assert_eq!((n, got.as_slice()), (Some(10), &b"0123456789"[..]));
    assert_eq!(
        c.get_stream(&format!("{dir}/none"), &mut |_| Ok(()))
            .unwrap(),
        None
    );
    let e = c
        .get_stream(&copied, &mut |_| Err(io::Error::other("enough")))
        .unwrap_err();
    assert_eq!(e.to_string(), "enough");
    for k in [copied, format!("{dir}/f1/x"), format!("{dir}/f2/y/z")] {
        c.delete(&k).unwrap();
    }
    let (page, next) = c.list_page(&format!("{dir}/"), None, 1).unwrap();
    assert_eq!(page.len(), 1);
    let (page2, next2) = c.list_page(&format!("{dir}/"), next.as_deref(), 1).unwrap();
    assert_eq!(page2[0].key, format!("{dir}/z"));
    assert!(next.is_some() && next2.is_none());
    c.delete(&key).unwrap();
    c.delete(&key).unwrap();
    c.delete(&format!("{dir}/z")).unwrap();
    assert!(c.list(&format!("{dir}/"), 10).unwrap().is_empty());
}

#[test]
fn a_large_file_goes_in_parts_and_comes_back_in_ranges() {
    let Some(c) = live() else {
        return;
    };
    let tmp = std::env::temp_dir().join(format!("idn-s3-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    // (Two full parts and a short one; bytes that differ along the file.)
    let size = (5usize << 20) * 2 + 12_345;
    let data: Vec<u8> = (0..size)
        .map(|i| (i % 251) as u8 ^ (i >> 16) as u8)
        .collect();
    let from = tmp.join("from.bin");
    std::fs::write(&from, &data).unwrap();
    let key = unique("large");
    let mut seen = vec![(0, size as u64)];
    c.put_file(&key, &from, "application/octet-stream", &mut |done, all| {
        seen.push((done, all));
        true
    })
    .unwrap();
    // (Told often enough that a caller waiting in it sets the pace.)
    assert!(
        seen.windows(2)
            .all(|w| w[1].0 > w[0].0 && w[1].0 - w[0].0 <= 256 << 10)
    );
    assert_eq!(seen.last(), Some(&(size as u64, size as u64)));
    assert_eq!(c.head(&key).unwrap(), Some(size as u64));
    // Its SHA-256, when asked for: kept by the store, and by a copy inside it.
    let summed = unique("summed");
    c.put_file_with_sum(&summed, &from, "", &mut |_, _| true)
        .unwrap();
    let moved = unique("summed-copy");
    c.copy(&summed, &moved).unwrap();
    for k in [summed, moved] {
        let noted = c.head_object(&k).unwrap().unwrap().sha256;
        assert_eq!(noted, Some(sign::sha256_hex(&data)));
        c.delete(&k).unwrap();
    }
    let to = tmp.join("to.bin");
    let mut seen = vec![(0, size as u64)];
    assert!(
        c.get_to_file(&key, &to, &mut |done, all| {
            seen.push((done, all));
            true
        })
        .unwrap()
    );
    assert!(
        seen.windows(2)
            .all(|w| w[1].0 > w[0].0 && w[1].0 - w[0].0 <= 256 << 10)
    );
    assert_eq!(seen.last(), Some(&(size as u64, size as u64)));
    assert!(std::fs::read(&to).unwrap() == data);
    assert!(!tmp.join("to.bin.part").exists());
    // A copy in parts (forced here for an object under the one-request limit).
    let key3 = unique("copied");
    c.copy_with(&key, &key3, 0, 5, &mut || false).unwrap();
    let head = c.head_object(&key3).unwrap().unwrap();
    assert_eq!(head.size, size as u64);
    let mut back = Vec::new();
    c.get_stream(&key3, &mut |p| {
        back.extend_from_slice(p);
        Ok(())
    })
    .unwrap();
    assert!(back == data);
    c.delete(&key3).unwrap();
    // A fetch stopped part way is carried on.
    let again = tmp.join("again.bin");
    let stopped = c.get_to_file(&key, &again, &mut |_, _| false).unwrap_err();
    assert_eq!(stopped.kind(), io::ErrorKind::Interrupted);
    assert!(tmp.join("again.bin.part").exists() && !again.exists());
    assert!(c.get_to_file(&key, &again, &mut |_, _| true).unwrap());
    assert!(std::fs::read(&again).unwrap() == data);
    // A stopped upload leaves no object.
    let key2 = unique("stopped");
    let e = c.put_file(&key2, &from, "", &mut |_, _| false).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert_eq!(c.head(&key2).unwrap(), None);
    assert!(
        !c.get_to_file(&key2, &tmp.join("none.bin"), &mut |_, _| true)
            .unwrap()
    );
    c.delete(&key).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn wrong_keys_and_a_missing_bucket_are_said_plainly() {
    let Some(c) = live() else {
        return;
    };
    let mut wrong = c.settings().clone();
    wrong.secret_key.push('x');
    let e = Client::new(wrong).unwrap().check().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    assert!(!e.to_string().contains(&c.settings().secret_key));
    let mut none = c.settings().clone();
    none.bucket = "idn-no-such-bucket-here".into();
    let e = Client::new(none).unwrap().check().unwrap_err();
    assert!(refusal(&e).is_some(), "{e}");
}
