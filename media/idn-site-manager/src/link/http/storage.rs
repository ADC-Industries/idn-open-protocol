//! The storage locations of a Site Manager an application embeds or runs beside it (one that
//! hands its inbox to the event stream): the places Voice's recordings can go
//! ([`idn_storage`]). A Site Manager with the LAN API has the `storage.…` commands there
//! instead, for its machines too.
//!
//! `GET /api/storage`; `POST /api/storage`; `PUT`, `DELETE /api/storage/{id}`;
//! `POST /api/storage/{id}/test`. Sign-ins are write-only: no answer, error or audit line
//! holds one.
//!
//! An admin here may be a tenant's, not this machine's. A location made or changed by a call
//! is a folder only inside the folders the host names, and a raw rclone remote only where the
//! host lets it be ([`Allowed`]); the program the endpoint is in, calling for itself
//! ([`HostCall`]), is not held to that.

use super::*;
use crate::link::server::sidecar::blocking;
use idn_common::code::Code;
use idn_storage::{Allowed, Location, SITE_MANAGER, State as Works, Storage};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// What a caller's locations may be: the host's settings, or anything for the host itself.
struct By {
    host: bool,
    folders: Vec<PathBuf>,
    raw_rclone: bool,
}

impl By {
    fn of(app: &App, c: &Caller) -> By {
        let (folders, raw_rclone) = app.sm.storage_allowed();
        By {
            host: c.host,
            folders: folders.to_vec(),
            raw_rclone,
        }
    }

    fn allowed(&self) -> Allowed<'_> {
        if self.host {
            return Allowed::ANY;
        }
        Allowed {
            raw_rclone: self.raw_rclone,
            folders: Some(&self.folders),
            settings: Some(["storage_folders", "storage_raw_rclone"]),
        }
    }
}

/// The locations kept in `sm`'s folder: their outages told as its journal's events, a change
/// of the list sent to its store.
pub(super) fn of(sm: &SiteManager) -> Arc<Storage> {
    let storage = Storage::at(sm.data_dir());
    let w = sm.downgrade();
    storage.set_sink(move |e| {
        if let Some(sm) = w.upgrade() {
            sm.site_journal()
                .emit(e.name, e.level, &e.text, e.fields.clone());
        }
    });
    let dir = sm.data_dir().to_owned();
    storage
        .locations()
        .on_change(move || crate::files::changed(&dir));
    storage
}

/// `call` made with the locations where waiting is allowed.
async fn with(
    app: &App,
    call: impl FnOnce(&Arc<Storage>) -> io::Result<Value> + Send + 'static,
) -> io::Result<Value> {
    let storage = app.storage.clone().ok_or_else(|| {
        Code::Unsupported.io_as(io::ErrorKind::Other, "no storage locations here")
    })?;
    blocking(&app.sm, move |_| call(&storage)).await
}

/// [`with`], a change by `c` (`needs` or above), audited as `what` (its `action`, and what it was told
/// to do all the same) of the location `id`, with who still used it; a failure too.
async fn change(
    app: &App,
    c: &Caller,
    needs: Role,
    mut what: Value,
    id: String,
    call: impl FnOnce(&Arc<Storage>) -> io::Result<Value> + Send + 'static,
) -> Response {
    if let Err(e) = c.need(app, needs) {
        return e;
    }
    let r = with(app, call).await;
    let id = r
        .as_ref()
        .ok()
        .and_then(|v| v["id"].as_str())
        .map_or(id, str::to_owned);
    what["id"] = json!(id);
    if let Some(used_by) = r.as_ref().ok().and_then(|v| v.get("used_by")) {
        what["used_by"] = used_by.clone();
    }
    app.sm.audit_result(
        &c.name,
        "",
        "storage_location",
        what,
        r.as_ref().err().map(ToString::to_string).as_deref(),
    );
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

/// `GET /api/storage`: `{locations: [{id, name, remote, scope, limit, health, …}], live,
/// worst}`.
pub(super) async fn list(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "storage.locations")) {
        return e;
    }
    match with(&app, |s| Ok(s.list_json())).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

