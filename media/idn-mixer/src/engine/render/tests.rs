use super::*;
use crate::engine::{ConsoleConfig, OfflineConfig};
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;

fn sine(freq: f32, amp: f32, n: usize, rate: u32) -> Vec<f32> {
    (0..n)
        .map(|k| amp * (std::f32::consts::TAU * freq * k as f32 / rate as f32).sin())
        .collect()
}

/// A recording of two tracks (inputs 1 and 2) with two markers, in `root`: its folder
/// and the tracks' samples.
fn recording(root: &Path, name: &str, rate: u32) -> (PathBuf, [Vec<f32>; 2]) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let n = 3 * rate as usize;
    let tracks = [sine(440.0, 0.25, n, rate), sine(880.0, 0.1, n, rate)];
    for (file, t) in ["01 Pastor.wav", "02 Keys.wav"].iter().zip(&tracks) {
        let mut w = WavWriter::create(&dir.join(file), Pcm::F32, 1, rate).unwrap();
        w.write(t).unwrap();
        w.sync().unwrap();
    }
    let session = json!({"rate": rate, "started": "2026-01-01 10:00:00", "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    let markers = json!({"rate": rate, "next_id": 3, "markers": [
        {"id": 1, "at_samples": rate, "at_s": 1.0, "name": "Song"},
        {"id": 2, "at_samples": 2 * rate, "at_s": 2.0, "name": "Talk"},
    ]});
    std::fs::write(dir.join("markers.json"), markers.to_string()).unwrap();
    (dir, tracks)
}

fn offline(root: &TempDir, recording: &Path) -> Console {
    Console::start_offline(OfflineConfig {
        recording: recording.to_owned(),
        state_dir: Some(root.path().join("state")),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap()
}

/// The export `id`'s end, waited for.
fn ended(c: &Console, id: &Value) -> Value {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let s = c.render_state();
        if s["last"]["id"] == id["id"] {
            return s["last"].clone();
        }
        assert!(Instant::now() < end, "the export did not end: {s}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_wav(p: &Path) -> (u32, Vec<Vec<f32>>) {
    let mut w = crate::record::WavIn::open(p).unwrap();
    let mut out = vec![Vec::new(); usize::from(w.channels)];
    let n = w.frames as usize;
    assert_eq!(w.read(n, &mut out).unwrap(), n, "{}", p.display());
    (w.rate, out)
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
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
    let c = offline(&root, &dir);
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
    let c = offline(&root, &dir);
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
    if idn_common::paths::find_program("ffmpeg", true).is_none() {
        return;
    }
    let root = TempDir::new("mixer-offline-lufs-coded");
    let (dir, _) = recording(root.path(), "Evening", 48_000);
    let c = offline(&root, &dir);
    for format in ["flac", "mp3", "opus"] {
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

/// What can't be exported is refused when asked, with the reason; a live desk makes no
/// exports.
#[test]
fn exports_refused() {
    let root = TempDir::new("mixer-offline-refused");
    let (dir, _) = recording(root.path(), "Morning", 48_000);
    let c = offline(&root, &dir);
    for (ask, word) in [
        (json!({"recording": "Nowhere"}), "Nowhere"),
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
    let c = offline(&root, &dir);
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

/// An offline desk's own output listens on this machine only: its port answers on the
/// loopback address and is closed on the machine's network address.
#[test]
fn an_offline_desk_opens_no_port_to_the_network() {
    use std::net::{SocketAddr, TcpStream, UdpSocket};
    let root = TempDir::new("offline-port");
    let (dir, _) = recording(root.path(), "Sunday", 48_000);
    let c = offline(&root, &dir);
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
    let c = offline(&root, &dir);
    let last = ended(&c, &c.render(&json!({"what": "main"})).unwrap());
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["store"], "local");
}
