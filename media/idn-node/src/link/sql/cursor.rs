//! A cursor query's place: its file, one run at a time, and the furthest row sent.

use super::*;

pub(super) fn safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The cursor file of the query `name`: its name made safe, and a short hash of the name
/// as given, as names that differ only in what [`safe`] replaces ("loads.a", "loads_a")
/// read and wrote one file (bug run 2026-12).
pub(super) fn cursor_file(name: &str) -> String {
    let h = idn_open_protocol::hash::sha256(name.as_bytes());
    format!(
        "cursor-{}-{}.json",
        safe(name),
        data_encoding::HEXLOWER.encode(&h[..4])
    )
}

pub(super) fn rand_u64() -> u64 {
    u64::from_le_bytes(idn_open_protocol::random::secure_random())
}

#[derive(Serialize, Deserialize)]
struct CursorFile {
    columns: Vec<String>,
    values: Vec<Json>,
}

/// Where the cursor is: from its file, else (none yet, or the query's cursor columns
/// changed) from the query's start. A file that is there but can't be read is an error:
/// starting over sent the whole history again, and the next save wrote over where it
/// really was (bug review 3).
pub(super) fn load_cursor(path: &Path, q: &Query) -> Result<Vec<Json>, String> {
    let start = || {
        if q.start.len() == q.cursor.len() {
            q.start.clone()
        } else {
            vec![Json::Null; q.cursor.len()]
        }
    };
    let b = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(start()),
        Err(e) => return Err(format!("its cursor ({}): {e}", path.display())),
    };
    match serde_json::from_slice::<CursorFile>(&b) {
        Ok(c) if c.columns == q.cursor => Ok(c.values),
        Ok(_) => Ok(start()),
        Err(e) => Err(format!(
            "its cursor ({}) can't be read: {e}",
            path.display()
        )),
    }
}

pub(super) fn save_cursor(path: &Path, q: &Query, values: &[Json]) -> io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let f = CursorFile {
        columns: q.cursor.clone(),
        values: values.to_vec(),
    };
    idn_common::fsutil::write_atomic(path, &serde_json::to_vec(&f).unwrap_or_default())
}

/// A cursor's run in progress (in this process), by its file. The Node's SQL module only;
/// keyed by the file, which is in a Node's own state folder, so Nodes in one process (a
/// test's, fake machines) never hold up each other's.
pub(super) struct CursorRun(PathBuf);

static CURSOR_RUNS: std::sync::LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

impl CursorRun {
    pub(super) fn take(file: &Path) -> Option<CursorRun> {
        CURSOR_RUNS
            .lock_ok()
            .insert(file.to_path_buf())
            .then(|| CursorRun(file.to_path_buf()))
    }
}

impl Drop for CursorRun {
    fn drop(&mut self) {
        CURSOR_RUNS.lock_ok().remove(&self.0);
    }
}

/// Two cursors compared column by column: numbers as numbers, text as text (ISO times
/// sort so).
fn cmp_cursor(a: &[Json], b: &[Json]) -> std::cmp::Ordering {
    fn cmp(a: &Json, b: &Json) -> std::cmp::Ordering {
        use std::cmp::Ordering::Equal;
        match (a, b) {
            (Json::Number(x), Json::Number(y)) => {
                x.as_f64().partial_cmp(&y.as_f64()).unwrap_or(Equal)
            }
            (Json::String(x), Json::String(y)) => x.cmp(y),
            (Json::Null, Json::Null) => Equal,
            (Json::Null, _) => std::cmp::Ordering::Less,
            (_, Json::Null) => std::cmp::Ordering::Greater,
            _ => Equal,
        }
    }
    a.iter()
        .zip(b)
        .map(|(x, y)| cmp(x, y))
        .find(|o| o.is_ne())
        .unwrap_or(std::cmp::Ordering::Equal)
}

/// The furthest cursor among all the rows of `items` (each item's lines, or the item
/// itself), compared as [`cmp_cursor`] does. `None` with no items.
pub(super) fn furthest_cursor(items: &[Json], q: &Query) -> Option<Vec<Json>> {
    let mut best: Option<Vec<Json>> = None;
    for c in row_cursors(items, q) {
        if best.as_ref().is_none_or(|b| cmp_cursor(&c, b).is_gt()) {
            best = Some(c);
        }
    }
    best
}

/// The cursor to save after each chunk of a run (`parts`, sent in order): the furthest
/// row sent so far, but only when every row still to come is after it; else none (the
/// cursor stays). Groups come in the order they first appear, so with groups interleaved
/// a chunk can hold rows after a later chunk's (ticket 1's lines 1 and 3, then ticket 2's
/// line 2): saving past them lost them when the later chunk wasn't stored (bug run
/// 2026-12). The last chunk's is the furthest row of all (deep bug run 2026-11-09).
pub(super) fn chunk_cursors(parts: &[Vec<Json>], q: &Query) -> Vec<Option<Vec<Json>>> {
    // The first row still to come after each chunk.
    let mut first_after: Vec<Option<Vec<Json>>> = vec![None; parts.len()];
    let mut first: Option<Vec<Json>> = None;
    for (i, p) in parts.iter().enumerate().rev() {
        first_after[i] = first.clone();
        for c in row_cursors(p, q) {
            if first.as_ref().is_none_or(|f| cmp_cursor(&c, f).is_lt()) {
                first = Some(c);
            }
        }
    }
    let mut sent: Option<Vec<Json>> = None;
    parts
        .iter()
        .zip(first_after)
        .map(|(p, after)| {
            if let Some(c) = furthest_cursor(p, q)
                && sent.as_ref().is_none_or(|s| cmp_cursor(&c, s).is_gt())
            {
                sent = Some(c);
            }
            sent.clone()
                .filter(|s| after.as_ref().is_none_or(|a| cmp_cursor(a, s).is_gt()))
        })
        .collect()
}

/// The cursor of each row of `items` (each item's lines, or the item itself).
fn row_cursors(items: &[Json], q: &Query) -> Vec<Vec<Json>> {
    let mut out = Vec::new();
    for it in items {
        let Some(o) = it.as_object() else { continue };
        let lines: Vec<&Map<String, Json>> = o
            .get("lines")
            .and_then(|l| l.as_array())
            .map(|l| l.iter().filter_map(|x| x.as_object()).collect())
            .unwrap_or_default();
        let rows: Vec<Option<&Map<String, Json>>> = if lines.is_empty() {
            vec![None]
        } else {
            lines.into_iter().map(Some).collect()
        };
        for line in rows {
            let c: Vec<Json> = q
                .cursor
                .iter()
                .map(|k| {
                    o.get(k)
                        .or_else(|| line.and_then(|l| l.get(k)))
                        .cloned()
                        .unwrap_or(Json::Null)
                })
                .collect();
            out.push(c);
        }
    }
    out
}

/// The cursor columns' values in the chunk's last item (its last line, if grouped and the
/// columns are line columns). (Not the cursor to save: [`chunk_cursors`].)
#[cfg(test)]
pub(super) fn last_cursor(chunk: &[Json], q: &Query) -> Option<Vec<Json>> {
    let it = chunk.last()?.as_object()?;
    let line = it
        .get("lines")
        .and_then(|l| l.as_array())
        .and_then(|l| l.last())
        .and_then(|l| l.as_object());
    Some(
        q.cursor
            .iter()
            .map(|c| {
                it.get(c)
                    .or_else(|| line.and_then(|l| l.get(c)))
                    .cloned()
                    .unwrap_or(Json::Null)
            })
            .collect(),
    )
}
