use super::*;
use crate::engine::{ConsoleConfig, OfflineConfig};
use crate::testkit::{self, ended, offline, read_wav, rms, sine};
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;
use idn_plugin_host::protocol::ChainAudio;

#[test]
fn an_export_is_counted_at_its_least() {
    let wav = |float| Format::Wav { float };
    assert_eq!(least_bytes(wav(false), false, 48_000, 2), 288_000);
    assert_eq!(least_bytes(wav(true), false, 48_000, 2), 384_000);
    assert_eq!(least_bytes(Format::Flac, false, 48_000, 2), 0);
    // Measured first: as raw 32-bit samples meanwhile, whatever it ends as.
    assert_eq!(least_bytes(Format::Flac, true, 48_000, 2), 384_000);
}

/// A recording of two tracks (inputs 1 and 2) with two markers, in `root`: its folder
/// and the tracks' samples.
fn recording(root: &Path, name: &str, rate: u32) -> (PathBuf, [Vec<f32>; 2]) {
    let n = 3 * rate as usize;
    let tracks = [sine(440.0, 0.25, n, rate), sine(880.0, 0.1, n, rate)];
    let dir = testkit::recording(root, name, rate, [&tracks[0], &tracks[1]]);
    let markers = json!({"rate": rate, "next_id": 3, "markers": [
        {"id": 1, "at_samples": rate, "at_s": 1.0, "name": "Song"},
        {"id": 2, "at_samples": 2 * rate, "at_s": 2.0, "name": "Talk"},
    ]});
    std::fs::write(dir.join("markers.json"), markers.to_string()).unwrap();
    (dir, tracks)
}

