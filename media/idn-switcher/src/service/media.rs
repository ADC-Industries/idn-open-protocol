//! The switcher's media library: files, stills, playlists.

use super::*;

impl MediaFiles {
    /// The site's library and its catalog, as found in the last 30 s, else again.
    pub(super) fn library(
        &self,
        node: &idn_open_protocol::node::Node,
    ) -> std::io::Result<(Arc<idn_library::Library>, idn_library::Catalog)> {
        let mut held = self.library.lock_ok();
        if let Some((at, lib, cat)) = held.as_ref()
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok((lib.clone(), cat.clone()));
        }
        let lib = Arc::new(idn_library::Library::find(
            node.enrollment().clone(),
            Duration::from_secs(10),
        )?);
        let cat = lib.catalog()?;
        *held = Some((std::time::Instant::now(), lib.clone(), cat.clone()));
        Ok((lib, cat))
    }

    /// The folders local files and folders may be in (§S.17a): the switcher's own, the
    /// machine's media folder (the Node's, asked now), the recordings folder.
    pub(super) fn roots(&self) -> Vec<std::path::PathBuf> {
        allowed_roots(&self.roots, self.node.get().map(|n| &**n))
    }

    /// Where a file input's name points (§S.18): an address (`https://…`, `rtsp://…`: a
    /// network address, as it is); a full path only inside the allowed folders
    /// ([`MediaFiles::roots`]); a name without a folder of its own in the machine's media
    /// folder (the Node's; without one, the switcher's own folder), so a saved show works
    /// on any machine with the file there; `library:FOLDER/FILE` the site's media
    /// library's item, fetched into the media folder at the same place the first time (or
    /// when the library's copy has another size) and played from there, the network not
    /// needed while it plays. A local path is checked again each time it is read (a link
    /// made meanwhile can't lead out). (any full path, and
    /// `file://` addresses, were read.)
    pub(super) fn resolve(&self, name: &str) -> Result<String, String> {
        if name.contains("://") {
            return network_address(name).map(|()| name.to_owned());
        }
        let (item, local) = self.local_path(name)?;
        // (Checked before a library item is fetched there: a link in the media folder
        // can't send the download elsewhere.)
        let at = self.confined(name, &local)?;
        if let (Some(id), Some(node)) = (item, self.node.get()) {
            let (lib, cat) = self
                .library(node)
                .map_err(|e| format!("{name}: the site's library: {e}"))?;
            let it = cat
                .item(id)
                .ok_or_else(|| format!("{name}: not in the site's library"))?;
            if std::fs::metadata(&local).map(|m| m.len()).ok() != Some(it.size) {
                lib.fetch(id, &local, &mut |_, _| {})
                    .map_err(|e| format!("{name}: fetching it from the library: {e}"))?;
            }
            return self.confined(name, &local);
        }
        Ok(at)
    }

    /// Does the waiting there may be in making the saved input `x`: fetches what it is made
    /// from out of the site's library (its file, a list's items, a slideshow's pictures)
    /// and isn't on this machine yet, and tries its file's address (one that doesn't answer
    /// can take minutes to say so). `gone` is asked before each of them: once it says so,
    /// the rest isn't waited for.
    pub(super) fn make_ready(&self, x: &Value, gone: &dyn Fn() -> bool) -> Result<(), String> {
        let go_on = || match gone() {
            true => Err("no longer waited for".to_owned()),
            false => Ok(()),
        };
        let items = x["list"]["items"].as_array().into_iter().flatten();
        let pictures = x["slideshow"]["pictures"].as_array().into_iter().flatten();
        let names: Vec<&str> = std::iter::once(&x["file"])
            .chain(items.map(|i| &i["path"]))
            .chain(pictures)
            .filter_map(|n| n.as_str())
            .filter(|n| n.starts_with("library:"))
            .collect();
        // (Twice: after a long fetch the catalog kept is an old one, and is asked for again
        // here, not as the input is made.)
        for name in names.iter().chain(&names) {
            go_on()?;
            self.resolve(name)?;
        }
        #[cfg(feature = "ffmpeg")]
        if let Some(url) = x["file"].as_str().filter(|f| f.contains("://")) {
            go_on()?;
            let url = self.resolve(url)?;
            idn_ffmpeg::media::probe(&url, &self.ff).map_err(|e| format!("{url}: {e}"))?;
        }
        Ok(())
    }

    /// The file on this machine that `name` (not an address) stands for, not checked
    /// against the allowed folders yet, and the site's library item it is a copy of, if it
    /// is one.
    fn local_path<'a>(
        &self,
        name: &'a str,
    ) -> Result<(Option<&'a str>, std::path::PathBuf), String> {
        let p = std::path::Path::new(name);
        if p.is_absolute() {
            return Ok((None, p.to_path_buf()));
        }
        let (item, rel) = match name.strip_prefix("library:") {
            Some(i) => (Some(i.trim_start_matches('/')), i.trim_start_matches('/')),
            None => (None, name),
        };
        // Inside the media folder: no going above it.
        if std::path::Path::new(rel)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(format!(
                "{name}: a name inside the media folder (no \"..\")"
            ));
        }
        let own = || super::files_dir_in(&state_dir());
        let dir = match self.node.get() {
            Some(n) => {
                let media = n.media_dir().map_err(|e| format!("{name}: {e}"))?;
                // (With a Node reached after the start, what was found in the switcher's own
                // folder before it goes on from there.)
                if item.is_none()
                    && self.late.load(std::sync::atomic::Ordering::Relaxed)
                    && !media.join(rel).exists()
                    && own().join(rel).exists()
                {
                    own()
                } else {
                    media
                }
            }
            None if item.is_some() => {
                return Err(format!("{name}: the site's library needs the IDN Node"));
            }
            None => own(),
        };
        Ok((item, dir.join(rel)))
    }

    /// When the file `name` is read from was last changed: a library item's copy on this
    /// machine (nothing is fetched). `None`: an address, or a file not there or not allowed.
    pub(super) fn stamp(&self, name: &str) -> Option<crate::FileStamp> {
        if name.contains("://") {
            return None;
        }
        let (_, local) = self.local_path(name).ok()?;
        let at = self.confined(name, &local).ok()?;
        crate::FileStamp::of(std::path::Path::new(&at))
    }

    /// `path` (absolute) as [`within`] the allowed folders, or the refusal naming `name`.
    fn confined(&self, name: &str, path: &std::path::Path) -> Result<String, String> {
        within(&self.roots(), path)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| not_allowed(name))
    }
}

