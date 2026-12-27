use super::*;
use crate::server::read_document;
use serde_json::json;

fn tmp(n: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("settings-{n}"))
}

#[test]
fn a_form_becomes_a_file_the_node_reads() {
    let d = tmp("form");
    let form = json!({
        "name": "Plant 1 batch",
        "outbox": {"max_mb": 512},
        "mqtt": {"enabled": null, "listen": "", "up": []},
        "health": {"processes": ["batching.exe"], "services": [], "every_s": 60},
        "modbus": [{"name": "plc", "address": "192.168.1.50:502", "unit": 1, "points": [
            {"name": "silo/3/level", "address": 100, "scale": 0.1, "type": "u16"}]}],
        "sql": {"zone": "America/New_York",
            "connection": [{"name": "batch", "driver": "SQL Server", "as": "user", "password": ""}],
            "query": [{"name": "silos", "connection": "batch", "kind": "snapshot",
                "type": "scada.silos", "sql": "SELECT a FROM t", "every_s": 30}]}
    });
    let text = write(&d, "node", &form, None).unwrap();
    assert!(
        !text.contains("mqtt"),
        "an empty table is left out:\n{text}"
    );
    let l = crate::link::modules::load(&d);
    assert!(l.warnings.is_empty(), "{:?}", l.warnings);
    let s = l.settings;
    assert_eq!(s.name.as_deref(), Some("Plant 1 batch"));
    assert_eq!(s.outbox.unwrap().max_mb, Some(512));
    assert_eq!(s.modbus[0].points[0].scale, Some(0.1));
    let q = s.sql.unwrap();
    assert_eq!(q.query[0].every_s, Some(30));
    assert!(q.connection[0].password.is_none());
    // And back as the form saw it.
    let v = list(&d).into_iter().find(|f| f.name == "node").unwrap();
    assert_eq!(v.json["modbus"][0]["points"][0]["address"], 100);
    // A bad name, a bad file.
    assert!(write(&d, "../x", &form, None).is_err());
    assert!(write(&d, "m", &json!({"modbus": [{"name": "x"}]}), None).is_err());
    assert!(file_path(&d, "m").map(|p| !p.exists()).unwrap());
}

#[test]
fn a_module_file_turns_on_and_off() {
    let d = tmp("switch");
    write_text(
            &d,
            "plc",
            "# the plant's PLC\n[[modbus]]\nname = \"plc\"\naddress = \"127.0.0.1:502\"\n[health]\nprocesses = [\"a.exe\"]\n",
            None,
        )
        .unwrap();
    let s = crate::link::modules::load(&d).settings;
    assert!(
        !s.modbus[0].enabled && !s.health.unwrap().enabled,
        "off by default"
    );
    assert_eq!(set_enabled(&d, "plc", true).unwrap(), 2);
    let s = crate::link::modules::load(&d).settings;
    assert!(s.modbus[0].enabled && s.health.unwrap().enabled);
    set_enabled(&d, "plc", false).unwrap();
    assert!(!crate::link::modules::load(&d).settings.modbus[0].enabled);
    // A file that isn't settings is refused; one with no module to switch too.
    assert!(write_text(&d, "bad", "[[modbus]]\nname = 1", None).is_err());
    write_text(&d, "named", "name = \"x\"", None).unwrap();
    assert!(set_enabled(&d, "named", true).is_err());
    assert!(set_enabled(&d, "missing", true).is_err());
}

