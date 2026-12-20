//! Items and sets put here as another campus has them.

use super::*;

/// Item `id` as change `r` says (`now`, and its file's `name` and the set's `folder` for
/// one new here): one new here (or put back from the trash) comes in as an entry whose
/// file isn't here yet; new bytes are fetched.
pub(super) fn put_item(ix: &mut Index, l: &mut Link, id: &str, r: &Value) {
    let now = &r["now"];
    let sha = now["sha256"].as_str().map(str::to_owned);
    if !ix.items.contains_key(id) && ix.trash.contains_key(id) && ix.restore(id).is_err() {
        ix.trash.remove(id);
    }
    let (mut e, new) = match ix.take(id) {
        Some(e) => (e, false),
        None => {
            let path = new_path(
                ix,
                r["folder"].as_str().unwrap_or(""),
                r["name"].as_str().unwrap_or(""),
            );
            let mut e = Entry::new(id.to_owned(), path, 0, 0);
            e.away = true;
            (e, true)
        }
    };
    let bytes = e.sha256 != sha;
    if bytes {
        e.sha256 = sha.clone();
        // (A file here keeps its size until its new bytes are in place: a look at the
        // folder meanwhile sees it as it is.)
        if e.away {
            e.size = now["size"].as_u64().unwrap_or(0);
        }
    }
    e.title = now["title"].as_str().unwrap_or("").to_owned();
    e.tags = now["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_owned))
        .collect();
    if let Some(k) = now["kind"].as_str() {
        e.kind = k.to_owned();
    }
    e.attached_to = now["attached_to"].as_str().map(str::to_owned);
    e.role = now["role"].as_str().unwrap_or("").to_owned();
    // (Held to the limits programs' data has here: one past them could leave the index
    // unreadable.)
    e.data = now["data"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(h, d)| {
            h.len() <= index::MAX_HOLDER_NAME
                && crate::filekinds::depth(d) <= index::MAX_DATA_DEPTH
                && d.to_string().len() <= index::MAX_DATA
        })
        .take(index::MAX_DATA_HOLDERS)
        .map(|(h, d)| (h.clone(), d.to_string()))
        .collect();
    let theirs = now["font"].as_object().map(|f| index::FontNames {
        family: f["family"].as_str().unwrap_or("").to_owned(),
        style: f["style"].as_str().unwrap_or("").to_owned(),
        weight: f["weight"].as_u64().unwrap_or(400).min(1000) as u16,
    });
    // (A font the other campus has no names for keeps those its file here gave: they go
    // back to it with the next change sent.)
    e.font = match theirs {
        None if e.kind == "font" && !bytes => e.font.take(),
        theirs => theirs,
    };
    ix.put(e);
    if new {
        ix.note("added", id);
    } else {
        ix.note_with("changed", id, bytes.then(|| json!({"hash": true})));
    }
    match sha {
        Some(sha) if bytes => {
            l.fetch.insert(
                id.to_owned(),
                Fetch {
                    sha256: sha,
                    why: String::new(),
                },
            );
        }
        _ => {}
    }
}

/// A library path for a new item's file `name` in folder `folder` (the synced set's
/// name), free on disk and in the index. Never in the library's exports (an item there
/// would stay here): a set named so comes into `Exports (synced)`.
pub(super) fn new_path(ix: &Index, folder: &str, name: &str) -> String {
    // (As the library's own names: one every system can make, not hidden, not an indexed
    // folder's `@NAME`.)
    let clean = |s: &str| -> String {
        let s: String = s
            .chars()
            .map(|c| {
                if c.is_control()
                    || matches!(c, '/' | '\\' | ':' | '?' | '*' | '|' | '"' | '<' | '>')
                {
                    '_'
                } else {
                    c
                }
            })
            .take(120)
            .collect();
        let s = s
            .trim_start_matches(['.', '@', ' '])
            .trim_end_matches(['.', ' '])
            .to_owned();
        if s.is_empty() || !idn_common::fsutil::safe_name(&s) {
            "item".to_owned()
        } else {
            s
        }
    };
    let mut folder = clean(folder);
    if folder.eq_ignore_ascii_case(index::EXPORTS) {
        folder.push_str(" (synced)");
    }
    let name = clean(name);
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    (1..)
        .map(|n| match n {
            1 => format!("{folder}/{name}"),
            n => format!("{folder}/{stem} ({n}){ext}"),
        })
        .find(|p| ix.by_path(p).is_none() && ix.full(p).is_none_or(|f| !f.exists()))
        .expect("a free name")
}

/// The file `part` (checked: its SHA-256 is `sha`) put in place as item `id`'s file, a
/// font's names `font` as read from it (those the other campus sent kept when it reads
/// none). `Ok(false)`: the item has other bytes now (or is gone).
pub(super) fn place_file(
    ix: &mut Index,
    id: &str,
    sha: &str,
    part: &Path,
    font: Option<index::FontNames>,
) -> Result<bool, String> {
    let Some(e) = ix.items.get(id) else {
        return Ok(false);
    };
    if e.sha256.as_deref() != Some(sha) {
        return Ok(false);
    }
    if !ix.may_write(&e.path) {
        return Err(
            "its indexed folder is read-only to the library (its write switch is off)".into(),
        );
    }
    let to = ix.full(&e.path).ok_or("its folder is no longer indexed")?;
    if !e.away && to.is_file() {
        // New bytes for a file that is here: the bytes it had kept as a version, as a
        // replace made here keeps them. (Its SHA-256 is the new one's already: put by
        // for the moment, so the bytes here aren't taken for those.)
        let kind = e.kind.clone();
        ix.items.get_mut(id).expect("there").sha256 = None;
        if let Err(x) = ix.replace_file(id, part, sha, BY) {
            ix.items.get_mut(id).expect("there").sha256 = Some(sha.to_owned());
            return Err(x);
        }
        if kind == "font" && font.is_some() {
            ix.items.get_mut(id).expect("there").font = font;
        }
        ix.note_with("changed", id, Some(json!({"state": "local"})));
        return Ok(true);
    }
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d).map_err(|x| x.to_string())?;
    }
    // (A file open for playing can't be replaced on some systems: tried again later. On
    // another disk than the library's own folder, where a rename can't go: copied beside
    // it first, then renamed in.)
    if std::fs::rename(part, &to).is_err() {
        // (Hidden: a look at the folder meanwhile doesn't take it for a new file.)
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let beside = to.with_file_name(format!(".{name}.part"));
        let moved = std::fs::copy(part, &beside).and_then(|_| std::fs::rename(&beside, &to));
        if let Err(x) = moved {
            let _ = std::fs::remove_file(&beside);
            return Err(format!("{}: {x}", to.display()));
        }
        let _ = std::fs::remove_file(part);
    }
    let m = std::fs::metadata(&to).map_err(|x| x.to_string())?;
    let e = ix.items.get_mut(id).expect("there");
    e.size = m.len();
    e.mtime = index::mtime_of(&m);
    e.away = false;
    if e.kind == "font" && font.is_some() {
        e.font = font;
    }
    ix.note_with("changed", id, Some(json!({"state": "local"})));
    Ok(true)
}