impl Media {
    /// Where a file input's name points ([`MediaFiles::resolve`]).
    pub(super) fn resolve(&self, name: &str) -> Result<String, String> {
        self.files.resolve(name)
    }

    /// When the file `name` is read from was last changed ([`MediaFiles::stamp`]).
    pub(super) fn stamp(&self, name: &str) -> Option<crate::FileStamp> {
        self.files.stamp(name)
    }

    /// The outputs' maker for a file or list opened now.
    #[cfg(feature = "ffmpeg")]
    fn publisher(&self) -> Arc<idn_open_protocol::api::Publisher> {
        let all = self.publishers.lock_ok();
        all.last().expect("one from the start").clone()
    }

    /// A folder's entries (a list's or a slideshow's `folder`, §S.18): the folder named as
    /// [`Media::resolve`] reads it, inside the allowed folders, and only its entries that
    /// are files inside them too (a link out of them left out).
    pub(super) fn listing(&self, folder: &str) -> Result<Vec<std::fs::DirEntry>, String> {
        let roots = self.files.roots();
        let dir = self.resolve(folder)?;
        let dir = idn_common::fsutil::dir_inside(&roots, std::path::Path::new(&dir), None)
            .ok_or_else(|| format!("folder {folder}: not a folder in the switcher's media, recordings or files folder"))?;
        Ok(std::fs::read_dir(&dir)
            .map_err(|e| format!("folder {folder}: {e}"))?
            .filter_map(|e| e.ok())
            .filter(|e| idn_common::fsutil::file_inside(&roots, &e.path(), None).is_some())
            .collect())
    }

    /// Whether `name` is a folder there is (in the media folder unless a full path; a
    /// library item or an address never is).
    pub(super) fn is_dir(&self, name: &str) -> bool {
        !name.starts_with("library:")
            && !name.contains("://")
            && self
                .resolve(name)
                .is_ok_and(|d| std::path::Path::new(&d).is_dir())
    }