#[test]
fn a_backup_restores_and_names_the_missing_secrets() {
    let d = tmp("backup");
    write(&d, "node", &json!({"name": "a"}), None).unwrap();
    write(
        &d,
        "sql",
        &json!({"sql": {"connection": [{"name": "b", "as": "account", "login": "r",
                "password": "${secret:batch}"}]}}),
        None,
    )
    .unwrap();
    set_secret(&d, "batch", Some("pw")).unwrap();
    let b = backup(&d);
    assert!(
        !b.to_string().contains("\"pw\""),
        "no secret values in a backup"
    );
    assert_eq!(b["secrets_needed"], json!(["batch"]));
    let e = tmp("restore");
    write(&e, "old", &json!({"name": "x"}), None).unwrap();
    let missing = restore(&e, &b, true, None).unwrap();
    assert_eq!(missing, ["batch"]);
    let names: Vec<String> = list(&e).into_iter().map(|f| f.name).collect();
    assert_eq!(names, ["node", "sql"], "replace removed the old file");
    // A wrong file in a backup writes nothing.
    let bad =
        json!({"idn_settings": 1, "files": {"node": "name = \"z\"", "m": "[[modbus]]\nname = 1"}});
    assert!(restore(&e, &bad, false, None).is_err());
    assert_eq!(
        crate::link::modules::load(&e).settings.name.as_deref(),
        Some("a")
    );
    // Secrets: names only, removable.
    assert_eq!(secret_names(&d), ["batch"]);
    set_secret(&d, "batch", None).unwrap();
    assert!(secret_names(&d).is_empty());
    assert!(set_secret(&d, "a b", Some("x")).is_err());
}

/// A damaged secrets file is set aside and said, not read as none and then saved
/// over by the next secret set (it lost every other secret).
#[test]
fn a_damaged_secrets_file_is_kept() {
    let d = tmp("secrets");
    std::fs::write(d.join("secrets.toml"), "batch = \"pw\"\nnot toml [").unwrap();
    assert!(set_secret(&d, "other", Some("x")).is_err());
    let aside: Vec<_> = std::fs::read_dir(&*d)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("secrets.toml.bad-")
        })
        .collect();
    assert_eq!(aside.len(), 1);
    assert!(
        std::fs::read_to_string(aside[0].path())
            .unwrap()
            .contains("pw")
    );
    // Then a fresh file.
    set_secret(&d, "other", Some("x")).unwrap();
    assert_eq!(secret_names(&d), ["other"]);
    // The copy is the service's alone, as the file was.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            d.join("secrets.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        std::fs::write(d.join("secrets.toml"), "broken [").unwrap();
        assert!(secret_names(&d).is_empty());
        let copies = idn_common::fsutil::set_aside_copies(&d.join("secrets.toml"));
        assert_eq!(copies.len(), 2);
        let mode = std::fs::metadata(copies.last().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        set_secret(&d, "other", Some("x")).unwrap();
    }
    // A secret removed: the copies that may hold it go too.
    set_secret(&d, "other", None).unwrap();
    assert!(idn_common::fsutil::set_aside_copies(&d.join("secrets.toml")).is_empty());
}

/// Names with a dot (`sql.password`, as the docs say) are taken and found again by
/// `${secret:…}`; a leading dot, `..` and other characters are not.
#[test]
fn secret_names_may_have_dots() {
    let d = tmp("secret-dots");
    set_secret(&d, "sql.password", Some("pw")).unwrap();
    assert_eq!(secret_names(&d), ["sql.password"]);
    let s = read_secrets(&d).unwrap();
    assert_eq!(
        crate::link::poll::with_secrets("PWD=${secret:sql.password};", &s).unwrap(),
        "PWD=pw;"
    );
    assert_eq!(secret_refs("x ${secret:sql.password} y"), ["sql.password"]);
    for bad in [".x", "a..b", "a/b", "a b", "", "a\\b"] {
        assert!(!valid_secret_name(bad), "{bad:?}");
        assert!(set_secret(&d, bad, Some("x")).is_err(), "{bad:?}");
    }
    assert!(valid_secret_name("a.b-c_d.e1"));
}

