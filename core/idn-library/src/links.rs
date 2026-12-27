//! Play links from a library a program serves itself (idn-extensions.md §E.12.11.1,
//! [`LibraryServer::serve_links`](crate::server::LibraryServer::serve_links)), as the IDN
//! Node gives for its library: `BASE/lib/TOKEN/NAME`, the token 128 random bits good for
//! [`LINK_LIFE`](crate::LINK_LIFE), answered with byte ranges
//! ([`crate::proxy::file_answer`], at most [`crate::proxy::CHUNK`] an answer; players ask
//! for the rest) so any player opens it and seeks in it, and whole when no range is asked
//! for (a download). Plain HTTP on the listener the
//! program gives, by IDN's web server (its caps on connections at once, from one address
//! too, and on how long a request may take to arrive): the token is the key, the file
//! isn't encrypted.

use idn_common::sync::LockOk as _;
use idn_web::{Request, Response};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The links made, by token: the file and when the link ends (Unix seconds).
pub(crate) struct Links {
    /// What clients are told a link starts with (no `/` at its end).
    base: String,
    /// The path in `base` (`/media` of `https://host/media`; "" none): a request's path
    /// may come with it or without it (a proxy in front that keeps it or not).
    prefix: String,
    tokens: Mutex<BTreeMap<String, (Target, u64)>>,
}

/// What a link plays: a file, or an archived item read from the library's bucket.
#[derive(Clone, Debug)]
pub(crate) enum Target {
    File(PathBuf),
    /// An item's file: each read of it noted, by the item's id, where the archive looks
    /// ([`crate::archive`]).
    Item {
        file: PathBuf,
        id: String,
        reads: Arc<Mutex<BTreeMap<String, Instant>>>,
    },
    Archived(crate::archive::ArchivedSource),
}

impl Links {
    /// Links under `base` (`http://HOST:PORT`, a path after it too; any `/` at its end
    /// left off).
    pub(crate) fn new(base: &str) -> Links {
        let base = base.trim().trim_end_matches('/').to_owned();
        let after_scheme = base.split_once("://").map_or(base.as_str(), |(_, r)| r);
        let prefix = after_scheme
            .find('/')
            .map(|i| after_scheme[i..].to_owned())
            .unwrap_or_default();
        Links {
            base,
            prefix,
            tokens: Mutex::new(BTreeMap::new()),
        }
    }

    /// What clients are told a link starts with (no `/` at its end).
    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    /// A request's path with the base's own path taken off (when it came with it).
    pub(crate) fn local<'a>(&self, path: &'a str) -> &'a str {
        path.strip_prefix(self.prefix.as_str()).unwrap_or(path)
    }

    /// A link to the file at `path`, named `name` (its last part, what a player shows),
    /// good for [`LINK_LIFE`](crate::LINK_LIFE): `{"url", "expires"}`. Links that have
    /// ended are forgotten.
    pub(crate) fn make(&self, name: &str, path: PathBuf) -> Value {
        self.make_target(name, Target::File(path))
    }

    /// [`make`](Self::make) for any [`Target`].
    pub(crate) fn make_target(&self, name: &str, target: Target) -> Value {
        let token = idn_open_protocol::random::token_hex(16);
        let now = idn_common::epoch::secs();
        let expires = now + crate::LINK_LIFE.as_secs();
        {
            let mut t = self.tokens.lock_ok();
            t.retain(|_, (_, until)| *until > now);
            t.insert(token.clone(), (target, expires));
        }
        json!({"url": format!("{}/lib/{token}/{}", self.base, url_name(name)),
               "expires": expires})
    }

    /// The answer to `r`: a `GET` or `HEAD` of `/lib/TOKEN/NAME` (the name not looked
    /// at), the file with byte ranges (`206`; `416` for a range that doesn't fit; `404`
    /// once the file is gone). `404` for any other request or a token never given, `403`
    /// for a link that has ended.
    pub(crate) fn answer(&self, r: &Request) -> Response {
        let not_found = || Response::json_err("404 Not Found", "no such link");
        if r.method != "GET" && r.method != "HEAD" {
            return not_found();
        }
        let path = self.local(&r.path);
        let Some(token) = path.strip_prefix("/lib/").and_then(|p| p.split('/').next()) else {
            return not_found();
        };
        let file = match self.tokens.lock_ok().get(token) {
            Some((p, until)) if *until > idn_common::epoch::secs() => p.clone(),
            Some(_) => return Response::json_err("403 Forbidden", "the link has ended"),
            None => return not_found(),
        };
        let file = match file {
            Target::File(file) => file,
            Target::Item { file, id, reads } => {
                crate::archive::note_read_in(&reads, &id);
                file
            }
            Target::Archived(src) => {
                return src.answer(&r.method, r.header("range"), crate::proxy::CHUNK);
            }
        };
        crate::proxy::file_answer(
            &r.method,
            r.header("range"),
            &file,
            content_type(&file),
            crate::proxy::CHUNK,
        )
    }
}

