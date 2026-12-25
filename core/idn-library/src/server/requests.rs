//! Who asks and what is answered: callers, the library's requests and the channel handler.

use super::*;

/// The engine an administrator's token is for ([`LibraryServer::set_admin_check`]): the
/// IDN Node's, which a Site Manager gives with `control` to its administrators only.
pub const ADMIN_ENGINE: &str = "node";

/// Who a request comes from: for sets' owners and rights.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caller {
    /// The machine it came over the site from ("" a program on the library's machine).
    pub machine: String,
    /// The user its site token names ("" none).
    pub user: String,
    /// `admin` (a site token with `control`; a program on the library's machine unless it
    /// says otherwise), `viewer` (a read-only token), else `operator`.
    pub role: String,
}

impl Caller {
    /// Whether it may do what an administrator may.
    pub fn admin(&self) -> bool {
        self.role == "admin"
    }

    /// Who it is, as kept versions say it: the machine it came from and its user
    /// ("BOOTH (ann)"), one of them, or "" (a program on the library's machine naming no
    /// user).
    pub(crate) fn label(&self) -> String {
        match (self.machine.is_empty(), self.user.is_empty()) {
            (true, true) => String::new(),
            (true, false) => self.user.clone(),
            (false, true) => self.machine.clone(),
            (false, false) => format!("{} ({})", self.machine, self.user),
        }
    }

    /// A program on the library's machine ([`LibraryServer::local`]): who it says it acts
    /// for (`"as": {"role", "user"}`), trusted (it checked its own users); an
    /// administrator unless it says.
    pub fn local(v: &Value) -> Caller {
        let a = &v["as"];
        Caller {
            machine: String::new(),
            user: a["user"].as_str().unwrap_or("").to_owned(),
            role: match a["role"].as_str() {
                Some("operator") => "operator",
                Some("viewer") => "viewer",
                _ => "admin",
            }
            .to_owned(),
        }
    }
}

/// The fields every request may carry besides its own: the op's name, who a program on
/// the library's machine acts for, and the site token.
const COMMON_FIELDS: &[&str] = &["op", "as", "token"];

/// Refuses request `v` of `kind` when it carries a field the request doesn't know
/// (`known`, besides [`COMMON_FIELDS`]), naming it: a misspelt field would otherwise be
/// taken as absent and the request answered as if it were fine. A `v` that is not an
/// object (an empty payload) has none.
pub(crate) fn refuse_unknown_fields(kind: &str, v: &Value, known: &[&str]) -> Result<(), String> {
    let Some(o) = v.as_object() else {
        return Ok(());
    };
    match o
        .keys()
        .find(|k| !known.contains(&k.as_str()) && !COMMON_FIELDS.contains(&k.as_str()))
    {
        Some(k) => Err(format!(
            "{}: unknown field {k:?}",
            kind.strip_prefix("idn.library.").unwrap_or(kind)
        )),
        None => Ok(()),
    }
}