/// Item `id` into the trash as another campus did (`into`: merged into that item, an
/// alias of it from now on). One whose file isn't here just leaves.
pub(super) fn trash(ix: &mut Index, id: &str, into: Option<&str>) -> Result<(), String> {
    let away = ix.items.get(id).is_some_and(|e| e.away);
    if away {
        ix.take(id);
        ix.note("removed", id);
    } else {
        ix.move_to_trash(id, BY, if into.is_some() { "merged" } else { "removed" })?;
    }
    if let Some(to) = into {
        if let Some(t) = ix.trash.get_mut(id) {
            t.merged = Some(json!({"into": to}));
        }
        for ids in ix.marks.values_mut() {
            if ids.remove(id) {
                ids.insert(to.to_owned());
            }
        }
        ix.put_alias(id, to);
    }
    Ok(())
}

/// Set `id` as `v` says ([`set_json`]); one new here goes at the top level, or under its
/// parent.
pub(super) fn put_set(ix: &mut Index, id: &str, v: &Value, top: &str) -> bool {
    let strings = |k: &str| -> Vec<String> {
        v[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().filter(|i| index::is_id(i)).map(str::to_owned))
            .collect()
    };
    let new = !ix.sets.contains_key(id);
    if new && ix.sets.len() >= index::MAX_SETS {
        idn_open_protocol::log::log(&format!(
            "library: sync: set {id} not taken in: the library has {} sets, the most it keeps",
            index::MAX_SETS
        ));
        return false;
    }
    let rev = ix.sets.get(id).map_or(0, |s| s.rev) + 1;
    let old = ix.sets.get(id).cloned();
    let parent = if id == top {
        None
    } else {
        v["parent"]
            .as_str()
            .filter(|i| index::is_id(i))
            .map(str::to_owned)
    };
    // (The limits a set made here keeps.)
    let items = strings("items");
    let deep = parent
        .as_deref()
        .is_some_and(|p| ix.set_depth(p) + 1 > index::MAX_SET_DEPTH);
    let entries: BTreeMap<String, index::SetEntry> = v["entries"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| index::is_id(k))
        .filter_map(|(k, e)| {
            let mut e = index::SetEntry::from_json(e)?;
            e.id.clone_from(k);
            // (Its count here: on from what it was when it differs.)
            let was = ix.sets.get(id).and_then(|s| s.entries.get(k));
            e.rev = match was {
                Some(w) if entry_json(w) == entry_json(&e) => w.rev,
                Some(w) => w.rev + 1,
                None => 1,
            };
            Some((k.clone(), e))
        })
        .collect();
    let folders: BTreeMap<String, index::SetFolder> = v["folders"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| index::is_id(k))
        .filter_map(|(k, f)| {
            let mut f = index::SetFolder::from_json(f)?;
            f.id.clone_from(k);
            Some((k.clone(), f))
        })
        .collect();
    let layout: BTreeMap<String, Vec<String>> = v["layout"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.is_empty() || index::is_id(k))
        .map(|(k, l)| {
            let ids = l
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().filter(|i| index::is_id(i)).map(str::to_owned))
                .collect();
            (k.clone(), ids)
        })
        .collect();
    if items.len() + entries.len() > index::MAX_SET_ITEMS
        || folders.len() > index::MAX_SET_FOLDERS
        || deep
    {
        idn_open_protocol::log::log(&format!(
            "library: sync: set {id} not taken in: more than {} items or {} levels deep",
            index::MAX_SET_ITEMS,
            index::MAX_SET_DEPTH
        ));
        return false;
    }
    ix.sets.insert(
        id.to_owned(),
        Set {
            id: id.to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            parent: parent.clone(),
            holder: v["holder"].as_str().map(str::to_owned),
            items,
            children: strings("children"),
            rights: index::Rights::from_json(&v["rights"]),
            rev,
            entries,
            folders,
            layout,
            // (A set of media items alone has no layout of its own to be newer.)
            layout_at: v["layout_at"].as_u64().unwrap_or(0),
            layout_by: old.as_ref().and_then(|o| o.layout_by.clone()),
            placed: times(&v["placed"]),
            ordered: times(&v["ordered"]),
        },
    );
    if let Some(s) = ix.sets.get_mut(id) {
        // (Whatever the place gave: every item, entry and folder once in the layout; a
        // layout given holds the items' order too.)
        if !v["layout"].is_null() {
            s.items_follow_layout();
        }
        s.settle();
    }
    // A set that was here: what changed of its entries and layout told as a change made
    // here tells it (an entry that came in beside one changed here too is among those
    // added, said as a conflict, for whoever picks). A new one is fetched whole.
    let told = old.as_ref().zip(ix.sets.get(id)).map(|(o, s)| {
        let added: Vec<String> = s
            .entries
            .keys()
            .filter(|k| !o.entries.contains_key(*k))
            .cloned()
            .collect();
        let removed: Vec<String> = o
            .entries
            .keys()
            .filter(|k| !s.entries.contains_key(*k))
            .cloned()
            .collect();
        let changed: Vec<String> = s
            .entries
            .iter()
            .filter(|(k, e)| o.entries.get(*k).is_some_and(|w| w != *e))
            .map(|(k, _)| k.clone())
            .collect();
        (added, removed, changed, crate::sets::layout_between(o, s))
    });
    if let Some((added, removed, changed, layout)) = told {
        if !(added.is_empty() && removed.is_empty() && changed.is_empty()) {
            ix.set_tell_entries(id, rev, &added, &removed, &changed);
        }
        if !layout.is_empty() {
            ix.set_tell_layout(id, rev, layout);
        }
    }
    if parent.is_none() && !ix.top_sets.iter().any(|t| t == id) {
        ix.top_sets.push(id.to_owned());
    }
    let what = if new { "made" } else { "synced" };
    ix.note_with("set_changed", id, Some(json!({"what": what, "rev": rev})));
    true
}