/// Secrets set at once from many threads: none lost (each call reads, changes and
/// writes the whole file).
#[test]
fn secrets_set_at_once_are_all_kept() {
    let d = tmp("secret-race");
    let dir = d.to_path_buf();
    let threads: Vec<_> = (0..16)
        .map(|i| {
            let dir = dir.clone();
            std::thread::spawn(move || {
                set_secret(&dir, &format!("s{i}"), Some("v")).unwrap();
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(secret_names(&d).len(), 16);
}

/// A module file written while its modules are switched on and off: what was written is
/// never put back to what the switch had read before.
#[test]
fn a_file_written_while_it_is_switched_keeps_what_was_written() {
    let d = tmp("switch-race");
    let written = |n: usize| json!({"health": {"processes": [format!("p{n}")]}});
    write(&d, "room", &written(0), None).unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut on = false;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                set_enabled(&d, "room", on).unwrap();
                on = !on;
            }
        });
        let lost = (1..200).find(|n| {
            write(&d, "room", &written(*n), None).unwrap();
            let text = std::fs::read_to_string(file_path(&d, "room").unwrap()).unwrap();
            !text.contains(&format!("\"p{n}\""))
        });
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(lost, None);
    });
}

/// A module file may hold a password: readable by the Node's account only, however it was
/// written.
#[cfg(unix)]
#[test]
fn a_module_file_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tmp("private");
    let mode = || {
        let m = std::fs::metadata(file_path(&d, "room").unwrap()).unwrap();
        m.permissions().mode() & 0o777
    };
    write(&d, "room", &json!({"health": {"processes": ["a"]}}), None).unwrap();
    assert_eq!(mode(), 0o600);
    write_text(&d, "room", "[health]\nprocesses = [\"b\"]\n", None).unwrap();
    assert_eq!(mode(), 0o600);
    set_enabled(&d, "room", false).unwrap();
    assert_eq!(mode(), 0o600);
}

/// The settings document (§N.45): the Node's keys and the modules' in one `node.toml`;
/// each part written keeps the other, and keys nobody knows; its secrets never shown
/// nor backed up; a module file can't hold the Node's settings.
#[test]
fn the_settings_document_holds_both_parts() {
    let d = tmp("document");
    let psk = idn_common::text::base64([7u8; 32]);
    write_text(
        &d,
        "node",
        &format!(
            "name = \"BOOTH\"\npsk = \"{psk}\"\nkeep_awake = false\nfuture = 1\n\
                 [video]\nthreads = 4\n[health]\nprocesses = [\"a.exe\"]\n"
        ),
        None,
    )
    .unwrap();
    let path = d.join("node.toml");
    let doc = read_document(&path);
    assert_eq!(doc["video"]["threads"].as_integer(), Some(4));
    assert_eq!(doc["future"].as_integer(), Some(1));
    // The modules' part as JSON: the Node's keys not given stay as they are; a key
    // given as null is cleared (here: no Node to take it, so written as given).
    write(
        &d,
        "node",
        &json!({"health": {"processes": ["b.exe"]}, "interface": null}),
        None,
    )
    .unwrap();
    let doc = read_document(&path);
    assert_eq!(doc["health"]["processes"][0].as_str(), Some("b.exe"));
    assert_eq!(
        doc["keep_awake"].as_bool(),
        Some(false),
        "the Node's part kept"
    );
    assert_eq!(doc["psk"].as_str(), Some(psk.as_str()));
    assert!(
        doc.get("future").is_none(),
        "a whole write writes the rest as given"
    );
    // One Node table: the rest of the document kept.
    set_node(&d, &json!({"video": {"threads": 6}}), None).unwrap();
    let doc = read_document(&path);
    assert_eq!(doc["video"]["threads"].as_integer(), Some(6));
    assert_eq!(doc["health"]["processes"][0].as_str(), Some("b.exe"));
    assert!(set_node(&d, &json!({"health": {}}), None).is_err());
    assert!(set_node(&d, &json!({"video": {"threads": 0}}), None).is_err());
    // Modules on and off, and the modules' part removed: the Node's part stays.
    assert_eq!(set_enabled(&d, "node", true).unwrap(), 1);
    assert_eq!(
        read_document(&path)["video"]["threads"].as_integer(),
        Some(6)
    );
    assert!(remove(&d, "node").unwrap());
    let doc = read_document(&path);
    assert!(doc.get("health").is_none());
    assert_eq!(doc["name"].as_str(), Some("BOOTH"));
    // Never shown, never backed up.
    let v = list(&d).into_iter().find(|f| f.name == "node").unwrap();
    assert!(v.json.get("psk").is_none() && !v.toml.contains(&psk));
    assert_eq!(v.json["video"]["threads"], 6);
    let b = backup(&d);
    assert!(!b.to_string().contains(&psk));
    // A module file holds no Node setting but the name.
    assert!(write_text(&d, "m", "[video]\nthreads = 4\n", None).is_err());
    write_text(&d, "m", "name = \"x\"\n[health]\n", None).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "the document is the service's alone");
    }
}