/// The content type a link to the file at `path` is answered with, by its ending: the
/// endings with a type of their own (WAV, Ogg Opus, FLAC, PNG, WebM and such, a
/// recording's JSON files), else a picture as JPEG, a sound as MP3, the rest as MP4.
pub fn content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    match (ext.as_deref(), crate::kind_of(&path.to_string_lossy())) {
        (Some("wav"), _) => "audio/wav",
        (Some("json"), _) => "application/json",
        (Some("opus" | "ogg" | "oga"), _) => "audio/ogg",
        (Some("flac"), _) => "audio/flac",
        (Some("m4a" | "aac"), _) => "audio/mp4",
        (Some("png"), _) => "image/png",
        (Some("gif"), _) => "image/gif",
        (Some("webp"), _) => "image/webp",
        (Some("webm"), _) => "video/webm",
        (Some("mov"), _) => "video/quicktime",
        (Some("mkv"), _) => "video/x-matroska",
        (_, Some("picture")) => "image/jpeg",
        (_, Some("sound")) => "audio/mpeg",
        _ => "video/mp4",
    }
}

/// The last part of `name` (a library path, a recording's file) as a link's last part:
/// every byte but letters, digits and `-_.~` percent-encoded.
pub fn url_name(name: &str) -> String {
    idn_common::text::percent_encode(name.rsplit('/').next().unwrap_or("item"), "")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link's name is its last part, percent-encoded; its type by its ending.
    #[test]
    fn names_and_types() {
        assert_eq!(url_name("Sunday/Welcome Talk.mp4"), "Welcome%20Talk.mp4");
        assert_eq!(url_name("café.mp3"), "caf%C3%A9.mp3");
        assert_eq!(url_name("a-b_c.~d"), "a-b_c.~d");
        assert_eq!(content_type(Path::new("/x/Talk.MP4")), "video/mp4");
        assert_eq!(content_type(Path::new("/x/song.mp3")), "audio/mpeg");
        assert_eq!(content_type(Path::new("/x/slide.png")), "image/png");
        assert_eq!(content_type(Path::new("/x/slide.JPG")), "image/jpeg");
        assert_eq!(content_type(Path::new("/x/clip.opus")), "audio/ogg");
        assert_eq!(content_type(Path::new("/x/take.flac")), "audio/flac");
        assert_eq!(content_type(Path::new("/x/rec/track-1.wav")), "audio/wav");
        assert_eq!(
            content_type(Path::new("/x/rec/session.json")),
            "application/json"
        );
    }

    /// The base's path is taken off a request's (or not there at all); its end's `/` left
    /// off the links.
    #[test]
    fn a_base_with_a_path() {
        let l = Links::new("https://example.test/media/");
        assert_eq!(l.prefix, "/media");
        let v = l.make("a.mp4", PathBuf::from("/nowhere/a.mp4"));
        let url = v["url"].as_str().unwrap();
        assert!(url.starts_with("https://example.test/media/lib/"), "{url}");
        assert!(url.ends_with("/a.mp4"), "{url}");
        let token = url.split('/').nth_back(1).unwrap();
        assert_eq!(token.len(), 32);
        let req = |path: &str| Request {
            method: "GET".into(),
            path: path.into(),
            query: String::new(),
            headers: Default::default(),
            body: Vec::new(),
            peer: std::net::Ipv4Addr::LOCALHOST.into(),
            tls: false,
        };
        // (The file isn't there: found by its token both ways, then not found on disk.)
        for p in [
            format!("/media/lib/{token}/a.mp4"),
            format!("/lib/{token}/a.mp4"),
        ] {
            let r = l.answer(&req(&p));
            assert_eq!(r.status, "404 Not Found", "{p}");
            assert!(
                String::from_utf8_lossy(&r.body).contains("no such file"),
                "{p}"
            );
        }
        // Another method, a token never given: not found; a link that has ended: refused.
        let mut post = req(&format!("/lib/{token}/a.mp4"));
        post.method = "POST".into();
        assert_eq!(l.answer(&post).status, "404 Not Found");
        let never = format!("/lib/{}/a.mp4", "0".repeat(32));
        assert!(String::from_utf8_lossy(&l.answer(&req(&never)).body).contains("no such link"));
        l.tokens.lock_ok().get_mut(token).unwrap().1 = 1;
        assert_eq!(
            l.answer(&req(&format!("/lib/{token}/a.mp4"))).status,
            "403 Forbidden"
        );
        // (Ended links forgotten as the next is made.)
        l.make("b.mp4", PathBuf::from("/nowhere/b.mp4"));
        assert!(!l.tokens.lock_ok().contains_key(token));
        assert!(Links::new("http://h:1").prefix.is_empty());
    }
}