/// `POST /api/storage {name, remote, limit?, id?}` (admins) → `{ok, id, location}`. `id`:
/// only for a location entered again whose id the settings still name.
pub(super) async fn add(State(app): State<App>, c: Caller, Json(v): Json<Value>) -> Response {
    let by = By::of(&app, &c);
    change(
        &app,
        &c,
        link_needs("POST", "storage.location_add"),
        json!({"action": "add"}),
        String::new(),
        move |s| {
            let l =
                Location::from_call(&v, SITE_MANAGER).map_err(idn_common::err::invalid_input)?;
            for_this_machine(&l)?;
            l.remote.allowed(&by.allowed())?;
            let answer = json!({"ok": true, "id": l.id, "location": l.public_json()});
            s.locations().add(l)?;
            Ok(answer)
        },
    )
    .await
}

/// `PUT /api/storage/{id} {name?, remote?, limit?, moved?}` (admins) → `{ok, id, location}`:
/// the fields given ([`Location::changed`]). While something uses it, another place only
/// with `moved` (the files are there already, or may be left behind).
pub(super) async fn put(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Response {
    let of = id.clone();
    let by = By::of(&app, &c);
    let needs = link_needs("PUT", "storage.location_change");
    change(&app, &c, needs, json!({"action": "change"}), id, move |s| {
        if !v["scope"].is_null() || !v["machine"].is_null() {
            return Err(idn_common::err::invalid_input(
                "scope and machine: a location here is this machine's",
            ));
        }
        let l = s.change(&of, &v, &by.allowed(), &[])?;
        Ok(json!({"ok": true, "id": l.id, "location": l.public_json()}))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct RemoveQuery {
    #[serde(default)]
    force: bool,
}

/// `DELETE /api/storage/{id}?force=` (admins) → `{ok, used_by?}`: refused while something uses
/// it, saying what. `force=true`: removed all the same, `used_by` who still names it; only a
/// transfer under way refuses it then ([`Storage::remove_in_use`]). Nothing in the place itself
/// is touched.
pub(super) async fn remove(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Query(q): Query<RemoveQuery>,
) -> Response {
    let of = id.clone();
    let what = json!({"action": "remove", "force": q.force});
    let needs = link_needs("DELETE", "storage.location_remove");
    change(&app, &c, needs, what, id, move |s| {
        if q.force {
            let used_by = s.remove_in_use(&of)?;
            return Ok(json!({"ok": true, "used_by": used_by}));
        }
        s.remove(&of, &[])
            .map_err(|e| match idn_storage::code_of(&e) {
                Code::InUse => Code::InUse.io_as(
                    e.kind(),
                    format_args!("{e} (force=true: removed all the same)"),
                ),
                _ => e,
            })?;
        Ok(json!({"ok": true}))
    })
    .await
}

/// `POST /api/storage/{id}/test` (admins) → `{ok, health}`: a small file written, read back
/// and removed. Waits for the end, a minute or so at most.
pub(super) async fn test(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Response {
    let of = id.clone();
    let needs = link_needs("POST", "storage.location_test");
    change(&app, &c, needs, json!({"action": "test"}), id, move |s| {
        let h = s.test(&of)?;
        Ok(json!({"ok": h.state == Works::Ok, "health": h.to_json()}))
    })
    .await
}

fn for_this_machine(l: &Location) -> io::Result<()> {
    match l.is_for(SITE_MANAGER) {
        true => Ok(()),
        false => Err(idn_common::err::invalid_input(
            "machine: a location here is this machine's (left out)",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::server::{Config, SidecarOptions};
    use idn_common::testing::TempDir;
    use idn_rclone::Remote;
    use std::path::Path as FilePath;

    fn folder(path: &FilePath) -> Remote {
        Remote::Folder {
            path: path.display().to_string(),
            mount: None,
            create: true,
        }
    }

    /// A caller's folder lies inside the host's whatever `..` and links are in its path.
    #[test]
    fn a_folder_ends_inside_the_hosts_folders() {
        let d = TempDir::new("endpoint-storage-folders");
        let (mine, other) = (d.join("mine"), d.join("other"));
        std::fs::create_dir_all(mine.join("sub")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let mut a = By {
            host: false,
            folders: vec![mine.clone()],
            raw_rclone: false,
        };
        let check = |a: &By, r: &Remote| r.allowed(&a.allowed());
        let ok = |a: &By, p: &FilePath| check(a, &folder(p)).is_ok();
        for p in ["", "sub", "sub/../sub", "new", "new/deeper"] {
            assert!(ok(&a, &mine.join(p)), "{p}");
        }
        for p in ["..", "../other", "sub/../../other", "new/../../other"] {
            assert!(!ok(&a, &mine.join(p)), "{p}");
        }
        assert!(!ok(&a, &other) && !ok(&a, FilePath::new("mine/sub")));
        // (A name that only begins the same.)
        assert!(!ok(&a, &d.join("mine2")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&other, mine.join("out")).unwrap();
            symlink(d.join("later"), mine.join("nowhere")).unwrap();
            for p in ["out", "out/new", "nowhere", "nowhere/new"] {
                assert!(!ok(&a, &mine.join(p)), "{p}");
            }
        }
        let e = check(&a, &folder(&other)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("storage_folders"), "{e}");
        let raw = Remote::Rclone {
            fs: "nas:media".into(),
        };
        let store = |ca: &str| {
            Remote::from_json(&json!({"kind": "s3", "endpoint": "https://s3.lan",
                "access_key": "AKIDEXAMPLE1234", "secret_key": "s", "bucket": "b", "ca": ca}))
            .unwrap()
        };
        assert!(check(&a, &raw).is_err() && check(&a, &store("/etc/passwd")).is_err());
        assert!(check(&a, &store("")).is_ok());
        // None named: no folder at all.
        a.folders.clear();
        assert!(!ok(&a, &mine));
        a.raw_rclone = true;
        assert!(check(&a, &raw).is_ok());
        a.host = true;
        assert!(ok(&a, &other));
    }

    /// Over HTTP an admin's locations keep to what the host allows; the program itself, in
    /// process, sets any.
    #[test]
    fn a_callers_location_keeps_to_the_hosts_folders() {
        const KEY: &str = "test-key";
        let d = TempDir::new("endpoint-storage-api");
        let (mine, other) = (d.join("mine"), d.join("other"));
        for f in [&mine, &other] {
            std::fs::create_dir_all(f).unwrap();
        }
        // A location of an earlier run, whose list can't be read as the endpoint starts.
        let old = json!({"id": "loc-old", "name": "Old",
            "remote": {"kind": "folder", "path": mine.join("old")}});
        let old = Location::from_call(&old, SITE_MANAGER).unwrap();
        let site = d.join("site");
        idn_storage::Locations::load(&site).add(old).unwrap();
        let list = site.join(idn_storage::locations::FILE);
        std::fs::rename(&list, d.join("away")).unwrap();
        std::fs::create_dir(&list).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sm = rt
            .block_on(SiteManager::start(Config {
                data_dir: d.join("site"),
                endpoint: Some(SidecarOptions::default()),
                storage_folders: vec![mine.clone()],
                ..Default::default()
            }))
            .unwrap();
        let (outside, inside, stops) = rt.block_on(async {
            let api = router_with(sm.clone(), KEY.into(), false);
            let mut ports = Vec::new();
            let mut stops = Vec::new();
            for r in [api.clone(), api.layer(axum::Extension(HostCall))] {
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                ports.push(l.local_addr().unwrap().port());
                stops.push(serve(l, r));
            }
            (ports[0], ports[1], stops)
        });
        let call = |port: u16, method: &str, path: &str, body: Value| -> (u16, String) {
            let (st, out) = idn_web::httpc::request(
                method,
                &format!("http://127.0.0.1:{port}/api/storage{path}"),
                &[
                    ("Authorization".into(), format!("Bearer {KEY}")),
                    ("Content-Type".into(), "application/json".into()),
                ],
                Some(body.to_string().as_bytes()),
                false,
                Duration::from_secs(10),
            )
            .unwrap();
            (st, String::from_utf8_lossy(&out).into_owned())
        };
        let disk = |id: &str, path: &FilePath| json!({"id": id, "name": id, "remote": {"kind": "folder", "path": path}});
        let raw = json!({"name": "Raw", "remote": {"kind": "rclone", "fs": "nas:media"}});
        // It can be read again: a change is held to the host's folders at once. (Until the
        // next look at the list none was known, and any place was taken.)
        std::fs::remove_dir(&list).unwrap();
        std::fs::rename(d.join("away"), &list).unwrap();
        for to in [json!({"path": "/etc"}), raw["remote"].clone()] {
            let (st, why) = call(outside, "PUT", "/loc-old", json!({"remote": to}));
            assert_eq!(st, 403, "{why}");
        }
        assert_eq!(call(outside, "POST", "", disk("loc-a", &other)).0, 403);
        assert_eq!(call(outside, "POST", "", raw.clone()).0, 403);
        assert_eq!(call(outside, "POST", "", disk("loc-a", &mine)).0, 200);
        let (st, why) = call(
            outside,
            "PUT",
            "/loc-a",
            json!({"remote": {"path": mine.join("../other")}}),
        );
        assert_eq!(st, 403, "{why}");
        let to_raw = json!({"remote": raw["remote"]});
        assert_eq!(call(outside, "PUT", "/loc-a", to_raw).0, 403);
        // The host's own: made, and renamed by an admin, not taken elsewhere.
        assert_eq!(call(inside, "POST", "", disk("loc-b", &other)).0, 200);
        assert_eq!(call(inside, "POST", "", raw).0, 200);
        assert_eq!(call(outside, "PUT", "/loc-b", json!({"name": "B"})).0, 200);
        let to = json!({"remote": {"path": other.join("x")}});
        assert_eq!(call(outside, "PUT", "/loc-b", to).0, 403);
        // In use: another place only when it is said that the files moved.
        let storage = Storage::at(sm.data_dir());
        storage.set_use("voice recordings", Some("loc-a"));
        let to = |moved: bool| json!({"remote": {"path": mine.join("x")}, "moved": moved});
        let (st, why) = call(outside, "PUT", "/loc-a", to(false));
        assert!(st == 400 && why.contains("voice recordings"), "{st} {why}");
        let not_said = json!({"remote": {"path": mine.join("x")}, "moved": "yes"});
        let (st, why) = call(outside, "PUT", "/loc-a", not_said);
        assert!(st == 400 && why.contains("true or false"), "{st} {why}");
        assert_eq!(call(outside, "PUT", "/loc-a", to(true)).0, 200);
        // In use: removed only when that is meant, and not while something is on its way there.
        for path in ["/loc-a", "/loc-a?force=false"] {
            let (st, why) = call(outside, "DELETE", path, Value::Null);
            assert!(
                st == 400 && why.contains("voice recordings") && why.contains("force=true"),
                "{st} {why}"
            );
        }
        let place = storage.open("loc-a", "", Arc::default()).unwrap();
        let sending = place.sending();
        let (st, why) = call(outside, "DELETE", "/loc-a?force=true", Value::Null);
        let v: Value = serde_json::from_str(&why).unwrap();
        assert!(st == 400 && v["code"] == "busy", "{st} {why}");
        drop(sending);
        let (st, said) = call(outside, "DELETE", "/loc-a?force=true", Value::Null);
        let v: Value = serde_json::from_str(&said).unwrap();
        assert_eq!(st, 200, "{said}");
        assert_eq!(v["used_by"], json!(["voice recordings"]));
        assert!(storage.locations().listed("loc-a").is_none());
        assert_eq!(
            call(outside, "DELETE", "/loc-a?force=true", Value::Null).0,
            404
        );
        drop((place, storage));
        rt.block_on(async {
            sm.shutdown().await;
            for (stop, served) in stops {
                let _ = stop.send(true);
                let _ = tokio::time::timeout(Duration::from_secs(5), served).await;
            }
        });
    }
}