/// A write's answer gives the settings document without its secrets.
#[test]
fn a_write_answers_without_the_secrets() {
    let d = tmp("answer");
    let psk = idn_common::text::base64([9u8; 32]);
    let text = write_text(
        &d,
        "node",
        &format!(
            "name = \"BOOTH\"\npsk = \"{psk}\"\nlan_password = \"$argon2id$v=19$lan\"\n\
                 panel_pin = \"$argon2id$v=19$pin\"\n[health]\nprocesses = [\"a.exe\"]\n"
        ),
        None,
    )
    .unwrap();
    let answers = [
        text,
        write(
            &d,
            "node",
            &json!({"health": {"processes": ["b.exe"]}}),
            None,
        )
        .unwrap(),
        set_node(&d, &json!({"keep_awake": false}), None).unwrap(),
    ];
    for a in answers {
        assert!(!a.contains(&psk) && !a.contains("$argon2"), "{a}");
        assert!(
            !a.contains("lan_password") && !a.contains("panel_pin"),
            "{a}"
        );
        assert!(a.contains("BOOTH"), "{a}");
    }
    // Kept in the file all the same.
    let doc = read_document(&d.join("node.toml"));
    assert_eq!(doc["psk"].as_str(), Some(psk.as_str()));
    assert_eq!(doc["panel_pin"].as_str(), Some("$argon2id$v=19$pin"));
}

/// A settings document that doesn't read: never given as text, its error says where
/// and not what (the parser's quotes the line, here the passphrase key's), nothing is
/// written over it (a write read it as empty and dropped the Node's keys), and a
/// backup leaves it out and says so.
#[test]
fn a_bad_settings_document_is_neither_shown_nor_written_over() {
    let d = tmp("bad-document");
    let psk = idn_common::text::base64([5u8; 32]);
    // (Stops at the passphrase key's line: its string isn't closed.)
    let bad = format!(
        "name = \"BOOTH\"\nkeep_awake = true\nlan_port = 29207\npsk = \"{psk}\n\
             [health]\nprocesses = []\n"
    );
    let path = d.join("node.toml");
    std::fs::write(&path, &bad).unwrap();
    let v = list(&d).into_iter().find(|f| f.name == "node").unwrap();
    assert!(v.toml.is_empty() && v.json.is_null());
    let why = v.error.unwrap();
    assert!(why.contains("(line ") && !why.contains(&psk), "{why}");
    let b = backup(&d);
    assert!(!b.to_string().contains(&psk), "{b}");
    assert!(b["files"].get("node").is_none());
    assert!(
        b["left_out"]["node"]
            .as_str()
            .unwrap()
            .contains("node.toml")
    );
    let refused = [
        write(
            &d,
            "node",
            &json!({"health": {"processes": ["b.exe"]}}),
            None,
        )
        .unwrap_err(),
        write_text(&d, "node", "[health]\nprocesses = []\n", None).unwrap_err(),
        set_node(&d, &json!({"keep_awake": false}), None).unwrap_err(),
        remove(&d, "node").unwrap_err(),
        set_enabled(&d, "node", true).unwrap_err(),
    ];
    for e in refused {
        let e = e.to_string();
        assert!(e.contains("fix the file") && !e.contains(&psk), "{e}");
    }
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        bad,
        "left as it was"
    );
    // The modules' warnings say where only, too.
    let l = crate::link::modules::load(&d);
    assert!(!l.warnings.is_empty());
    assert!(
        l.warnings.iter().all(|w| !w.contains(&psk)),
        "{:?}",
        l.warnings
    );
    // Module files are still written.
    write_text(&d, "m", "[health]\nprocesses = []\n", None).unwrap();
}

