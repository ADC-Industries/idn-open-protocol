use super::*;

fn settings() -> Settings {
    Settings {
        endpoint: "https://s3.example.com".into(),
        bucket: "clips".into(),
        access_key: "key".into(),
        secret_key: "hidden-value-1".into(),
        ..Default::default()
    }
}

#[test]
fn settings_are_checked_and_the_secret_is_never_shown() {
    let c = Client::new(settings()).unwrap();
    assert_eq!(c.base, "https://s3.example.com");
    assert_eq!(c.root, "/clips/");
    assert_eq!(c.host, "s3.example.com");
    let shown = format!("{c:?} {:?}", settings());
    assert!(!shown.contains("hidden-value-1"), "{shown}");

    let host_style = Client::new(Settings {
        path_style: false,
        endpoint: "http://store.lan:3900/".into(),
        ..settings()
    })
    .unwrap();
    assert_eq!(host_style.base, "http://clips.store.lan:3900");
    assert_eq!(host_style.root, "/");
    assert_eq!(host_style.host, "clips.store.lan:3900");

    let refused = |change: fn(&mut Settings), word: &str| {
        let mut s = settings();
        change(&mut s);
        let e = Client::new(s).unwrap_err().to_string();
        assert!(e.contains(word), "{e}");
        assert!(!e.contains("hidden-value-1"), "{e}");
    };
    refused(|s| s.endpoint = "s3.example.com".into(), "endpoint");
    refused(
        |s| s.endpoint = "https://s3.example.com/clips".into(),
        "endpoint",
    );
    refused(|s| s.endpoint = "https://".into(), "endpoint");
    refused(|s| s.bucket = "My Bucket".into(), "bucket");
    refused(|s| s.bucket = String::new(), "bucket");
    refused(|s| s.access_key = " ".into(), "access_key");
    refused(|s| s.region = String::new(), "region");
    refused(|s| s.part_mb = 4, "part_mb");
    refused(|s| s.timeout = Duration::ZERO, "timeout");
}

#[test]
fn a_listing_is_read() {
    let xml = "<?xml version=\"1.0\"?><ListBucketResult><Name>clips</Name>\
        <IsTruncated>true</IsTruncated>\
        <Contents><Key>a/1 &amp; 2.opus</Key><Size>120</Size></Contents>\
        <Contents><Key>a/3.opus</Key><Size>7</Size></Contents>\
        <NextContinuationToken>t&lt;1</NextContinuationToken></ListBucketResult>";
    let (first, rest) = block(xml, "Contents").unwrap();
    assert_eq!(tag(first, "Key"), Some("a/1 &amp; 2.opus"));
    assert_eq!(unescape(tag(first, "Key").unwrap()), "a/1 & 2.opus");
    assert_eq!(tag(first, "Size"), Some("120"));
    let (second, rest) = block(rest, "Contents").unwrap();
    assert_eq!(tag(second, "Key"), Some("a/3.opus"));
    assert!(block(rest, "Contents").is_none());
    assert_eq!(
        tag(xml, "NextContinuationToken").map(unescape).unwrap(),
        "t<1"
    );
    assert_eq!(escape("\"a&b\""), "&quot;a&amp;b&quot;");
}

#[test]
fn a_refusal_says_the_status_and_the_stores_code() {
    let a = idn_web::httpc::Answer {
        status: 403,
        headers: Vec::new(),
        body: b"<Error><Code>SignatureDoesNotMatch</Code><Message>x</Message></Error>".to_vec(),
    };
    let e = Client::refused(&a);
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        refusal(&e),
        Some(&Refusal {
            status: 403,
            code: Some("SignatureDoesNotMatch".into())
        })
    );
    assert_eq!(
        e.to_string(),
        "the object store answered 403 (SignatureDoesNotMatch)"
    );
    assert!(refusal(&io::Error::other("x")).is_none());
}

/// A store to test in, when `IDN_TEST_S3` names one.
fn live() -> Option<Client> {
    let v = idn_common::switches::value("IDN_TEST_S3")?;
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
        listed,
        vec![
            Object {
                key: key.clone(),
                size: 10
            },
            Object {
                key: format!("{dir}/z"),
                size: 0
            },
        ]
    );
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
    let mut seen = Vec::new();
    c.put_file(&key, &from, "application/octet-stream", &mut |done, all| {
        seen.push((done, all));
        true
    })
    .unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen.last(), Some(&(size as u64, size as u64)));
    assert_eq!(c.head(&key).unwrap(), Some(size as u64));
    let to = tmp.join("to.bin");
    assert!(c.get_to_file(&key, &to, &mut |_, _| true).unwrap());
    assert!(std::fs::read(&to).unwrap() == data);
    assert!(!tmp.join("to.bin.part").exists());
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