/// Whether item `id` is used here beyond synced set `top`: held in use here (a mark of
/// this campus's), in a set here outside `top`, or with an item attached to it that
/// `top`'s sync never agreed (one added here).
pub(super) fn used_here(ix: &Index, top: &str, l: &Link, id: &str) -> bool {
    ix.holders(id).iter().any(|h| !h.contains('@'))
        || ix.sets.values().any(|s| {
            (s.items.iter().any(|i| i == id)
                || s.entries.values().any(|e| e.item.as_deref() == Some(id)))
                && !under_top(ix, top, &s.id)
        })
        || ix
            .items
            .values()
            .any(|e| e.attached_to.as_deref() == Some(id) && !l.base.contains_key(&e.id))
}

/// Whether set `id` is synced set `top` or under it here.
pub(super) fn under_top(ix: &Index, top: &str, id: &str) -> bool {
    let mut at = id;
    for _ in 0..=index::MAX_SET_DEPTH {
        if at == top {
            return true;
        }
        match ix.sets.get(at).and_then(|s| s.parent.as_deref()) {
            Some(p) => at = p,
            None => return false,
        }
    }
    false
}

/// Each set of synced set `top`'s tree listed only under the parent it names (its
/// `parent`), worked out the same way at every campus: a set two campuses moved at once,
/// each under another set, merges to one parent, and the other no longer lists it. A set
/// is taken out of a list only when the parent it names is in the tree here (so it is
/// never left out of the tree); one its parent doesn't list goes at the end of that
/// parent's sets (several: in id order). Neither is listed at the top level, and the
/// synced top itself under no set. A set kept apart here is left as it is. Each parent
/// changed raises its `rev`, told as `order`. Whether anything changed.
pub(super) fn one_parent(ix: &mut Index, top: &str, l: &Link) -> bool {
    let tree: BTreeSet<String> = descendants(ix, top).into_iter().collect();
    let mut under: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, s) in ix.sets.iter() {
        if let Some(p) = s.parent.as_deref() {
            under.entry(p).or_default().push(id);
        }
    }
    // (Where set `c` belongs, when that is a set of the tree.)
    let named = |c: &str| {
        ix.sets
            .get(c)
            .and_then(|s| s.parent.as_deref())
            .filter(|q| tree.contains(*q))
    };
    let mut fix: Vec<(String, Vec<String>)> = Vec::new();
    for p in &tree {
        let Some(set) = ix.sets.get(p) else { continue };
        if kept_apart(ix, l, p) {
            continue;
        }
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut ch: Vec<String> = set
            .children
            .iter()
            .filter(|c| {
                seen.insert(c.as_str())
                    && (named(c.as_str()).is_none_or(|q| q == p.as_str()) || kept_apart(ix, l, c))
            })
            .cloned()
            .collect();
        for c in under.get(p.as_str()).into_iter().flatten() {
            if !ch.iter().any(|x| x.as_str() == *c) && !kept_apart(ix, l, c) {
                ch.push((*c).to_owned());
            }
        }
        if ch != set.children {
            fix.push((p.clone(), ch));
        }
    }
    // (The synced top at the top level: no set lists it.)
    if ix.sets.get(top).is_some_and(|t| t.parent.is_none()) {
        for (id, s) in ix.sets.iter() {
            if s.children.iter().any(|c| c == top) && !fix.iter().any(|(f, _)| f == id) {
                let ch = s.children.iter().filter(|c| *c != top).cloned().collect();
                fix.push((id.clone(), ch));
            }
        }
    }
    // (A set of the tree that names a parent in it is not at the top level.)
    let not_top: Vec<String> = ix
        .top_sets
        .iter()
        .filter(|t| *t != top && named(t.as_str()).is_some() && !kept_apart(ix, l, t))
        .cloned()
        .collect();
    let mut changed = !not_top.is_empty();
    ix.top_sets.retain(|t| !not_top.contains(t));
    for (p, ch) in fix {
        let Some((s, _)) = ix.sets.edit(&p) else {
            continue;
        };
        s.children.clone_from(&ch);
        s.rev += 1;
        let rev = s.rev;
        ix.note_with(
            "set_changed",
            &p,
            Some(json!({"what": "order", "rev": rev, "children": ch})),
        );
        changed = true;
    }
    changed
}

/// Set `id` deleted as another campus did (its items stay). Whether it was here.
pub(super) fn drop_set(ix: &mut Index, id: &str) -> bool {
    let Some(s) = ix.sets.remove(id) else {
        return false;
    };
    ix.top_sets.retain(|t| t != id);
    if let Some(p) = s.parent.and_then(|p| ix.sets.get_mut(&p)) {
        p.children.retain(|c| c != id);
    }
    ix.note_with(
        "set_changed",
        id,
        Some(json!({"what": "deleted", "rev": s.rev + 1})),
    );
    true
}

/// Keeps set state `v` in set `id`'s few last states.
pub(super) fn remember(l: &mut Link, id: &str, v: &Value) {
    let h = l.hist.entry(id.to_owned()).or_default();
    if !h.contains(v) {
        h.push_back(v.clone());
        // (Of a large set fewer are kept: each is the whole set.)
        let most = if encode(v).len() > HIST_LARGE { 2 } else { 8 };
        while h.len() > most {
            h.pop_front();
        }
    }
}
