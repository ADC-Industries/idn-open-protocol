//! Listings and the store's answers to them, read.

use super::*;
use crate::listing::{folder_name, folder_prefix, parse_list};
use crate::xml::{block, escape, unescape};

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

/// Some stores write a name's characters as numbers (`&#39;` for an apostrophe).
#[test]
fn a_listings_numeric_entities_are_read() {
    let page = parse_list(
        "<ListBucketResult><IsTruncated>true</IsTruncated>\
         <NextContinuationToken>a&#43;b&#x3D;</NextContinuationToken>\
         <Contents><Key>songs/Pastor&#39;s mix.wav</Key>\
         <ETag>&#34;fba9dede&#34;</ETag><Size>3</Size></Contents>\
         <Contents><Key>a&#x27;b &#xE9;&#X65E5; &amp; c</Key><Size>1</Size></Contents>\
         <Contents><Key>named &amp;#39; as text</Key><Size>1</Size></Contents>\
         <Contents><Key>left &#xD800; &#; &#+39; &what; & é&</Key><Size>1</Size></Contents>\
         <CommonPrefixes><Prefix>Pastor&#39;s/</Prefix></CommonPrefixes>\
         </ListBucketResult>",
    );
    let keys: Vec<&str> = page.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "songs/Pastor's mix.wav",
            "a'b é日 & c",
            "named &#39; as text",
            "left &#xD800; &#; &#+39; &what; & é&",
        ]
    );
    assert_eq!(page.objects[0].etag, "fba9dede");
    assert_eq!(page.folders, ["Pastor's/"]);
    assert_eq!(page.next.as_deref(), Some("a+b="));
}

#[test]
fn a_listing_gives_times_tags_and_folders() {
    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <ListBucketResult><Name>clips</Name><Prefix>a/</Prefix><Delimiter>/</Delimiter>\
        <IsTruncated>false</IsTruncated>\
        <Contents><Key>a/1.opus</Key><LastModified>2009-10-12T17:50:30.000Z</LastModified>\
        <ETag>&quot;fba9dede5f27731c9771645a39863328&quot;</ETag><Size>434234</Size>\
        <StorageClass>STANDARD</StorageClass></Contents>\
        <Contents><Key>a/2.opus</Key><Size>7</Size></Contents>\
        <CommonPrefixes><Prefix>a/b c/</Prefix></CommonPrefixes>\
        <CommonPrefixes><Prefix>a/x &amp; y/</Prefix></CommonPrefixes>\
        <CommonPrefixes><Prefix>a/é日/</Prefix></CommonPrefixes>\
        </ListBucketResult>";
    let page = parse_list(xml);
    assert_eq!(
        page.objects,
        vec![
            Object {
                key: "a/1.opus".into(),
                size: 434_234,
                modified: Some(1_255_369_830),
                etag: "fba9dede5f27731c9771645a39863328".into(),
            },
            Object {
                key: "a/2.opus".into(),
                size: 7,
                modified: None,
                etag: String::new(),
            },
        ]
    );
    assert_eq!(page.folders, vec!["a/b c/", "a/x & y/", "a/é日/"]);
    assert_eq!(page.next, None);
    let names: Vec<String> = page
        .folders
        .iter()
        .filter_map(|f| folder_name("a/", f))
        .collect();
    assert_eq!(names, vec!["b c", "x & y", "é日"]);

    let more = parse_list(
        "<ListBucketResult><IsTruncated>true</IsTruncated>\
         <NextContinuationToken>1/a+b==</NextContinuationToken></ListBucketResult>",
    );
    assert_eq!(more.next.as_deref(), Some("1/a+b=="));
    assert!(more.objects.is_empty() && more.folders.is_empty());

    assert_eq!(folder_prefix(""), "");
    assert_eq!(folder_prefix("a/b"), "a/b/");
    assert_eq!(folder_prefix("a/b/"), "a/b/");
    assert_eq!(folder_name("", "top/").as_deref(), Some("top"));
    assert_eq!(folder_name("a/", "b/"), None);
    assert_eq!(folder_name("a/", "a//"), None);
}

/// Uploads begun and not ended are listed page after page, with when each last got a part,
/// and withdrawn by key and id.
#[test]
fn uploads_not_ended_are_listed_and_withdrawn() {
    let xml = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    let gone = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
    let (endpoint, got) = local_server(vec![
        xml("<ListMultipartUploadsResult><Prefix>a/</Prefix>\
             <NextKeyMarker>a/x &amp; y</NextKeyMarker>\
             <NextUploadIdMarker>u1</NextUploadIdMarker><IsTruncated>true</IsTruncated>\
             <Upload><Key>a/x &amp; y</Key><UploadId>u1</UploadId>\
             <Initiated>2026-12-21T10:00:00.000Z</Initiated></Upload>\
             </ListMultipartUploadsResult>"),
        xml(
            "<ListMultipartUploadsResult><IsTruncated>false</IsTruncated>\
             <Upload><Key>a/z</Key><UploadId>u2</UploadId></Upload>\
             </ListMultipartUploadsResult>",
        ),
        xml("<ListPartsResult><IsTruncated>true</IsTruncated>\
             <NextPartNumberMarker>1</NextPartNumberMarker><Part><PartNumber>1</PartNumber>\
             <LastModified>2026-12-21T10:00:00Z</LastModified></Part></ListPartsResult>"),
        xml("<ListPartsResult><IsTruncated>false</IsTruncated><Part>\
             <PartNumber>2</PartNumber><LastModified>2026-12-21T10:00:09Z</LastModified>\
             </Part></ListPartsResult>"),
        gone.clone(),
        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".to_vec(),
        gone,
    ]);
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    let mut all = Vec::new();
    c.list_uploads("a/", &mut |u| {
        all.push(u);
        Ok(())
    })
    .unwrap();
    let upload = |key: &str, id: &str, started| Upload {
        key: key.into(),
        id: id.into(),
        started,
    };
    assert_eq!(
        all,
        [
            upload("a/x & y", "u1", Some(1_797_847_200)),
            upload("a/z", "u2", None)
        ]
    );
    assert_eq!(c.last_part("a/z", "u2").unwrap(), Some(1_797_847_209));
    assert_eq!(c.last_part("a/z", "u3").unwrap(), None);
    c.abort_upload("a/z", "u2").unwrap();
    c.abort_upload("a/z", "u2").unwrap();
    let heads: Vec<String> = got.iter().take(7).map(|(h, _)| h).collect();
    let first = heads[0].lines().next().unwrap();
    assert!(
        first.contains("uploads=") && first.contains("prefix=a%2F") && !first.contains("marker"),
        "{first}"
    );
    assert!(
        heads[1].contains("key-marker=a%2Fx%20%26%20y") && heads[1].contains("upload-id-marker=u1"),
        "{}",
        heads[1]
    );
    assert!(heads[3].contains("part-number-marker=1"), "{}", heads[3]);
    assert!(
        heads[5].starts_with("DELETE /clips/a/z?uploadId=u2 "),
        "{}",
        heads[5]
    );
}