/// An offline desk on a recording: at the recording's rate, the recording loaded, and
/// nothing of the network. A range from a marker to a time, as the main mix, the stems
/// and the tracks in one pass: files of exactly the range's length; the tracks the
/// recording's own samples; the mix and the stems the channels' sound all the way
/// through (no block silent); the markers in the range told as chapters.
#[test]
fn an_offline_desk_exports_a_range() {
    let root = TempDir::new("mixer-offline");
    let rate = 44_100;
    let (dir, tracks) = recording(root.path(), "Sunday", rate);
    let c = offline(root.path(), &dir, None);
    assert!(c.offline());
    assert_eq!(c.shared.rate, rate);
    assert_eq!(c.state()["soundcheck"]["name"], "Sunday");
    let id = c
        .render(&json!({
            "from": {"marker": 1}, "to": 2.5,
            "what": ["tracks", "main", "stems"],
        }))
        .unwrap();
    let last = ended(&c, &id);
    assert_eq!(last["ok"], true, "{last}");
    let n = (1.5 * f64::from(rate)) as usize;
    let (a, b) = (rate as usize, rate as usize + n);
    assert_eq!(last["name"], "Sunday 0h00m01s-0h00m02s");
    assert_eq!(last["seconds"], 1.5);
    let folder = PathBuf::from(last["folder"].as_str().unwrap());
    assert_eq!(
        folder,
        root.path().join("exports").join("Sunday 0h00m01s-0h00m02s")
    );
    assert!(folder.join("export.json").exists());
    // The chapters: the two markers, from the range's start.
    assert_eq!(
        last["chapters"],
        json!([{"at_s": 0.0, "name": "Song"}, {"at_s": 1.0, "name": "Talk"}])
    );
    let files: Vec<&str> = last["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["file"].as_str().unwrap())
        .collect();
    assert_eq!(files.len(), 5, "{files:?}");
    assert_eq!(files[0], "main.wav");
    // The tracks: the recording's samples, cut.
    for (file, t) in ["tracks/01 Pastor.wav", "tracks/02 Keys.wav"]
        .iter()
        .zip(&tracks)
    {
        assert!(files.contains(file), "{files:?}");
        let (r, ch) = read_wav(&folder.join(file));
        assert_eq!((r, ch.len()), (rate, 1));
        assert_eq!(ch[0], t[a..b], "{file}");
    }
    // The mix and the stems: the range's length, and sound in every 10 ms of them.
    let mut checked = 0;
    for file in &files {
        if file.starts_with("tracks/") {
            continue;
        }
        let (r, ch) = read_wav(&folder.join(file));
        assert_eq!(r, rate);
        assert_eq!(ch.len(), if *file == "main.wav" { 2 } else { 1 }, "{file}");
        for side in &ch {
            assert_eq!(side.len(), n, "{file}");
            for (k, part) in side.chunks(441).enumerate() {
                assert!(rms(part) > 0.01, "{file}: quiet at {} ms", k * 10);
            }
        }
        checked += 1;
    }
    assert_eq!(checked, 3);
    // No leftovers, and the desk is the clock's again.
    let left: Vec<_> = walk(&folder)
        .into_iter()
        .filter(|p| p.to_string_lossy().contains(".part"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(!c.shared.render.hold.load(Ordering::Relaxed));
    assert_eq!(c.render_state()["running"], Value::Null);
    // Stored on this machine: nothing said of the library.
    assert_eq!(last["store"], "local");
    assert!(last.get("library").is_none(), "{last}");
    let about: Value =
        serde_json::from_slice(&std::fs::read(folder.join("export.json")).unwrap()).unwrap();
    assert_eq!(about["store"], "local");
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.path().is_dir() {
            out.extend(walk(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out
}

/// The main mix to a loudness target: measured, one gain, the result at the target; a
/// second export of the same name gets a folder of its own.
#[test]
fn an_export_to_a_loudness_target() {
    let root = TempDir::new("mixer-offline-lufs");
    let (dir, _) = recording(root.path(), "Evening", 48_000);
    let c = offline(root.path(), &dir, None);
    let ask = json!({"what": "main", "name": "Podcast",
        "loudness": {"lufs": -23, "true_peak": -2}, "format": {"type": "wav", "bits": 24}});
    let first = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(first["ok"], true, "{first}");
    let f = &first["files"][0];
    let gain = f["gain_db"].as_f64().unwrap();
    assert!(
        (f["measured_lufs"].as_f64().unwrap() + gain + 23.0).abs() < 0.05,
        "{f}"
    );
    let folder = PathBuf::from(first["folder"].as_str().unwrap());
    let (_, ch) = read_wav(&folder.join("main.wav"));
    assert_eq!(ch[0].len(), 3 * 48_000);
    // As loud as asked: measured again from the file.
    let raw_dir = TempDir::new("mixer-offline-lufs-check");
    let mut w = RawWriter::create(&raw_dir.path().join("x.f32"), 48_000, 2).unwrap();
    w.write(&[&ch[0], &ch[1]], ch[0].len()).unwrap();
    let m = finish::measure(&w.done().unwrap(), &AtomicBool::new(false)).unwrap();
    assert!((m.lufs + 23.0).abs() < 0.3, "{m:?}");
    assert!(m.true_peak <= -1.9, "{m:?}");
    let second = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(second["name"], "Podcast (2)");
}

/// A coded file to a loudness target (with the encoder here): the measured copy and the
/// encoder's input are two files, and nothing but the result is left.
#[test]
fn a_coded_export_to_a_loudness_target() {
    let root = TempDir::new("mixer-offline-lufs-coded");
    let (dir, _) = recording(root.path(), "Evening", 48_000);
    let c = offline(root.path(), &dir, None);
    for format in [
        Format::Flac,
        Format::Mp3 { kbps: 192 },
        Format::Opus { kbps: 128 },
    ] {
        if let Err(e) = idn_common::media_worker::can_make(format.encoder().unwrap()) {
            idn_common::testing::skip("ffmpeg", e);
            continue;
        }
        let format = format.ext();
        let ask = json!({"what": "main", "name": format, "format": format,
            "loudness": {"lufs": -16, "true_peak": -1}});
        let done = ended(&c, &c.render(&ask).unwrap());
        assert_eq!(done["ok"], true, "{format}: {done}");
        let folder = PathBuf::from(done["folder"].as_str().unwrap());
        let mut left: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["export.json".to_owned(), format!("main.{format}")]);
        assert!(
            std::fs::metadata(folder.join(format!("main.{format}")))
                .unwrap()
                .len()
                > 1000
        );
    }
}

/// A track whose file isn't in the recording's folder is left out of an export, which says
/// so (`missing`); a whole recording's export says nothing of it.
#[test]
fn an_export_names_the_tracks_it_didnt_find() {
    let root = TempDir::new("mixer-offline-missing");
    let (dir, _) = recording(root.path(), "Morning", 48_000);
    let c = offline(root.path(), &dir, None);
    let ask = json!({"to": 0.5, "what": ["main"]});
    let whole = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(whole["ok"], true, "{whole}");
    assert!(whole["missing"].is_null(), "{whole}");
    drop(c);
    std::fs::remove_file(dir.join("02 Keys.wav")).unwrap();
    let c = offline(root.path(), &dir, None);
    let part = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(part["ok"], true, "{part}");
    assert_eq!(part["missing"], json!(["02 Keys.wav"]), "{part}");
}

/// What can't be exported is refused when asked, with the reason; a live desk makes no
/// exports.
#[test]
fn exports_refused() {
    let root = TempDir::new("mixer-offline-refused");
    let (dir, _) = recording(root.path(), "Morning", 48_000);
    // (Another recording, at another rate than the desk's.)
    recording(root.path(), "Evening", 44_100);
    let c = offline(root.path(), &dir, None);
    for (ask, word) in [
        (json!({"recording": "Nowhere"}), "Nowhere"),
        (json!({"recording": "Evening"}), "44100 Hz"),
        (json!({"recording": "../x"}), "folder name"),
        (json!({"what": "everything"}), "what"),
        // (This desk has no media library to store it in.)
        (json!({"store": "library"}), "no media library"),
        (json!({"store": "elsewhere"}), "store"),
        (json!({"library": true}), "library: use store"),
    ] {
        let e = c.render(&ask).unwrap_err();
        assert!(e.contains(word), "{ask}: {e}");
    }
    // Told at its end: a range with nothing in it, a marker the recording doesn't have.
    for (ask, word) in [
        (json!({"from": 2, "to": 1}), "range"),
        (json!({"from": {"marker": 9}}), "marker 9"),
        (json!({"what": {"bus": 40}}), "bus 40"),
    ] {
        let last = ended(&c, &c.render(&ask).unwrap());
        assert_eq!(last["ok"], false, "{last}");
        assert!(last["error"].as_str().unwrap().contains(word), "{last}");
    }
    // Nothing left of those in the exports folder.
    let made = std::fs::read_dir(root.path().join("exports"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(made, 0);
    assert!(c.render_cancel(None).is_err());
    let live = Console::start(ConsoleConfig {
        mdns: Some(false),
        recordings: Some(root.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    assert!(
        live.render(&json!({"recording": "Morning"}))
            .unwrap_err()
            .contains("offline")
    );
    assert!(!live.offline());
}

/// An offline desk has no output of its own on the network and no endpoints at its
/// start, the recording's desk's included; one is added to it on the main mix or a mix
/// bus by name, on the desk outputs the patch has that bus on.
#[test]
fn an_offline_desk_is_given_its_endpoints() {
    let root = TempDir::new("mixer-offline-endpoints");
    let (dir, _) = recording(root.path(), "Night", 48_000);
    // The desk the recording was made on had an endpoint of its own.
    let mut was = crate::desk::Settings::new(4);
    was.endpoints.push(crate::desk::Endpoint {
        id: "e1".into(),
        name: "Stream".into(),
        outputs: vec![1, 2],
    });
    std::fs::write(dir.join("desk.json"), serde_json::to_vec(&was).unwrap()).unwrap();
    let c = offline(root.path(), &dir, None);
    assert_eq!(c.settings().channels.len(), 4, "as the recording's desk");
    assert!(c.settings().endpoints.is_empty());
    let id = c
        .endpoint_add(&json!({"name": "Studio", "bus": "main"}))
        .unwrap();
    let s = c.settings();
    let outs = s.endpoints[0].outputs.clone();
    assert_eq!((s.endpoints[0].id.as_str(), outs.len()), (id.as_str(), 2));
    assert_eq!(s.outputs[outs[0] - 1], "bus:0");
    assert_eq!(s.outputs[outs[1] - 1], "bus:1");
    // Moved to mix bus 3; a bus the desk doesn't have is refused.
    c.endpoint(&json!({"id": id, "bus": 3})).unwrap();
    let s = c.settings();
    let outs = &s.endpoints[0].outputs;
    assert_eq!(s.outputs[outs[0] - 1], "bus:6");
    assert_eq!(s.outputs[outs[1] - 1], "bus:7");
    assert!(c.endpoint_add(&json!({"name": "X", "bus": 99})).is_err());
    assert!(
        c.endpoint_add(&json!({"name": "Y", "bus": "stream"}))
            .is_err()
    );
}

/// While an export has the desk its receivers get silence, and the numbers of that go on
/// from the sound's before it, and the sound's after it from those.
#[test]
fn the_sample_numbers_go_on_over_an_exports_silence() {
    use crate::engine::tests::{listen, next_numbered};
    let c = Console::start(ConsoleConfig {
        name: "Silence test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let render = &c.shared.render;
    let input = listen(c.output().port());
    // (On a busy machine the desk may leave blocks out: tried again then.)
    let whole = idn_common::testing::wait_until(Duration::from_secs(60), || {
        let mut next: Option<idn_sound::time::Account> = None;
        let (mut goes_on, mut silent) = (true, false);
        for b in 0..240 {
            if b == 40 || b == 140 {
                render.hold.store(b == 40, Ordering::Release);
            }
            silent |= render.parked.load(Ordering::Acquire);
            let (account, _, len) = next_numbered(&input);
            goes_on &= next.is_none_or(|n| n == account);
            next = Some(account.skip(len));
        }
        goes_on && silent
    });
    assert!(whole, "the numbers never went on");
}

/// An offline desk's own output listens on this machine only: its port answers on the
/// loopback address and is closed on the machine's network address.
#[test]
fn an_offline_desk_opens_no_port_to_the_network() {
    use std::net::{SocketAddr, TcpStream, UdpSocket};
    let root = TempDir::new("offline-port");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let c = offline(root.path(), &dir, None);
    let port = c.output().port();
    let wait = Duration::from_secs(2);
    let local = SocketAddr::from(([127, 0, 0, 1], port));
    assert!(TcpStream::connect_timeout(&local, wait).is_ok(), "loopback");
    // (This machine's address on its network, as a socket towards another network has
    // it; a machine with no network has none to check.)
    let own = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").and(s.local_addr()))
        .map(|a| a.ip());
    if let Ok(ip) = own.as_ref().map(|ip| *ip).map_err(|_| ())
        && !ip.is_loopback()
        && !ip.is_unspecified()
    {
        let outside = SocketAddr::new(ip, port);
        assert!(
            TcpStream::connect_timeout(&outside, wait).is_err(),
            "open on {outside}"
        );
    }
}

/// An offline desk with a media library, its exports going to `exports`.
fn offline_with_library(root: &TempDir, recording: &Path, exports: &Path, lib: &Path) -> Console {
    // (A library's folder has its hidden one: an empty mount point none.)
    std::fs::create_dir_all(lib.join(idn_library::META_DIR)).unwrap();
    Console::start_offline(OfflineConfig {
        recording: recording.to_owned(),
        state_dir: Some(root.path().join("state")),
        exports: Some(exports.to_owned()),
        library: Some(lib.to_owned()),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap()
}

/// The library's catalog, as its server lists it and as it sends it: item `path`'s kind
/// and whether it is local only, in both.
fn listed(lib: &Path, path: &str) -> (String, bool) {
    let s = idn_library::server::LibraryServer::open(lib, "Test").unwrap();
    let cat = s.catalog();
    let it = cat
        .items
        .iter()
        .find(|i| i.path == path)
        .unwrap_or_else(|| panic!("{path} not listed"));
    let sent: Value = serde_json::from_slice(&cat.to_json_text()).unwrap();
    let one = sent["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["path"] == path)
        .unwrap()
        .clone();
    assert_eq!(one["local_only"], json!(it.local_only), "{one}");
    assert_eq!(it.to_json()["local_only"], json!(it.local_only));
    let r = (it.kind.clone(), it.local_only);
    drop(s);
    r
}

/// The library's look, at once: whether it lists something at or under `path`.
fn looked(lib: &Path, path: &str) -> bool {
    let mut ix = idn_library::index::Index::open(lib);
    ix.rescan();
    let under = format!("{path}/");
    ix.items()
        .any(|e| e.path == path || e.path.starts_with(&under))
}

/// An export stored in the library: written once, straight into a new folder of the
/// library's `Exports/` named as the export, with its `export.json` as any export has
/// it; while it is made, in a hidden folder beside it that the library's look passes
/// over, given its name once done (nothing left hidden). Nothing in the desk's exports
/// folder. The end says where; the library lists the files as sound items that stay on
/// this campus. A second export of the name gets a folder of its own.
#[test]
fn an_export_is_stored_in_the_library() {
    let root = TempDir::new("mixer-offline-store");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let lib = root.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let exports = root.path().join("exports");
    let c = offline_with_library(&root, &dir, &exports, &lib);
    let ask = json!({"what": ["main", "stems"], "name": "Sunday", "store": "library"});
    let last = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["store"], "library");
    let part = part_dir(&lib.join(EXPORTS), "Sunday");
    let l = &last["library"];
    assert_eq!(l["folder"], "Exports/Sunday", "{last}");
    assert!(
        l.get("in_place").is_none() && l.get("linked").is_none(),
        "{l}"
    );
    let items = l["items"].as_array().unwrap();
    assert_eq!(items.len(), last["files"].as_array().unwrap().len());
    assert_eq!(items[0]["path"], "Exports/Sunday/main.wav");
    assert_eq!(items[0]["what"], "main");
    // Its folder on the disk is the library's.
    let folder = PathBuf::from(last["folder"].as_str().unwrap());
    assert_eq!(folder, lib.join("Exports/Sunday"));
    assert_eq!(last["name"], "Sunday");
    for it in items {
        assert!(lib.join(it["path"].as_str().unwrap()).is_file(), "{it}");
    }
    // Nothing hidden left, nothing but the sound files and what the export says of them.
    let made = walk(&lib.join("Exports"));
    assert_eq!(made.len(), items.len() + 1, "{made:?}");
    assert!(!part.exists());
    assert!(
        !std::fs::read_dir(lib.join("Exports")).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with('.'))
    );
    let about: Value =
        serde_json::from_slice(&std::fs::read(folder.join("export.json")).unwrap()).unwrap();
    assert_eq!(about["store"], "library");
    assert_eq!(about["library"], *l);
    assert_eq!(about["folder"], last["folder"]);
    assert!(!items.iter().any(|it| it["file"] == "export.json"));
    // Nothing in the desk's own exports folder.
    let local = std::fs::read_dir(&exports).map(|d| d.count()).unwrap_or(0);
    assert_eq!(local, 0);
    // What a pass writes in while it runs: hidden, never listed by the library's look.
    make_part(&part).unwrap();
    std::fs::copy(folder.join("main.wav"), part.join("main.wav")).unwrap();
    assert!(!looked(&lib, "Exports/.Sunday.part"));
    assert!(looked(&lib, "Exports/Sunday"));
    // An export of that name asked for meanwhile is refused when asked.
    let busy = c.render(&ask).unwrap_err();
    assert!(busy.contains("is being made in the library"), "{busy}");
    std::fs::remove_dir_all(&part).unwrap();
    // Listed by the library: the main mix and a stem.
    let stem = items[1]["path"].as_str().unwrap().to_owned();
    assert!(stem.starts_with("Exports/Sunday/stems/"), "{stem}");
    assert_eq!(
        listed(&lib, "Exports/Sunday/main.wav"),
        ("sound".into(), true)
    );
    assert_eq!(listed(&lib, &stem), ("sound".into(), true));
    let second = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(
        second["library"]["folder"], "Exports/Sunday (2)",
        "{second}"
    );
    assert_eq!(second["name"], "Sunday (2)");
}

/// A hidden folder a desk that stopped left in the library (nothing in it changed for a
/// minute) is taken away before an export of that name; one still being written is not
/// touched, and that export refused. A cancelled export leaves nothing in the library.
/// (Folders' times set: on Unix.)
#[cfg(unix)]
#[test]
fn an_export_to_the_library_cancelled_or_left_behind() {
    let root = TempDir::new("mixer-offline-store-left");
    let (dir, _) = recording(root.path(), "Evening", 48_000);
    let lib = root.path().join("library");
    let part = lib.join("Exports/.Evening.part");
    std::fs::create_dir_all(part.join("stems")).unwrap();
    std::fs::write(part.join("stems/01 Pastor.wav"), b"half").unwrap();
    let c = offline_with_library(&root, &dir, &root.path().join("exports"), &lib);
    let ask = json!({"what": "main", "store": "library"});
    // Still being written (just now): refused at its start, left as it is.
    let last = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(last["ok"], false, "{last}");
    assert!(
        last["error"].as_str().unwrap().contains("being made"),
        "{last}"
    );
    assert!(part.join("stems/01 Pastor.wav").is_file());
    // Left by a desk that stopped: taken away, the export made.
    let old = std::time::SystemTime::now() - Duration::from_secs(120);
    std::fs::File::options()
        .write(true)
        .open(part.join("stems/01 Pastor.wav"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    for d in [part.join("stems"), part.clone()] {
        std::fs::File::open(&d).unwrap().set_modified(old).unwrap();
    }
    let last = ended(&c, &c.render(&ask).unwrap());
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["library"]["folder"], "Exports/Evening");
    assert!(!part.exists());
    assert!(!lib.join("Exports/Evening/stems").exists());
    // Cancelled as soon as it is under way: nothing left, hidden or not. (Done before
    // the cancel came: made whole, nothing hidden left either.)
    let ask = json!({"what": ["main", "stems", "tracks"], "name": "Gone", "store": "library"});
    let id = c.render(&ask).unwrap();
    let _ = c.render_cancel(None);
    let last = ended(&c, &id);
    if last["ok"] == false {
        assert_eq!(last["cancelled"], true, "{last}");
        assert!(!lib.join("Exports/Gone").exists());
    }
    assert!(!lib.join("Exports/.Gone.part").exists());
}

/// Stored locally, the exports folder must be outside the library (local means this
/// machine only): one in the library, its `Exports/` or the library itself, is refused
/// at once, nothing made there; stored in the library, the export goes to the library
/// all the same. A desk with no library stores locally wherever its folder is.
#[test]
fn a_local_export_is_never_in_the_library() {
    let root = TempDir::new("mixer-offline-local");
    let (dir, _) = recording(root.path(), "Evening", 48_000);
    let lib = root.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    for exports in [lib.join("Exports"), lib.join("Stuff/Deeper"), lib.clone()] {
        let c = offline_with_library(&root, &dir, &exports, &lib);
        for ask in [
            json!({"what": "main"}),
            json!({"what": "main", "store": "local"}),
        ] {
            let e = c.render(&ask).unwrap_err();
            assert!(e.contains("outside the library"), "{e}");
        }
        assert!(!exports.join("Evening").exists());
        assert_eq!(exports.exists(), exports == lib, "{}", exports.display());
        assert!(!lib.join("Stuff").exists());
        let last = ended(
            &c,
            &c.render(&json!({"what": "main", "store": "library"}))
                .unwrap(),
        );
        assert_eq!(last["ok"], true, "{last}");
        assert_eq!(last["library"]["folder"], "Exports/Evening");
        std::fs::remove_dir_all(lib.join("Exports/Evening")).unwrap();
        drop(c);
    }
    // No library: stored locally, wherever the exports folder is.
    let c = offline(root.path(), &dir, None);
    let last = ended(&c, &c.render(&json!({"what": "main"})).unwrap());
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["store"], "local");
}

/// A stand-in for the plugin host: each chain hands its sound on 100 samples later.
#[derive(Default)]
struct Later {
    lines: Mutex<std::collections::BTreeMap<(u32, usize), VecDeque<f32>>>,
    done: Mutex<std::collections::BTreeMap<u64, Vec<ChainAudio>>>,
}

const LATER: u32 = 100;

impl crate::desk::Inserts for Later {
    fn submit(&self, seq: u64, chains: &[ChainAudio]) {
        let mut chains = chains.to_vec();
        let mut lines = self.lines.lock_ok();
        for c in &mut chains {
            let id = c.chain;
            for (ch, part) in c.data.chunks_mut(c.frames as usize).enumerate() {
                let line = lines
                    .entry((id, ch))
                    .or_insert_with(|| vec![0.0; LATER as usize].into());
                for v in part {
                    line.push_back(*v);
                    *v = line.pop_front().unwrap();
                }
            }
        }
        self.done.lock_ok().insert(seq, chains);
    }

    fn take(&self, seq: u64, _wait: Duration) -> Option<Vec<ChainAudio>> {
        self.done.lock_ok().remove(&seq)
    }
}

/// The desk delays its sound (plugins on a channel and on the main bus, the line-up of
/// another channel's noise suppression): the mix, the stems and the tracks of an export
/// are still the range to the sample, from its first frames to its last.
#[test]
fn every_file_of_an_export_lines_up() {
    let root = TempDir::new("mixer-offline-lines-up");
    let rate = 48_000u32;
    let (dir, tracks) = recording(root.path(), "Sunday", rate);
    let len = tracks[0].len();
    // Silence on the first track; clicks on the second, at both ends too.
    let clicks = [10, len / 2, len - 5];
    for (file, at) in [("01 Pastor.wav", &[][..]), ("02 Keys.wav", &clicks[..])] {
        let mut t = vec![0f32; len];
        at.iter().for_each(|&k| t[k] = 0.5);
        let mut w = WavWriter::create(&dir.join(file), Pcm::F32, 1, rate).unwrap();
        w.write(&t).unwrap();
        w.sync().unwrap();
    }
    let c = offline(root.path(), &dir, None);
    c.channel(1, &json!({"denoise": true})).unwrap();
    drop(c.shared.desk.lock_ok().set_plugins(
        Some(Arc::new(Later::default())),
        std::collections::BTreeMap::from([
            (crate::desk::channel_chain(1), LATER),
            (crate::desk::MAIN_CHAIN, LATER),
        ]),
    ));
    {
        let d = c.shared.desk.lock_ok();
        let (stems, buses) = d.export_latency();
        let nr = idn_dsp::denoise::latency(rate);
        let stage = d.block() + LATER as usize;
        assert_eq!((stems, buses), (nr + stage, nr + 2 * stage));
    }
    // (The channels' line-up as the suppression needs it: a few blocks on the desk's clock.)
    std::thread::sleep(Duration::from_millis(300));
    let places = |x: &[f32]| -> Vec<usize> {
        let most = x.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(most > 0.05, "silent: {most}");
        (0..x.len()).filter(|&k| x[k].abs() > most / 2.0).collect()
    };
    let last = ended(
        &c,
        &c.render(&json!({"what": ["main", "stems", "tracks"]}))
            .unwrap(),
    );
    assert_eq!(last["ok"], true, "{last}");
    let folder = PathBuf::from(last["folder"].as_str().unwrap());
    let mut seen = 0;
    for f in last["files"].as_array().unwrap() {
        let file = f["file"].as_str().unwrap();
        let (_, ch) = read_wav(&folder.join(file));
        assert_eq!(ch[0].len(), len, "{file}");
        if file.contains("/01") {
            continue;
        }
        assert_eq!(places(&ch[0]), clicks, "{file}");
        seen += 1;
    }
    assert_eq!(seen, 3, "{last}");
}

/// What of a block a file takes: nothing before the range's start or past its end, a
/// block come again (the delay got longer) once, one passed over (shorter) as silence.
#[test]
fn a_block_is_written_where_it_belongs() {
    // (next, the range's end, the block's first frame) with blocks of 128.
    for (next, b, at, want) in [
        (0, 1000, -200, (0, 128, 128)),
        (0, 1000, -100, (0, 100, 128)),
        (28, 1000, 28, (0, 0, 128)),
        (900, 1000, 900, (0, 0, 100)),
        (1000, 1000, 1000, (0, 0, 0)),
        (128, 1000, 100, (0, 28, 128)),
        (128, 1000, 0, (0, 128, 128)),
        (128, 1000, 168, (40, 0, 128)),
        (900, 1000, 1100, (100, 0, 0)),
    ] {
        let (gap, skip, end) = due(next, b, at, 128);
        assert_eq!((gap, end - skip), (want.0, want.2 - want.1), "{next} {at}");
        if end > skip {
            assert_eq!((skip, end), (want.1, want.2), "{next} {at}");
        }
    }
}

/// While an export runs every change of the desk is refused, saying so (a conflict over
/// HTTP), and nothing of it is taken; it is taken once the export has ended.
#[test]
fn the_desk_is_not_changed_while_an_export_runs() {
    use idn_web::engine::Engine as _;
    let root = TempDir::new("mixer-offline-busy");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let c = offline(root.path(), &dir, None);
    c.snapshot_save("Before").unwrap();
    let was = c.settings();
    let running = Running::begin(&c.shared, &dir);
    for (cmd, body) in [
        ("channel", json!({"n": 1, "fader": -10.0})),
        ("bus", json!({"bus": "main", "fader": -10.0})),
        ("snapshot_recall", json!({"name": "Before"})),
        ("desk", json!({"solo_afl": true})),
    ] {
        assert_eq!(c.command(cmd, &body).unwrap_err(), BUSY, "{cmd}");
    }
    let who = idn_web::Who::host("");
    let e = c
        .run_for(&who, "channel", &json!({"n": 1, "fader": -10.0}))
        .unwrap_err();
    assert_eq!((e.status, e.why.as_str()), ("409 Conflict", BUSY));
    assert_eq!(c.settings(), was);
    drop(running);
    c.command("channel", &json!({"n": 1, "fader": -10.0}))
        .unwrap();
    assert_eq!(c.settings().channels[0].fader, -10.0);
    // After an export of its own too.
    let last = ended(&c, &c.render(&json!({"what": "main"})).unwrap());
    assert_eq!(last["ok"], true, "{last}");
    c.command("channel", &json!({"n": 1, "fader": -5.0}))
        .unwrap();
}

/// A desk records or exports, never both: an export takes the desk from its clock, and a
/// recording would miss that time. Each is taken once the other has ended.
#[test]
fn no_export_while_the_desk_records_nor_the_other_way() {
    use idn_web::engine::Engine as _;
    let root = TempDir::new("mixer-offline-records");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let c = offline(root.path(), &dir, None);
    let ask = json!({"what": "main"});
    c.record_start(Some(vec![1]), Some("Again")).unwrap();
    assert_eq!(c.render(&ask).unwrap_err(), RECORDING);
    let who = idn_web::Who::host("");
    let e = c.run_for(&who, "render", &ask).unwrap_err();
    assert_eq!((e.status, e.why.as_str()), ("409 Conflict", RECORDING));
    assert!(!c.shared.render.pending());
    // (The answer says the recording's name, and its stop how it went.)
    let how = c.run_for(&who, "record_stop", &json!({})).unwrap();
    assert!(how["seconds"].is_number(), "{how}");
    let again = c.run_for(&who, "record_start", &json!({"name": "Again"}));
    assert_eq!(again.unwrap()["recording"], "Again (2)");
    c.record_stop().unwrap();
    // One under way, as the state has it.
    c.shared.render.inner.lock_ok().running = Some(json!({"id": 0}));
    let e = c.record_start(Some(vec![1]), Some("Again")).unwrap_err();
    assert_eq!(e, NO_RECORDING);
    c.shared.render.inner.lock_ok().running = None;
    let made = c.run_for(&who, "render", &ask).unwrap();
    assert!(made["id"].is_u64(), "{made}");
    let last = ended(&c, &made);
    assert_eq!(last["ok"], true, "{last}");
    idn_common::testing::wait_for("the export's end", Duration::from_secs(5), || {
        !c.shared.render.pending()
    });
    c.record_start(Some(vec![1]), Some("Again")).unwrap();
    c.record_stop().unwrap();
}

/// A cancel given as an export begins stops it, and is not forgotten. While it runs, and
/// while one waits, its recording is not renamed or deleted, with why; after it, it is.
#[test]
fn an_export_begun_is_cancelled_and_keeps_its_recording() {
    let root = TempDir::new("mixer-offline-cancel");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let (second, _) = recording(root.path(), "Second", 48_000);
    let c = offline(root.path(), &dir, None);
    // (The export waits for the change under way, taken up but not begun.)
    let turn = c.shared.editing.alone();
    let ask = json!({"recording": "Second", "what": "main", "name": "Early"});
    let id = c.render(&ask).unwrap();
    idn_common::testing::wait_for("taken up", Duration::from_secs(20), || {
        c.render_state()["running"]["id"] == id["id"]
    });
    let waiting = c.render(&json!({"what": "main", "name": "Late"})).unwrap();
    for e in [
        c.recording_delete("Second").unwrap_err(),
        c.recording_rename("Second", "Third").unwrap_err(),
    ] {
        assert!(e.contains("\"Early\"") && e.contains("runs"), "{e}");
    }
    let e = c.shared.render.not_wanted(&dir).unwrap_err();
    assert!(e.contains("\"Late\"") && e.contains("waits"), "{e}");
    c.render_cancel(waiting["id"].as_u64()).unwrap();
    assert!(c.shared.render.not_wanted(&dir).is_ok());
    // (Given up, and said so for as long as it hasn't ended.)
    assert_eq!(c.render_state()["running"]["cancelling"], false);
    c.render_cancel(None).unwrap();
    assert_eq!(c.render_state()["running"]["cancelling"], true);
    drop(turn);
    let last = ended(&c, &id);
    assert_eq!(last["cancelled"], true, "{last}");
    c.recording_delete("Second").unwrap();
    assert!(!second.exists());
    let e = c.render(&ask).unwrap_err();
    assert!(e.contains("no recording"), "{e}");
}

/// The exports under way and waiting are kept in the state folder while there are any;
/// those a crash cut short are told at the next start, each with its reason, what one had
/// written left where it is and named, their ids not given again.
#[test]
fn an_export_cut_short_by_a_crash_is_told() {
    let root = TempDir::new("mixer-offline-crash");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let kept = root.path().join("state").join(KEPT);
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&kept).ok()?).ok();
    {
        let c = offline(root.path(), &dir, None);
        assert!(!kept.exists());
        // (The export waits for the change under way.)
        let turn = c.shared.editing.alone();
        let id = c.render(&json!({"what": "main"})).unwrap();
        idn_common::testing::wait_for("noted", Duration::from_secs(20), || {
            read().is_some_and(|v| v["running"]["id"] == id["id"])
        });
        drop(turn);
        assert_eq!(ended(&c, &id)["ok"], true);
        idn_common::testing::wait_for("no more", Duration::from_secs(20), || !kept.exists());
    }
    let half = root.path().join("exports").join("Half");
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join("main.wav"), b"half").unwrap();
    let job = |id: u64| json!({"id": id, "recording": "Sunday", "what": ["main"]});
    let mut running = job(4);
    running["folder"] = json!(half.to_string_lossy());
    let left = json!({"running": running, "queued": [job(5)]});
    std::fs::write(&kept, left.to_string()).unwrap();
    let c = offline(root.path(), &dir, None);
    let last = c.render_state()["last"].clone();
    assert_eq!(
        (&last["id"], &last["ok"], &last["interrupted"]),
        (&json!(4), &json!(false), &json!(true))
    );
    assert_eq!(
        (&last["error"], &last["folder"]),
        (&json!(LEFT), &json!(half.to_string_lossy()))
    );
    assert!(half.join("main.wav").is_file(), "left as it is");
    let mut told: Vec<(u64, String)> = c
        .shared
        .events
        .newest(100)
        .into_iter()
        .filter(|e| e["event"] == "render_failed")
        .map(|e| {
            (
                e["id"].as_u64().unwrap(),
                e["error"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    told.sort();
    assert_eq!(told, [(4, LEFT.to_owned()), (5, LEFT_WAITING.to_owned())]);
    assert!(!kept.exists(), "told once");
    assert_eq!(c.render(&json!({"what": "main"})).unwrap()["id"], 6);
}

/// A stand-in for the plugin host that leaves something out: a chain of one block, or its
/// whole answer; or answers one block late.
struct Fails {
    host: Later,
    at: u64,
    how: Fail,
    /// When that block was first asked for.
    asked: Mutex<Option<Instant>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Fail {
    /// Chain 1 left out of the block.
    Chain,
    /// No answer to the block.
    Block,
    /// The answer comes this much later.
    Late(Duration),
}

impl crate::desk::Inserts for Fails {
    fn submit(&self, seq: u64, chains: &[ChainAudio]) {
        self.host.submit(seq, chains);
    }

    fn take(&self, seq: u64, wait: Duration) -> Option<Vec<ChainAudio>> {
        if self.at != seq {
            return self.host.take(seq, wait);
        }
        match self.how {
            Fail::Chain => {
                let mut all = self.host.take(seq, wait)?;
                all.retain(|c| c.chain != crate::desk::channel_chain(1));
                Some(all)
            }
            Fail::Block => None,
            Fail::Late(by) => {
                let since = *self.asked.lock_ok().get_or_insert_with(Instant::now);
                let left = by.saturating_sub(since.elapsed());
                std::thread::sleep(left.min(wait));
                (left <= wait).then(|| self.host.take(seq, wait)).flatten()
            }
        }
    }
}

/// An export with a stretch without its plugins is never told as done: a chain or a whole
/// block the plugin host doesn't answer ends it as failed, with the reason, its folder
/// gone; one it is only late with is waited for.
#[test]
fn an_export_without_its_plugins_fails() {
    let root = TempDir::new("mixer-offline-plugins-out");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let c = offline(root.path(), &dir, None);
    let chains = std::collections::BTreeMap::from([(crate::desk::channel_chain(1), LATER)]);
    let export = |how: Fail| {
        // (Some blocks into the pass: the first is the live desk's last.)
        let mut d = c.shared.desk.lock_ok();
        let at = d.next_block() + 200;
        let host = Fails {
            host: Later::default(),
            at,
            how,
            asked: Mutex::default(),
        };
        let old = d.set_plugins(Some(Arc::new(host)), chains.clone());
        // (The clock doesn't run on to that block before the pass has the desk.)
        c.shared.render.hold.store(true, Ordering::Release);
        drop(d);
        drop(old);
        ended(&c, &c.render(&json!({"what": "main"})).unwrap())
    };
    let last = export(Fail::Chain);
    let why = last["error"].as_str().unwrap_or_default();
    assert_eq!(last["ok"], false, "{last}");
    assert!(
        why.starts_with("channel 2: a plugin didn't answer"),
        "{why}"
    );
    let last = export(Fail::Block);
    let why = last["error"].as_str().unwrap_or_default();
    assert_eq!(last["ok"], false, "{last}");
    assert!(why.contains("didn't answer"), "{why}");
    let left = std::fs::read_dir(c.exports_dir()).map_or(0, |d| d.count());
    assert_eq!(left, 0, "nothing of a failed export is left");
    let last = export(Fail::Late(Duration::from_millis(300)));
    assert_eq!(last["ok"], true, "{last}");
}
