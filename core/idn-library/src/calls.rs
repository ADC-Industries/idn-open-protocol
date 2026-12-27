//! A program's calls on the library: the catalog, changes, edits, marks, settings and downloads.

use super::*;

/// A download a program asked the library for, as the library's machine tells it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Job {
    /// `queued`, `downloading`, `finishing`, `done`, `failed` or `cancelled`.
    pub state: String,
    /// Bytes fetched so far.
    pub done: u64,
    /// The download's size, when known.
    pub total: Option<u64>,
    /// When done: the item's id.
    pub item: Option<String>,
    /// Why it failed.
    pub error: Option<String>,
}

impl Library {
    /// The catalog now.
    pub fn catalog(&self) -> io::Result<Catalog> {
        self.catalog_of(&[])
    }

    /// The catalog with only the items of kinds `only` (`"font"`, `"video"`…; none given:
    /// every item).
    pub fn catalog_of(&self, only: &[&str]) -> io::Result<Catalog> {
        let mut v = json!({});
        if !only.is_empty() {
            v["kinds"] = json!(only);
        }
        Catalog::from_json(&self.ask_json(kinds::CATALOG, v.to_string().as_bytes())?)
            .ok_or_else(|| io::Error::other("the library's catalog isn't readable"))
    }

    /// The item of the file at library path `path` ("Exports/Sunday/main.wav"): one in
    /// the library's folder but not yet in its index (put there a moment ago, as an
    /// export published in the library is) is looked at first.
    pub fn item_at(&self, path: &str) -> io::Result<Item> {
        Item::from_json(&self.ask_json(kinds::ITEM, json!({"path": path}).to_string().as_bytes())?)
            .ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// One item as the catalog lists it (media library v2).
    pub fn item(&self, id: &str) -> io::Result<Item> {
        Item::from_json(&self.ask_json(kinds::ITEM, json!({"id": id}).to_string().as_bytes())?)
            .ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// The library's changes after place `since` (0: all still kept), waiting up to
    /// `wait` (at most 25 s) for one: the changes, the place to ask from next, and whether
    /// some after `since` were no longer kept (read the catalog again then).
    pub fn changes(&self, since: u64, wait: Duration) -> io::Result<(Vec<Change>, u64, bool)> {
        self.changes_of(since, wait, &[])
    }

    /// [`changes`](Self::changes) with only the events of items of kinds `only` (none
    /// given: all), and every event that isn't about an item there now (a removal, a
    /// set's change).
    pub fn changes_of(
        &self,
        since: u64,
        wait: Duration,
        only: &[&str],
    ) -> io::Result<(Vec<Change>, u64, bool)> {
        let mut ask = json!({"since": since, "wait_s": wait.as_secs().min(25)});
        if !only.is_empty() {
            ask["kinds"] = json!(only);
        }
        let v = self.ask_long(kinds::CHANGES, ask, wait + Duration::from_secs(10))?;
        let events = v["events"]
            .as_array()
            .into_iter()
            .flatten()
            .map(Change::from_event)
            .collect();
        Ok((
            events,
            v["next"].as_u64().unwrap_or(since),
            v["missed"] == true,
        ))
    }

    /// Deletes item `id` into the trash (`by`: who, for the trash and the log). Refused
    /// while held in use: [`delete_in_use`](Self::delete_in_use) overrides that.
    pub fn delete(&self, id: &str, by: &str) -> io::Result<()> {
        self.ask_json(
            kinds::DELETE,
            json!({"id": id, "by": by}).to_string().as_bytes(),
        )
        .map(|_| ())
    }

    /// Deletes item `id` although held in use, as a person confirmed: `confirm` is the
    /// item's file name (or id) typed back, `reason` for the log. The holders overridden.
    pub fn delete_in_use(
        &self,
        id: &str,
        by: &str,
        confirm: &str,
        reason: &str,
    ) -> io::Result<Vec<String>> {
        let v = self.ask_json(
            kinds::DELETE,
            json!({"id": id, "by": by, "confirm": confirm, "reason": reason})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["overridden"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect())
    }

    /// Gives item `id` a title (empty: its file's name) and tags. The item now.
    pub fn set_info(&self, id: &str, title: &str, tags: &[String]) -> io::Result<Item> {
        let v = self.ask_json(
            kinds::SET,
            json!({"id": id, "title": title, "tags": tags})
                .to_string()
                .as_bytes(),
        )?;
        Item::from_json(&v).ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// Moves item `id` into the library's `folder` ("" the top), its id kept; one held in
    /// use only with `confirm`, its file's name (or id) typed back. Its path now.
    pub fn move_item(&self, id: &str, folder: &str, confirm: Option<&str>) -> io::Result<String> {
        let v = self.ask_json(
            kinds::MOVE,
            json!({"id": id, "folder": folder, "confirm": confirm})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["path"].as_str().unwrap_or("").to_owned())
    }

    /// The trash as the library sends it: `{"trash_days", "items": [{"id", "path",
    /// "size", "sha256", "at", "by", "holders"}]}`.
    pub fn trash(&self) -> io::Result<Value> {
        self.ask_json(kinds::TRASH, b"{}")
    }

    /// Puts item `id` back from the trash (its id kept): its path now.
    pub fn restore(&self, id: &str) -> io::Result<String> {
        let v = self.ask_json(kinds::RESTORE, json!({"id": id}).to_string().as_bytes())?;
        Ok(v["path"].as_str().unwrap_or("").to_owned())
    }

    /// `holder`'s "in use" marks: `how` is `set` (replace all of them: after a restart),
    /// `add` or `remove`. A marked item can't be deleted without its name typed back. How
    /// many marks the holder has now, and the ids no item has: nothing was marked for them.
    pub fn marks(&self, holder: &str, how: &str, ids: &[String]) -> io::Result<Marks> {
        let v = self.ask_json(
            kinds::MARKS,
            json!({"holder": holder, "how": how, "ids": ids})
                .to_string()
                .as_bytes(),
        )?;
        let unknown = v["unknown"].as_array().into_iter().flatten();
        Ok(Marks {
            count: v["count"].as_u64().unwrap_or(0) as usize,
            unknown: unknown
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect(),
        })
    }

    /// The items `holder` holds in use, by id, without changing them
    /// (their count is the list's length).
    pub fn marked(&self, holder: &str) -> io::Result<Vec<String>> {
        let v = self.ask_json(
            kinds::MARKS,
            json!({"holder": holder, "how": "list"})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect())
    }

    /// The library's size, its disk's free and total bytes, the trash's days, the preview
    /// copies' settings: `{"library_bytes", "free_bytes", "total_bytes", "items", "trash",
    /// "trash_days", "keep_free", "previews": {"on", "height", "kbps"},
    /// "backup_switcher_recordings"}`.
    pub fn space(&self) -> io::Result<Value> {
        self.ask_json(kinds::SPACE, b"{}")
    }

    /// The check of the library's files against their items: `how` is `start`, `stop` or
    /// `status`; its state ([`LibraryServer::check_status`](crate::server::LibraryServer::check_status)).
    /// Run it once on a library where files of one size, written in the same second, may
    /// have been renamed or moved together before items were told apart by content.
    pub fn check(&self, how: &str) -> io::Result<Value> {
        self.ask_json(kinds::CHECK, json!({ "how": how }).to_string().as_bytes())
    }

    /// Indexes the folder `path` on the library's machine (a NAS share mounted there; a
    /// full path) in place as `name`: its files listed as `@NAME/…`, with ids and SHA-256s,
    /// read-only to the library until [`set_share`](Self::set_share) turns writing on.
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn add_root(&self, name: &str, path: &str) -> io::Result<()> {
        self.ask_admin(kinds::ROOTS, json!({"add": name, "path": path}))
    }

    /// Stops indexing folder `name` (its files untouched).
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn remove_root(&self, name: &str) -> io::Result<()> {
        self.ask_admin(kinds::ROOTS, json!({"remove": name}))
    }

    /// Indexed folder `name`'s switches (those given): `write` (moves, deletes, merges and
    /// uploads there) and `all_files` (every file an item, not only media).
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_share(
        &self,
        name: &str,
        write: Option<bool>,
        all_files: Option<bool>,
    ) -> io::Result<()> {
        let mut v = json!({"share": name});
        if let Some(w) = write {
            v["write"] = json!(w);
        }
        if let Some(a) = all_files {
            v["all_files"] = json!(a);
        }
        self.ask_admin(kinds::ROOTS, v)
    }

    /// Indexed folder `name`'s index kept on the share itself (`on`), for every server
    /// indexing it, or in the library's own files.
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_shared_index(&self, name: &str, on: bool) -> io::Result<()> {
        self.ask_admin(kinds::ROOTS, json!({"share": name, "shared_index": on}))
    }

    /// How long deleted items stay in the trash (1–365 days).
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_trash_days(&self, days: u64) -> io::Result<()> {
        self.ask_admin(kinds::SETTINGS, json!({"trash_days": days}))
    }

    /// The preview copies' settings (those given): made or not (`on`, default on), their
    /// most lines (`height`, 144–1080, default 540) and picture bit rate (`kbps`,
    /// 200–8000 kbit/s, default 1500). Copies made with other settings are made again.
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_previews(
        &self,
        on: Option<bool>,
        height: Option<u32>,
        kbps: Option<u32>,
    ) -> io::Result<()> {
        let mut p = json!({});
        if let Some(on) = on {
            p["on"] = json!(on);
        }
        if let Some(h) = height {
            p["height"] = json!(h);
        }
        if let Some(k) = kbps {
            p["kbps"] = json!(k);
        }
        self.ask_admin(kinds::SETTINGS, json!({ "previews": p }))
    }

    /// Whether recordings a video switcher made (the videos under `Recordings/`) are in the
    /// library's cloud backup, as every other item is (default on). Needs an
    /// administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_backup_switcher_recordings(&self, on: bool) -> io::Result<()> {
        self.ask_admin(kinds::SETTINGS, json!({"backup_switcher_recordings": on}))
    }

    /// The site token every request to this library carries, by which it knows who asks: one
    /// for the IDN Node engine (`node`), which the Site Manager gives who is signed in (`POST
    /// /api/v1/token`). With `control` that is an administrator, who alone changes the
    /// folders and settings ([`add_root`](Self::add_root), [`remove_root`](Self::remove_root),
    /// [`set_trash_days`](Self::set_trash_days), [`set_previews`](Self::set_previews)); with
    /// `read` a viewer, to whom every change is refused but of the sets that name it in their
    /// `edit` rights. `None` takes it away: without one an operator asks, for whom all but the
    /// folders and settings works.
    pub fn set_admin_token(&self, token: Option<&str>) {
        *self.admin_token.lock_ok() = token.map(str::to_owned);
    }

    /// A change only the site's administrators make: with the token, when there is one.
    pub(super) fn ask_admin(&self, kind: &str, mut payload: Value) -> io::Result<()> {
        if let Some(t) = self.admin_token.lock_ok().as_deref() {
            payload["token"] = json!(t);
        }
        self.ask_json(kind, payload.to_string().as_bytes())
            .map(|_| ())
    }

    /// Asks the library's machine to download `url` (a preset, `1080p`, or a format id:
    /// IDN Data's choices, idn-data.md §D.6) into `folder` of the library: its job
    /// ([`job`](Self::job)). Only an IDN Node's library downloads: one a program serves itself
    /// refuses with [`server::NO_DOWNLOADS`]. A download asked so can't be cancelled from
    /// here; IDN Data's own list on that machine cancels it.
    pub fn download(&self, url: &str, choice: &str, title: &str, folder: &str) -> io::Result<u64> {
        let v = self.ask_json(
            kinds::DOWNLOAD,
            json!({"url": url, "choice": choice, "title": title, "folder": folder})
                .to_string()
                .as_bytes(),
        )?;
        v["job"].as_u64().ok_or_else(|| io::Error::other("no job"))
    }

    /// How download `job` is doing.
    pub fn job(&self, job: u64) -> io::Result<Job> {
        let v = self.ask_json(kinds::JOB, job.to_string().as_bytes())?;
        Ok(job_from_json(&v))
    }
}

/// A job's state as JSON (the library's machine) and back (a program).
pub fn job_from_json(v: &Value) -> Job {
    Job {
        state: v["state"].as_str().unwrap_or("queued").to_owned(),
        done: v["done"].as_u64().unwrap_or(0),
        total: v["total"].as_u64(),
        item: v["item"].as_str().map(str::to_owned),
        error: v["error"].as_str().map(str::to_owned),
    }
}