/// Another server's page, and a list that says there is more and not where it begins, are
/// errors, never a short list.
#[test]
fn an_answer_that_is_no_whole_list_is_an_error() {
    let page = "<!DOCTYPE html><html><body>Sign in</body></html>";
    let client = |body: &str| {
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let (endpoint, _) = local_server(vec![answer]);
        Client::new(Settings {
            endpoint,
            ..settings()
        })
        .unwrap()
    };
    // The list of a store that knows only the first form of it, which names no token.
    let old = "<ListBucketResult xmlns=\"http://s3.example.com/\"><IsTruncated>true</IsTruncated>\
               <NextMarker>a/1</NextMarker><Contents><Key>a/1</Key><Size>1</Size></Contents>\
               </ListBucketResult>";
    let empty_token = "<ListBucketResult><IsTruncated>true</IsTruncated>\
                       <NextContinuationToken></NextContinuationToken></ListBucketResult>";
    for body in [page, old, empty_token] {
        let said = [
            client(body).check().unwrap_err(),
            client(body).list_all("a/", &mut |_| Ok(())).unwrap_err(),
            client(body).list_folders("a").unwrap_err(),
        ];
        for e in said {
            assert!(refusal(&e).is_none(), "{e}");
            let e = e.to_string();
            assert!(e.contains("doesn't support listing"), "{e}");
            assert!(!e.contains("hidden-value-1"), "{e}");
        }
    }
    // A whole one, its root with a namespace as stores write it.
    client(&old.replace("true", "false")).check().unwrap();

    let uploads = "<ListMultipartUploadsResult><IsTruncated>true</IsTruncated>\
                   </ListMultipartUploadsResult>";
    for body in [page, uploads] {
        assert!(client(body).list_uploads("a/", &mut |_| Ok(())).is_err());
    }
    let parts = "<ListPartsResult><IsTruncated>true</IsTruncated><Part>\
                 <LastModified>2026-12-21T10:00:00Z</LastModified></Part></ListPartsResult>";
    for body in [page, parts] {
        assert!(client(body).last_part("a/z", "u1").is_err());
    }
}

/// A store whose listing never ends (the same page again, empty pages for ever, more than one
/// listing may be) is given up with an error; one stopped in between ends there.
#[test]
fn a_listing_that_never_ends_is_given_up() {
    // (`next`: the token the page `n` names, `keys` its objects.)
    let store = |next: fn(usize) -> String, keys: usize, most: ListMost| {
        let answers = (0..40).map(|n| {
            let objects: String = (0..keys)
                .map(|k| format!("<Contents><Key>a/{n}-{k}</Key><Size>1</Size></Contents>"))
                .collect();
            let body = format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>{}</NextContinuationToken>{objects}</ListBucketResult>",
                next(n)
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        });
        let (endpoint, _) = local_server(answers.collect());
        Client::new(Settings {
            endpoint,
            listing: most,
            ..settings()
        })
        .unwrap()
    };
    let most = ListMost {
        empty_pages: 3,
        ..Default::default()
    };
    let same: fn(usize) -> String = |_| "t".into();
    let other: fn(usize) -> String = |n| format!("t{n}");
    let given_up = |c: &Client| {
        let e = [
            c.list_all("a/", &mut |_| Ok(())).unwrap_err(),
            c.list_folders("a").unwrap_err(),
            c.list("a/", 10_000).unwrap_err(),
        ];
        for e in e {
            assert!(e.to_string().contains("given up"), "{e}");
        }
    };
    given_up(&store(same, 1, most));
    given_up(&store(other, 0, most));
    let few = |entries, pages, name_bytes| ListMost {
        entries,
        pages,
        name_bytes,
        ..most
    };
    given_up(&store(other, 2, few(5, 100, 1 << 20)));
    given_up(&store(other, 2, few(1000, 3, 1 << 20)));
    let mut seen = 0;
    let c = store(other, 2, few(1000, 100, 20));
    let e = c.list_all("a/", &mut |_| {
        seen += 1;
        Ok(())
    });
    assert!(e.unwrap_err().to_string().contains("given up") && seen < 10);
    // Stopped: before the next page, though none of them has anything in it.
    let stop = Arc::new(AtomicBool::new(true));
    let c = store(other, 0, most).stopped_by(stop);
    let e = c.list_all("a/", &mut |_| Ok(())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
}