/// A module file that can't be read (a folder in its place), or isn't settings, is left out of
/// a backup with why, and a restore that replaces leaves it, and a settings document left out,
/// alone.
#[test]
fn what_a_backup_leaves_out_a_restore_leaves_alone() {
    let d = tmp("backup-left-out");
    write_text(&d, "good", "[health]\nprocesses = []\n", None).unwrap();
    let m = d.join("modules");
    std::fs::create_dir(m.join("folder.toml")).unwrap();
    std::fs::write(m.join("broken.toml"), "password = \"hunter2\nx = 1\n").unwrap();
    std::fs::write(m.join("wrong.toml"), "[[modbus]]\nname = 1\n").unwrap();
    std::fs::write(d.join("node.toml"), "name = \"BOOTH\n").unwrap();
    let b = backup(&d);
    assert!(!b.to_string().contains("hunter2"), "{b}");
    let names = |k: &str| {
        let o = b[k].as_object().unwrap();
        o.keys().cloned().collect::<Vec<_>>()
    };
    assert_eq!(names("files"), ["good"]);
    let mut left_out = names("left_out");
    left_out.sort();
    assert_eq!(left_out, ["broken", "folder", "node", "wrong"]);
    // On a machine where they are good, and one file the backup never saw.
    let e = tmp("restore-left-out");
    let text = "[health]\nprocesses = [\"a.exe\"]\n";
    for n in ["node", "broken", "wrong", "other"] {
        write_text(&e, n, text, None).unwrap();
    }
    restore(&e, &b, true, None).unwrap();
    let left: Vec<String> = list(&e).into_iter().map(|f| f.name).collect();
    assert_eq!(left, ["node", "broken", "good", "wrong"]);
    let node = std::fs::read_to_string(e.join("node.toml")).unwrap();
    assert!(node.contains("a.exe"), "{node}");
}

/// The endpoint that asks for no login isn't set to an address the network reaches, however
/// the setting comes; the one there stays.
#[test]
fn an_open_endpoint_for_the_network_is_refused() {
    let d = tmp("mqtt-loopback");
    let on = |at: &str| format!("[mqtt]\nenabled = true\nloopback = \"{at}\"\n");
    write_text(&d, "plant", &on("127.0.0.1:1885"), None).unwrap();
    for at in ["0.0.0.0:1883", "192.168.1.20:1883"] {
        let form = json!({"mqtt": {"enabled": true, "loopback": at}});
        let backup = json!({"idn_settings": 1, "files": {"plant": on(at)}});
        for e in [
            write_text(&d, "plant", &on(at), None).unwrap_err(),
            write_text(&d, "node", &on(at), None).unwrap_err(),
            write(&d, "plant", &form, None).unwrap_err(),
            restore(&d, &backup, false, None).unwrap_err(),
        ] {
            assert!(e.to_string().contains("[mqtt] loopback"), "{e}");
        }
    }
    let kept = crate::link::modules::load(&d).settings.mqtt.unwrap();
    assert_eq!(kept.loopback.as_deref(), Some("127.0.0.1:1885"));
}

/// A restore that replaces and can't write one of its files (a folder in its place) has
/// removed none of the machine's.
#[test]
fn a_restore_that_fails_removes_nothing() {
    let d = tmp("restore-fails");
    let text = "[health]\nprocesses = []\n";
    write_text(&d, "mine", text, None).unwrap();
    std::fs::create_dir(d.join("modules/new.toml")).unwrap();
    let b = json!({"idn_settings": 1, "files": {"new": text}});
    assert!(restore(&d, &b, true, None).is_err());
    assert!(d.join("modules/mine.toml").is_file());
}