    /// Starts `path` playing; the address the switcher takes it from.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn open(
        &self,
        path: &str,
        looped: bool,
    ) -> Result<(String, idn_ffmpeg::player::FilePlayer), String> {
        use idn_ffmpeg::player::{FilePlayer, IdleDecode, PlayerConfig};
        use std::sync::atomic::{AtomicU32, Ordering};
        // A short name (source names are at most 63 bytes); it isn't announced anyway.
        static N: AtomicU32 = AtomicU32::new(1);
        // A picture is a one-frame file: looped, it is sent again and again, so the
        // switcher's input (connecting just after) gets it.
        let still = is_picture(path);
        let p = FilePlayer::open(
            &self.publisher(),
            idn_open_protocol::api::OutputConfig::new(&format!(
                "switcher media {}",
                N.fetch_add(1, Ordering::Relaxed)
            )),
            path,
            self.ff.clone(),
            PlayerConfig {
                looped: looped || still,
                // Pictures aren't for the GPU's video decoders.
                decoder: still.then_some(idn_ffmpeg::DecoderChoice::Software),
                // The switcher's input takes an H.264/HEVC file's own pictures and decodes
                // them itself: the player decoding them too (on the GPU, kept warm) was a
                // second 4K60 decode for nothing.
                idle: IdleDecode::Stop,
                // Pictures above the program's rate aren't downloaded or converted.
                picture_rate: Some(self.fps),
                ten_bit: self.ten_bit,
                ..Default::default()
            },
        )
        .map_err(|e| format!("{path}: {e}"))?;
        #[cfg(feature = "gpu")]
        p.use_gpu(self.gpu.clone());
        // A file whose own pictures pass through (H.264/HEVC without B-frames) is cheaper
        // over the network: the player doesn't decode, the switcher's input decodes on the
        // GPU. Others are taken in-process (the 220 scene's H.264 file cost
        // half a core and 8 ms a frame more in-process).
        // With the compositor's GPU, in-process instead: decoded on the GPU and kept there,
        // with no download, encode or second decode (§E.27). (Over the network such a
        // file came as SpeedHQ after all: the switcher's inputs take compressed video only
        // where the output sends it by itself, which a player's doesn't.)
        #[cfg(feature = "gpu")]
        let gpu = self.gpu.is_some();
        #[cfg(not(feature = "gpu"))]
        let gpu = false;
        if p.status().pass_through.is_ok() && !gpu {
            p.output().set_local_inputs(false);
        }
        Ok((format!("127.0.0.1:{}", p.output().port()), p))
    }

    /// Starts taking a stream in (§S.22) as the source `label`, by `idn-codec ingest`:
    /// the address the switcher takes it from.
    pub(super) fn open_stream(
        &self,
        url: &str,
        label: &str,
    ) -> Result<(String, crate::streams::StreamIn), String> {
        let ok = [
            "srt://", "rist://", "rtmp://", "rtmps://", "rtsp://", "rtsps://", "udp://", "http://",
            "https://",
        ]
        .iter()
        .any(|s| url.to_ascii_lowercase().starts_with(s));
        if !ok {
            return Err("stream: an srt://, rist://, rtmp(s)://, rtsp(s)://, udp:// or http(s):// (HLS) address".into());
        }
        let i = crate::streams::StreamIn::start(&crate::streams::ingest_exe(), url, label)
            .map_err(|e| e.to_string())?;
        Ok((i.address(), i))
    }

    /// Starts a list (§S.18) playing: the address the switcher takes it from, and the list
    /// as kept (its items with their ids).
    #[cfg(feature = "ffmpeg")]
    pub(super) fn open_list(
        &self,
        v: &Value,
    ) -> Result<(String, Value, idn_ffmpeg::player::ListPlayer), String> {
        use idn_ffmpeg::player::{ListConfig, ListPlayer};
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(1);
        let mut made = list_made(v, self)?;
        let items = list_items(&made, self)?;
        let p = ListPlayer::open(
            &self.publisher(),
            idn_open_protocol::api::OutputConfig::new(&format!(
                "switcher list {}",
                N.fetch_add(1, Ordering::Relaxed)
            )),
            items,
            self.ff.clone(),
            ListConfig {
                looped: v["loop"].as_bool().unwrap_or(true),
                shuffle: v["shuffle"].as_bool().unwrap_or(false),
                paused: v["paused"].as_bool().unwrap_or(false),
                ten_bit: self.ten_bit,
            },
        )
        .map_err(|e| e.to_string())?;
        number_items(&mut made, &p.items());
        Ok((format!("127.0.0.1:{}", p.output().port()), made, p))
    }

    /// What plays into input `id`, as [`state`](Self::state) lays it out but only its
    /// addresses, whole (`Null`: nothing plays into it). Never for the state.
    pub(super) fn to_keep(&self, id: u32) -> Value {
        if let Some((url, _)) = self.streams_in.lock_ok().get(&id) {
            return json!({"stream": {"url": url}});
        }
        #[cfg(feature = "ffmpeg")]
        {
            if let Some((path, _)) = self.players.lock_ok().get(&id) {
                return json!({ "path": path });
            }
            if let Some((made, _)) = self.lists.lock_ok().get(&id) {
                return json!({"list": {"items": made["items"]}});
            }
        }
        Value::Null
    }

    /// What plays, by input, for the state: addresses without their secrets (the state
    /// reaches every client).
    pub(super) fn state(&self) -> Value {
        let mut m = serde_json::Map::new();
        for (id, (raw_url, i)) in self.streams_in.lock_ok().iter() {
            let st = i.status();
            let url = &hide_password(raw_url);
            // Its state can quote the address (an error opening it).
            let state = st.state.replace(raw_url.as_str(), url);
            m.insert(
                id.to_string(),
                json!({"stream": {
                    "url": url, "state": state, "video": st.video,
                    "pictures": st.pictures, "reconnects": st.reconnects, "receivers": st.receivers,
                }, "path": url, "state": if st.state == "receiving" { "playing" } else { "waiting" },
                   "error": "", "position": Value::Null, "duration": Value::Null}),
            );
        }
        #[cfg(feature = "ffmpeg")]
        {
            use idn_ffmpeg::player::PlayerState;
            for (id, (path, p)) in self.players.lock_ok().iter() {
                let st = p.status();
                let (state, error) = match st.state {
                    PlayerState::Playing => ("playing", String::new()),
                    PlayerState::Paused => ("paused", String::new()),
                    PlayerState::Ended => ("ended", String::new()),
                    PlayerState::Failed(e) => ("failed", e),
                };
                let mut entry = json!({"path": path, "state": state, "error": error,
                           "position": st.position.as_secs_f64(),
                           "duration": st.duration.map(|d| d.as_secs_f64()),
                           // How its decoding keeps up (sound gaps under load).
                           "decoder": st.decoder, "decode_ms": (st.decode_ms * 10.0).round() / 10.0,
                           "shifted_ms": st.shifted.as_millis() as u64,
                           "late_pictures": st.late_pictures, "caught_up": st.caught_up,
                           "video_errors": st.video_errors});
                hide_addresses(&mut entry);
                m.insert(id.to_string(), entry);
            }
            for (id, (made, p)) in self.lists.lock_ok().iter() {
                let st = p.status();
                let item = st.player.as_ref();
                let state = match item.map(|i| &i.state) {
                    _ if st.ended => "ended",
                    Some(PlayerState::Paused) => "paused",
                    Some(PlayerState::Failed(_)) => "failed",
                    Some(_) if st.paused => "paused",
                    Some(_) => "playing",
                    None => "stopped",
                };
                let mut entry = json!({"list": {
                        "items": made["items"], "loop": made["loop"], "shuffle": made["shuffle"],
                        "index": st.index, "count": st.count, "item": st.item,
                        "paused": st.paused, "ended": st.ended, "error": st.error,
                        "skipped": st.skipped.map(|s| json!({
                            "id": s.id, "path": s.path, "error": s.error,
                        })),
                    }, "path": st.item.clone().unwrap_or_default(), "state": state,
                       "error": st.error.clone().unwrap_or_default(),
                       "position": item.map(|i| i.position.as_secs_f64()),
                       "duration": item.and_then(|i| i.duration).map(|d| d.as_secs_f64())});
                hide_addresses(&mut entry);
                m.insert(id.to_string(), entry);
            }
        }
        Value::Object(m)
    }
}

/// A file input's network address (§S.17a): any host, as before, but only a network
/// protocol FFmpeg reads from the network (`file://` and the like would read this
/// machine's files past the allowed folders).
pub(super) fn network_address(url: &str) -> Result<(), String> {
    const SCHEMES: &[&str] = &[
        "http", "https", "rtsp", "rtsps", "rtmp", "rtmps", "srt", "rist", "udp", "rtp", "tcp",
    ];
    let scheme = url
        .split_once("://")
        .map_or("", |x| x.0)
        .to_ascii_lowercase();
    if SCHEMES.contains(&scheme.as_str()) {
        Ok(())
    } else {
        Err(format!(
            "{url}: an http(s), rtsp(s), rtmp(s), srt, rist, udp, rtp or tcp address, or a file in the switcher's media, recordings or files folder"
        ))
    }
}