impl LibraryServer {
    /// A request from a program on the library's machine (IDN Data, through the IDN
    /// Node's `library` request, idn-node.md §N.26), `{"op", …}`:
    /// - `rescan`: the folder looked at now → `{"changed"}`, and while a restore still brings
    ///   items back `"coming"` ([`ComingCounts::to_json`]): the index's file doesn't have
    ///   those yet;
    /// - `set` `{id, title, tags, rev?, overwrite?}` → the item;
    /// - `move` `{id, folder, confirm?, rev?, overwrite?}` → `{"id", "path"}`;
    /// - `delete` `{id, by, confirm?, reason?, rev?, overwrite?}` → `{"overridden"}` (into
    ///   the trash);
    /// - `import` `{path, folder}`: a file the program put in [`UPLOADS_DIR`], moved into
    ///   the library (the item already there when it has the same SHA-256) → `{"id",
    ///   "path"}`;
    /// - `previews` `{on?, height?, kbps?}`: the preview copies' settings changed (none
    ///   given: as they are) → `{"on", "height", "kbps", "made_here"?, "error"?}`;
    /// - `file` `{id}` or `{path}` (its library path): where the item's file is on this
    ///   machine, for a program that plays it from there → `{"id", "path", "file"}`; refused
    ///   with [`NO_SUCH_ITEM`] (one in the trash too), [`crate::ARCHIVED`] or [`COMING`] when
    ///   there is none here;
    /// - any other library request by its name without `idn.library.` (`sets`, `merge`,
    ///   `fonts`, `check`…), with its fields.
    ///
    /// Who the program acts for: `"as": {"role", "user"}` ([`Caller::local`]; an
    /// administrator unless it says). (`rev`: the item's revision the change was made
    /// against, refused with [`index::changed_elsewhere`] when it changed since, unless
    /// `overwrite`.)
    pub fn local(&self, v: &Value) -> Result<Value, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("");
        match s("op") {
            "rescan" => {
                let mut v = json!({"changed": self.rescan()});
                if let Some(c) = self.coming_now() {
                    v["coming"] = c.to_json();
                }
                Ok(v)
            }
            "set" => self
                .set_info_by(
                    s("id"),
                    s("title"),
                    &tags_of(v),
                    crate::merge::Rev::of(v),
                    &Caller::local(v).label(),
                )
                .map(|i| i.to_json()),
            "move" => self
                .move_item_by(
                    s("id"),
                    s("folder"),
                    v["confirm"].as_str(),
                    crate::merge::Rev::of(v),
                    &Caller::local(v).label(),
                )
                .map(|e| json!({"id": e.id, "path": e.path})),
            "delete" => {
                let (id, by) = (s("id"), s("by"));
                let seen = crate::merge::Rev::of(v);
                self.delete_rev(id, by, v["confirm"].as_str(), seen)
                    .map(|held| {
                        if !held.is_empty() {
                            idn_open_protocol::log::log(&format!(
                                "library: {by} deleted {id}, held in use by {}: {}",
                                held.join(", "),
                                v["reason"].as_str().unwrap_or("(no reason given)")
                            ));
                        }
                        json!({ "overridden": held })
                    })
            }
            "previews" => self.set_previews(v),
            // (Only here, never over the site: a full path is of use on this machine only.)
            "file" => {
                refuse_unknown_fields("file", v, &["id", "path"])?;
                match v["path"].as_str() {
                    Some(p) => {
                        let id = self.id_of(p).ok_or(NO_SUCH_ITEM)?;
                        self.file_answer(&id)
                    }
                    None => self.file_answer(s("id")),
                }
            }
            "import" => {
                // (Only a file in the uploads folder: the keeper may run as another user,
                // and would otherwise move any file it can read into the library.)
                let up = self.dir.join(META_DIR).join(UPLOADS_DIR);
                let path = Path::new(s("path"));
                let inside = path
                    .canonicalize()
                    .ok()
                    .zip(up.canonicalize().ok())
                    .is_some_and(|(p, u)| p.starts_with(&u) && p.is_file());
                if !inside {
                    return Err(format!("path: a file in {}", up.display()));
                }
                self.import(path, s("folder"), false)
                    .map(|e| json!({"id": e.id, "path": e.path}))
                    .map_err(|e| e.to_string())
            }
            other => {
                let who = Caller::local(v);
                let kind = format!("idn.library.{other}");
                crate::replace::request(self, None, &who, &kind, v)
                    .or_else(|| self.extended(&who, &kind, v))
                    .unwrap_or_else(|| {
                        Err(format!(
                            "op {other:?}: rescan, set, move, delete, import, previews, file or a library request's name (sets, merge…)"
                        ))
                    })
            }
        }
    }

    /// Who request `v` from machine `from` comes from: its site token's user and role
    /// (`control`: admin; read-only: viewer), else an operator.
    pub(crate) fn caller(&self, from: &Peer, v: &Value) -> Caller {
        let mut who = Caller {
            machine: from.name.clone(),
            user: String::new(),
            role: "operator".into(),
        };
        let check = self.admins.lock_ok().clone();
        if let (Some(check), Some(tok)) = (check, v["token"].as_str())
            && let Ok(c) = check.check(tok)
        {
            use idn_open_protocol::trust::token::Scope;
            who.user = c.sub;
            who.role = match c.scope {
                Scope::Control => "admin",
                Scope::Read => "viewer",
                _ => "operator",
            }
            .into();
        }
        who
    }

    /// The library's requests beyond the items' own: sets ([`crate::sets`]), duplicates
    /// and merges ([`crate::merge`]), kinds, attachments, programs' data and fonts
    /// ([`crate::filekinds`]), the archive ([`crate::archive`]) and transcripts
    /// ([`crate::transcripts`]). `None`: not one of those.
    pub(crate) fn extended(
        &self,
        who: &Caller,
        kind: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        crate::sets::request(self, who, kind, v)
            .or_else(|| crate::merge::request(self, who, kind, v))
            .or_else(|| crate::filekinds::request(self, who, kind, v))
            .or_else(|| crate::archive::request(self, who, kind, v))
            .or_else(|| crate::transcripts::request(self, who, kind, v))
            .or_else(|| super::check::request(self, who, kind, v))
    }

    /// What checks the site token a request that changes the folders or the settings
    /// carries (`"token"`; §E.12.11): a token for the IDN Node engine (`node`) with
    /// `control`, which a Site Manager gives its administrators only. The IDN Node gives
    /// its own check; [`serve`](Self::serve) one from its membership. Without one such
    /// changes are refused over the site (this program's own calls are not asked).
    pub fn set_admin_check(&self, check: Arc<idn_web::TokenCheck>) {
        *self.admins.lock_ok() = Some(check);
    }

    /// Whether the request `v` may do what it asks of the folders or settings: listing is
    /// open; a change needs an administrator's token.
    pub(super) fn admin_for(&self, v: &Value) -> Result<(), String> {
        if !(v["add"].is_string()
            || v["remove"].is_string()
            || v["share"].is_string()
            || !v["trash_days"].is_null()
            || !v["previews"].is_null())
        {
            return Ok(());
        }
        self.admin_token(v)
    }

    /// Whether request `v` carries an administrator's site token.
    pub(super) fn admin_token(&self, v: &Value) -> Result<(), String> {
        const WHO: &str = "only the site's administrators change the library's folders and \
                           settings";
        let Some(check) = self.admins.lock_ok().clone() else {
            return Err(WHO.into());
        };
        let Some(tok) = v["token"].as_str() else {
            return Err(format!(
                "{WHO}: send a site token for `{}` with `control`",
                check.engine()
            ));
        };
        match check.check(tok) {
            Ok(c) if c.scope == idn_open_protocol::trust::token::Scope::Control => Ok(()),
            Ok(_) => Err(format!("{WHO}: the token doesn't allow `control`")),
            Err(e) => Err(format!("{WHO}: {e}")),
        }
    }

    /// One of the library's requests (§E.12.11): `None` when it isn't one this answers
    /// (the IDN Node's own: thumbnails, links, downloads).
    pub fn request(&self, from: &Peer, kind: &str, payload: &[u8]) -> Option<Reply> {
        let v: Value = serde_json::from_slice(payload).unwrap_or(Value::Null);
        let text = || String::from_utf8_lossy(payload).trim().to_owned();
        let ids = |v: &Value| -> Vec<String> {
            v["ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        };
        let r: Result<Value, String> = match kind {
            kinds::HELLO => {
                let ix = self.index.lock_ok();
                Ok(
                    json!({"name": *self.name.lock_ok(), "items": ix.items().count(),
                    "version": ix.seq(), "v": 2}),
                )
            }
            kinds::CATALOG => {
                // (Those coming are asked for again and again to show how far each is: no
                // walk through the folder for it.)
                let mut c = if v["coming"] == true {
                    self.catalog_as_known()
                } else {
                    self.catalog()
                };
                // (`kinds`: only items of those kinds.)
                if let Some(k) = v["kinds"].as_array() {
                    c.items
                        .retain(|i| k.iter().any(|x| x.as_str() == Some(i.kind.as_str())));
                }
                // (`archived`, `coming`, `protected`, `pinned`: only items so, or not so.)
                if let Some(a) = v["archived"].as_bool() {
                    c.items.retain(|i| i.archived == a);
                }
                if let Some(k) = v["coming"].as_bool() {
                    c.items.retain(|i| i.coming.is_some() == k);
                }
                if let Some(p) = v["protected"].as_bool() {
                    c.items.retain(|i| i.protected.is_some() == p);
                }
                if let Some(p) = v["pinned"].as_bool() {
                    c.items.retain(|i| i.pinned == p);
                }
                return Some(Reply::Ok(c.to_json_text()));
            }
            kinds::ITEM => {
                // By its path too (`{"path"}`): how a program finds the item of a file
                // it knows was just put in the library (an export published there).
                let id = match v["path"].as_str() {
                    Some(p) => self.id_at(p),
                    None => Some(v["id"].as_str().map_or_else(text, str::to_owned)),
                };
                id.and_then(|id| self.item(&id))
                    .map(|i| i.to_json())
                    .ok_or_else(|| "no such item".to_owned())
            }
            kinds::RECORDING => self.recording(v["id"].as_str().unwrap_or("")),
            kinds::RECORDING_PUT => self.recording_put(from, payload),
            kinds::RECORDING_HOLD => self.recording_hold(from, &v),
            kinds::CHANGES => {
                let (ch, next, missed) = self.changes(
                    v["since"].as_u64().unwrap_or(0),
                    Duration::from_secs(v["wait_s"].as_u64().unwrap_or(0)),
                );
                // (`kinds`: only events of items of those kinds, and every event that
                // isn't about an item here now: a removal, a set.)
                let only: Option<Vec<&str>> = v["kinds"]
                    .as_array()
                    .map(|k| k.iter().filter_map(Value::as_str).collect());
                let who = self.caller(from, &v);
                let ix = self.index.lock_ok();
                let events: Vec<Value> = ch
                    .iter()
                    // (A set's changes only to those who may see it.)
                    .filter(|c| c.kind != "set_changed" || ix.may_see_set(&who, &c.id))
                    .filter(|c| {
                        only.as_ref().is_none_or(|k| {
                            ix.items
                                .get(&c.id)
                                .is_none_or(|e| k.contains(&e.kind.as_str()))
                        })
                    })
                    .map(event_json)
                    .collect();
                Ok(json!({"next": next, "missed": missed, "events": events}))
            }
            kinds::UPLOAD => self.upload_offer(from, &v),
            kinds::UPLOAD_STATE => {
                self.upload_state(&v["token"].as_str().map_or_else(text, str::to_owned))
            }
            kinds::DELETE => {
                let id = v["id"].as_str().unwrap_or("");
                let who = format!("{} ({})", from.name, v["by"].as_str().unwrap_or("?"));
                let seen = crate::merge::Rev::of(&v);
                self.delete_rev(id, &who, v["confirm"].as_str(), seen)
                    .map(|held| {
                        if !held.is_empty() {
                            idn_open_protocol::log::log(&format!(
                                "library: {who} deleted {id}, held in use by {}: {}",
                                held.join(", "),
                                v["reason"].as_str().unwrap_or("(no reason given)")
                            ));
                        }
                        json!({"ok": true, "overridden": held})
                    })
            }
            kinds::SET => self
                .set_info_by(
                    v["id"].as_str().unwrap_or(""),
                    v["title"].as_str().unwrap_or(""),
                    &tags_of(&v),
                    crate::merge::Rev::of(&v),
                    &self.caller(from, &v).label(),
                )
                .map(|i| i.to_json()),
            kinds::MOVE => self
                .move_item_by(
                    v["id"].as_str().unwrap_or(""),
                    v["folder"].as_str().unwrap_or(""),
                    v["confirm"].as_str(),
                    crate::merge::Rev::of(&v),
                    &self.caller(from, &v).label(),
                )
                .map(|e| json!({"id": e.id, "path": e.path})),
            kinds::TRASH => Ok(self.trash()),
            // (`as`: how a copy merged into another comes back, `new` or `unmerge`.)
            kinds::RESTORE => refuse_unknown_fields(kind, &v, &["id"]).and_then(|()| {
                self.restore_as(v["id"].as_str().unwrap_or(""), v["as"].as_str())
                    .map(|e| json!({"id": e.id, "path": e.path}))
            }),
            // (`how: "list"`: read only, the ids too.)
            kinds::MARKS if v["how"] == "list" => {
                let ids = self.marked(v["holder"].as_str().unwrap_or("").trim());
                Ok(json!({"count": ids.len(), "ids": ids}))
            }
            kinds::MARKS => self
                .marks(
                    v["holder"].as_str().unwrap_or(""),
                    v["how"].as_str().unwrap_or(""),
                    &ids(&v),
                )
                .map(|n| json!({"count": n})),
            kinds::SPACE => Ok(self.space()),
            // Adding or removing an indexed folder, or the trash's days: the site's
            // administrators only (a folder indexed is served to the whole site), by the
            // site token the request carries.
            kinds::ROOTS => self.admin_for(&v).and_then(|()| {
                let r = match (v["add"].as_str(), v["remove"].as_str()) {
                    (Some(name), _) => {
                        self.add_root(name, Path::new(v["path"].as_str().unwrap_or("")))
                    }
                    (None, Some(name)) => self.remove_root(name),
                    _ => match v["share"].as_str() {
                        Some(name) => self.set_share(name, &v),
                        None => Ok(()),
                    },
                };
                r.map(|()| self.roots())
            }),
            kinds::SETTINGS => self
                .admin_for(&v)
                // (All checked before any is changed: the trash's days by being set first.)
                .and_then(|()| {
                    let now = self.index.lock_ok().previews();
                    now.with(&v["previews"]).map(drop)
                })
                .and_then(|()| match v["trash_days"].as_u64() {
                    Some(d) => self.set_trash_days(d),
                    None => Ok(()),
                })
                .and_then(|()| match &v["previews"] {
                    Value::Null => Ok(()),
                    p => self.set_previews(p).map(drop),
                })
                .map(|()| self.space()),
            // A preview copy made here ([`make_previews`](Self::make_previews)), or served
            // by links here ([`serve_links`](Self::serve_links)): its state and size, and
            // a link while links are served. (Otherwise the IDN Node's: a link of its own.)
            kinds::PROXY
                if self.previews.copies.get().is_some() || self.play.links.lock_ok().is_some() =>
            {
                self.preview_answer(&v["id"].as_str().map_or_else(text, str::to_owned))
            }
            // A thumbnail made here ([`make_thumbnails`](Self::make_thumbnails)), as the
            // IDN Node answers it: the JPEG. (Otherwise the IDN Node's.)
            kinds::THUMB if self.thumbs.thumbs_served.load(Ordering::Relaxed) => {
                let id = v["id"].as_str().map_or_else(text, str::to_owned);
                return Some(match self.thumb_answer(&id) {
                    Ok(b) => Reply::Ok(b),
                    Err(e) => Reply::Error(e),
                });
            }
            // Play links served here ([`serve_links`](Self::serve_links)), as the IDN Node
            // gives them. (Otherwise the IDN Node's.)
            kinds::LINK if self.play.links.lock_ok().is_some() => {
                let id = v["id"].as_str().map_or_else(text, str::to_owned);
                match (self.rel_path(&id), self.path_of(&id)) {
                    (Some(rel), Some(path)) => {
                        self.note_played(from, &id, "link");
                        self.link_to(&rel, path, false)
                            .ok_or_else(|| "no links served".to_owned())
                    }
                    // An archived item: played from the bucket, through the library.
                    (Some(rel), None) if self.is_archived(&id) => {
                        self.archived_source(&id).and_then(|src| {
                            self.note_played(from, &id, "link");
                            self.archived_link_to(&rel, src)
                                .ok_or_else(|| "no links served".to_owned())
                        })
                    }
                    _ => Err(self.not_here(&id)),
                }
            }
            kinds::RECORDING_LINK if self.play.links.lock_ok().is_some() => {
                let (id, file) = (
                    v["id"].as_str().unwrap_or(""),
                    v["file"].as_str().unwrap_or(""),
                );
                // (An archived recording's track: played from the bucket, through the
                // library.)
                match self.archived_track(id, file) {
                    Ok(src) => {
                        self.note_used(id);
                        self.archive.note_read(&self.real_id(id));
                        self.archived_link_to(file, src)
                            .ok_or_else(|| "no links served".to_owned())
                    }
                    Err(_) => self.recording_file(id, file).and_then(|path| {
                        self.note_used(id);
                        self.link_to(file, path, true)
                            .ok_or_else(|| "no links served".to_owned())
                    }),
                }
            }
            // A recording described for a browser's player, its segments on the links
            // served here ([`crate::play`]). (Otherwise the IDN Node's: on its own links.)
            kinds::RECORDING_PLAY if self.play.links.lock_ok().is_some() => {
                let base = self
                    .play
                    .links
                    .lock_ok()
                    .as_ref()
                    .map(|l| l.base().to_owned())
                    .unwrap_or_default();
                self.recording_play(&v, &base)
            }
            kinds::RECORDING_PEAKS => self.recording_peaks(&v),
            _ => {
                let who = self.caller(from, &v);
                // (An item's new bytes and entries with their files first: they may need
                // the machine that pushes.)
                crate::replace::request(self, Some(from), &who, kind, &v)
                    .or_else(|| self.extended(&who, kind, &v))?
            }
        };
        Some(match r {
            Ok(v) => Reply::Ok(v.to_string().into_bytes()),
            Err(e) => Reply::Error(e),
        })
    }

    /// The file behind a channel file id (`lib:<id>`), if it is an item now: a fetch of it,
    /// its last use kept ([`note_used`](Self::note_used)). An item's preview copy behind
    /// `libproxy:<id>`, when it has one.
    pub fn file(&self, id: &str) -> Option<PathBuf> {
        if let Some(item) = id.strip_prefix(PROXY_PREFIX) {
            return self.preview_file(item);
        }
        let id = id.strip_prefix(FILE_PREFIX)?;
        // A recording's file: `lib:<id>/<its path in the recording>`.
        if let Some((item, rel)) = id.split_once('/') {
            let path = self.recording_file(item, rel).ok()?;
            self.note_used(item);
            return Some(path);
        }
        let path = self.path_of(id)?;
        self.note_used(id);
        Some(path)
    }
}

/// A library alone on a machine's channel (a program hosting the Site Manager): its
/// requests, files and uploads.
/// The refusal of a play link (`idn.library.link`, `recording_link`, `recording_play`,
/// `proxy`) by a library
/// a program serves itself without [`LibraryServer::serve_links`]: there is a library,
/// it gives no links (no IDN Node behind it gives them either).
pub const NO_LINKS: &str = "this library serves no play links";

impl LibraryServer {
    /// The answer to a request of `from` when the program serves this library itself
    /// (its channel, [`serve`](Self::serve), or its streams): [`request`](Self::request)'s,
    /// a play link refused with [`NO_LINKS`] while none are served, anything else this
    /// library doesn't answer [`Reply::Unknown`].
    pub fn answer(&self, from: &Peer, kind: &str, payload: &[u8]) -> Reply {
        match self.request(from, kind, payload) {
            Some(r) => r,
            None if matches!(
                kind,
                kinds::LINK | kinds::RECORDING_LINK | kinds::RECORDING_PLAY | kinds::PROXY
            ) =>
            {
                Reply::Error(NO_LINKS.into())
            }
            None => Reply::Unknown,
        }
    }
}

impl Handler for LibraryServer {
    fn on_request(&self, from: &Peer, kind: &str, payload: Vec<u8>) -> Reply {
        self.answer(from, kind, &payload)
    }

    fn file(&self, from: &Peer, id: &str) -> Result<Option<PathBuf>, String> {
        LibraryServer::file_for(self, from, id)
    }

    fn on_push(&self, from: &Peer, offer: &FileInfo) -> Option<Box<dyn FileSink>> {
        LibraryServer::on_push(self, from, offer)
    }

    fn on_received(&self, _from: &Peer, offer: &FileInfo, result: io::Result<()>) {
        LibraryServer::on_received(self, offer, result);
    }
}

/// A change as the feed sends it: `{"seq", "kind", "id"}` and its detail's fields; a
/// set's change names its set as `"set"` too.
pub(crate) fn event_json(c: &index::Change) -> Value {
    let mut v = json!({"seq": c.seq, "kind": c.kind, "id": c.id});
    if c.kind == "set_changed" {
        v["set"] = json!(c.id);
    }
    if let Some(Value::Object(d)) = &c.detail {
        for (k, x) in d {
            if !matches!(k.as_str(), "seq" | "kind" | "id") {
                v[k] = x.clone();
            }
        }
    }
    v
}