/// A backup's Node part is the machine's own values (`own.toml`), not the settings in
/// effect: a value the active site pushed isn't taken as the machine's own.
#[test]
fn a_backup_takes_the_machines_own_values() {
    let d = tmp("backup-own");
    // In effect: keep_awake off and four threads, pushed by the site.
    std::fs::write(
        d.join("node.toml"),
        "name = \"BOOTH\"\nkeep_awake = false\nsite = \"site-1\"\nserver = \"10.0.0.5\"\n\
             [video]\nthreads = 4\n[health]\nprocesses = [\"a.exe\"]\n",
    )
    .unwrap();
    std::fs::write(d.join("own.toml"), "name = \"BOOTH\"\nkeep_awake = true\n").unwrap();
    let b = backup(&d);
    let t: toml::Table = toml::from_str(b["files"]["node"].as_str().unwrap()).unwrap();
    assert_eq!(
        t["keep_awake"].as_bool(),
        Some(true),
        "the machine's own value"
    );
    assert!(
        t.get("video").is_none(),
        "a pushed table isn't the machine's"
    );
    assert_eq!(t["name"].as_str(), Some("BOOTH"));
    assert_eq!(
        t["health"]["processes"][0].as_str(),
        Some("a.exe"),
        "the modules' part"
    );
    assert!(t.get("site").is_none() && t.get("server").is_none());
    assert!(b["left_out"].as_object().unwrap().is_empty());
    // An own.toml that doesn't read: the Node's part left out and said.
    std::fs::write(d.join("own.toml"), "keep_awake = [\n").unwrap();
    let b = backup(&d);
    assert!(b["files"].get("node").is_none());
    assert!(b["left_out"]["node"].as_str().unwrap().contains("own.toml"));
}

#[test]
fn what_needs_a_restart() {
    let a: crate::link::modules::Settings =
        toml::from_str("name = \"a\"\n[outbox]\nmax_mb = 10").unwrap();
    let mut b = a.clone();
    assert!(restart_needed(&a, &b, Some("a"), "HOST").is_empty());
    b.outbox = None;
    b.name = Some("b".into());
    assert_eq!(
        restart_needed(&a, &b, Some("a"), "HOST"),
        ["the machine's name", "the outbox's limit"]
    );
}

/// N12 (Beta36): the name is listed only when it differs from the one the Node runs
/// with, not whenever the file's `name` differs from the file at the start.
#[test]
fn the_name_needs_a_restart_only_when_it_differs_from_the_running_one() {
    let none: crate::link::modules::Settings = toml::from_str("").unwrap();
    let node2: crate::link::modules::Settings = toml::from_str("name = \"NODE2\"").unwrap();
    let other: crate::link::modules::Settings = toml::from_str("name = \"Desk\"").unwrap();
    // Running on the computer's name; the file now names it the same (a `module set
    // node`, `module on node`, the Node saving its document): nothing to restart for.
    assert!(restart_needed(&none, &node2, Some("NODE2"), "NODE2").is_empty());
    // Unchanged.
    assert!(restart_needed(&node2, &node2, Some("NODE2"), "NODE2").is_empty());
    assert!(restart_needed(&none, &none, Some("NODE2"), "NODE2").is_empty());
    // Set to the same with spaces round it: the same name.
    let spaced: crate::link::modules::Settings = toml::from_str("name = \" NODE2 \"").unwrap();
    assert!(restart_needed(&none, &spaced, Some("NODE2"), "NODE2").is_empty());
    // Really another.
    assert_eq!(
        restart_needed(&node2, &other, Some("NODE2"), "NODE2"),
        ["the machine's name"]
    );
    // Changed and changed back.
    assert!(restart_needed(&other, &node2, Some("NODE2"), "NODE2").is_empty());
    // Taken out while running on a set name: the computer's at the next start.
    assert_eq!(
        restart_needed(&other, &none, Some("Desk"), "NODE2"),
        ["the machine's name"]
    );
    assert!(restart_needed(&node2, &none, Some("NODE2"), "NODE2").is_empty());
    // A Node holds the name: never (a site's name for the machine, left with that site,
    // was said to need a restart).
    assert!(restart_needed(&other, &none, None, "NODE2").is_empty());
    assert!(restart_needed(&none, &other, None, "NODE2").is_empty());
}

/// Every file under `d` with what it holds, by path.
fn everything(d: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut all = std::collections::BTreeMap::new();
    let mut dirs = vec![d.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else {
                let b = std::fs::read(&p).unwrap();
                all.insert(p, b);
            }
        }
    }
    all
}

/// A Node that refuses every settings change: a machine its site locked.
struct Locked(crate::link::sites::Standalone);

impl SiteStore for Locked {
    fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
        self.0.key()
    }
    fn active(&self) -> Option<crate::link::sites::LinkSite> {
        self.0.active()
    }
    fn join(&self, j: &crate::link::sites::Joined) -> io::Result<String> {
        self.0.join(j)
    }
    fn keep_crl(&self, slot: &str, der: &[u8]) {
        self.0.keep_crl(slot, der)
    }
    fn revoked(&self, site: &crate::link::sites::LinkSite) {
        self.0.revoked(site)
    }
    fn leave(&self) -> io::Result<()> {
        self.0.leave()
    }
    fn set_node_settings(&self, _part: &toml::Table) -> io::Result<bool> {
        Err(io::Error::other("locked by its site"))
    }
}

/// A restore that is refused writes nothing, the good files in it neither: for a file name
/// that leads out of the folder, for a document that isn't such a backup, for a file that
/// isn't settings, and for the Node's refusal of its own part.
#[test]
fn a_restore_refused_leaves_every_file_as_it_was() {
    let outer = tmp("restore-refused");
    let d = outer.join("node");
    std::fs::create_dir(&d).unwrap();
    let text = "[health]\nprocesses = [\"a.exe\"]\n";
    write_text(&d, "mine", text, None).unwrap();
    write_text(&d, "node", "keep_awake = true\n", None).unwrap();
    let key = tmp("restore-refused-key");
    let locked = Locked(crate::link::sites::Standalone::open(&key).unwrap());
    let before = everything(&outer);
    let new = "[health]\nprocesses = [\"b.exe\"]\n";
    let long = "x".repeat(65);
    let mut refused = Vec::new();
    for name in ["../node", "../../x", "a/b", "/etc/x", "", ".", "a.b", &long] {
        refused.push(json!({"idn_settings": 1, "files": {"good": new, "mine": new, name: new}}));
    }
    for version in [json!(2), json!("1"), json!(null)] {
        refused.push(json!({"idn_settings": version, "files": {"good": new}}));
    }
    refused.push(json!({"files": {"good": new}}));
    refused.push(json!({"idn_settings": 1}));
    refused.push(json!({"idn_settings": 1, "files": {"good": new, "z": "x = ["}}));
    for b in &refused {
        for replace in [false, true] {
            assert!(restore(&d, b, replace, None).is_err(), "{b}");
            assert!(everything(&outer) == before, "written for {b}");
        }
    }
    // The Node's own part refused: the modules' files aren't written either.
    let b = json!({"idn_settings": 1, "files": {"good": new, "node": "keep_awake = false\n"}});
    let e = restore(&d, &b, true, Some(&locked)).unwrap_err();
    assert!(e.to_string().contains("locked by its site"), "{e}");
    assert!(everything(&outer) == before, "written though refused");
    // (The same without that refusal is taken.)
    restore(&d, &b, true, None).unwrap();
    assert!(d.join("modules/good.toml").is_file() && !d.join("modules/mine.toml").exists());
}
