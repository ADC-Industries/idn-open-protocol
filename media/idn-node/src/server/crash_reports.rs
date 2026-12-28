//! Crash reports and log snapshots, kept and sent to the Site Manager.

use super::alerts::{OverLink, Way};
use super::requests::Req;
use super::*;
use std::collections::BTreeSet;

/// How often the crash reports' folder is looked at for reports not sent yet (a report
/// kept here is looked for at once).
const LOOK_EVERY: Duration = Duration::from_secs(60);
/// Crash reports sent at most at one pass.
const AT_ONCE: usize = 20;
/// The most of one report that is sent: of a longer one its end.
const SENT_BYTES: u64 = 256 << 10;

/// The crash reports on their way to the Site Manager.
pub(super) struct Outgoing {
    /// Those sent since the start (by name), and when.
    sent: BTreeMap<String, Instant>,
    /// Those the Site Manager answered for over the link: never sent again.
    taken: BTreeSet<String>,
    /// When the folder was last looked at with nothing left to send.
    looked: Option<Instant>,
    /// Those of the last day go again: the connection is a new one, and the last may have
    /// dropped them.
    again: bool,
    /// Whether a `.sent` that couldn't be written was said.
    mark_said: bool,
    link: OverLink,
}

impl Default for Outgoing {
    fn default() -> Self {
        Outgoing {
            sent: BTreeMap::new(),
            taken: BTreeSet::new(),
            looked: None,
            again: false,
            mark_said: false,
            link: OverLink::of("crash reports"),
        }
    }
}

impl Outgoing {
    /// The way to the Site Manager is a new one: the folder is looked at at the next
    /// [`send`](Self::send), nothing of the last way's tries left. Said as it comes, also
    /// while there is no certificate yet to send with. (Told with the sending only, a link up
    /// before the certificate was new to nobody: the reports waited out the last link's
    /// tries, and those the last connection may have dropped stayed so.)
    pub(super) fn new_way(&mut self) {
        self.again = true;
        self.looked = None;
        self.link = OverLink::of("crash reports");
    }

    /// While `core` has a `way` to the Site Manager: the folder looked at when the way is new,
    /// when a report was kept, and every minute, and what is to go given to `send`, oldest
    /// first. `send` says whether one is done with; one that
    /// isn't stays, with those behind it, for a later look: soon, or when the tries over the
    /// link it is given say so.
    pub(super) fn send(
        &mut self,
        core: &NodeCore,
        way: Way,
        mut send: impl FnMut(&Element, &mut OverLink) -> bool,
    ) {
        if !self.link.may_try(Instant::now()) {
            return;
        }
        if !core.crash_kept() && self.looked.is_some_and(|t| t.elapsed() < LOOK_EVERY) {
            return;
        }
        self.looked = None;
        let batch = core.crashes_to_send(self.again, &self.sent);
        let full = batch.len() >= AT_ONCE;
        for p in batch {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_owned();
            if self.taken.contains(&name) {
                continue;
            }
            if !send(&message(&p, &name), &mut self.link) {
                return;
            }
            if way == Way::Link {
                self.taken.insert(name.clone());
            }
            self.sent.insert(name, Instant::now());
            if let Err(err) = std::fs::write(p.with_extension("sent"), b"")
                && !std::mem::replace(&mut self.mark_said, true)
            {
                core.log(&format!(
                    "crash reports: can't mark {} as sent ({err}); kept as sent in memory",
                    p.display()
                ));
            }
        }
        self.again = false;
        // (A full batch: the rest at the next pass.)
        self.looked = (!full).then(Instant::now);
    }
}

/// The report `name` at `p` as it is sent.
fn message(p: &Path, name: &str) -> Element {
    let text = idn_open_protocol::diag::tail(p, SENT_BYTES)
        .map(|t| t.0)
        .unwrap_or_default();
    // crash-<program>-<date>-<time>-<pid>.txt: a program's name has hyphens.
    let app = name
        .trim_start_matches("crash-")
        .trim_end_matches(".txt")
        .rsplitn(4, '-')
        .nth(3)
        .unwrap_or("");
    Element::new("idn_node_crash")
        .with_attr("name", name)
        .with_attr("app", app)
        .with_text(&text)
}

impl NodeCore {
    /// Keeps a program's crash report (`name` as the program made it), once.
    pub(super) fn keep_crash(&self, name: &str, app: &str, text: &str) -> io::Result<()> {
        let ok = name.starts_with("crash-")
            && name.ends_with(".txt")
            && name.len() < 120
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !ok {
            return Err(idn_common::err::invalid_input("crash: a bad name"));
        }
        let dir = self.crashes_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(name);
        if !path.exists() {
            // (Whole or not at all: half a report, there already, was never written again.)
            idn_common::fsutil::write_atomic(&path, text.as_bytes())?;
            // Noted with the site active now: it goes to that site (§N.43.1).
            self.crash_site(&path);
            self.log(&format!(
                "{app} crashed: report {name} kept for the Site Manager"
            ));
            self.crash_kept.store(true, Ordering::Relaxed);
        }
        // At most the newest 200, by when they were written (by name, the alphabetically
        // first programs' went first, a new report deleted at once).
        let mut all: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)?
            .flatten()
            .map(|e| {
                let at = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (at, e.path())
            })
            .collect();
        all.sort();
        let all: Vec<PathBuf> = all.into_iter().map(|(_, p)| p).collect();
        let extra = all
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "txt"))
            .count()
            .saturating_sub(200);
        for p in all
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "txt"))
            .take(extra)
        {
            let _ = std::fs::remove_file(p);
            let _ = std::fs::remove_file(p.with_extension("sent"));
            let _ = std::fs::remove_file(p.with_extension("site"));
        }
        Ok(())
    }

    /// Whether a crash report was kept since the last call.
    pub(super) fn crash_kept(&self) -> bool {
        self.crash_kept.swap(false, Ordering::Relaxed)
    }

    /// Crash reports not yet sent to the Site Manager (`all`: also those sent in the last
    /// day, sent again on a new connection in case the last one dropped them). `sent`:
    /// those sent since the Node started, by name, with when (a report whose `.sent`
    /// couldn't be written is not sent again at each look).
    pub(super) fn crashes_to_send(
        &self,
        all: bool,
        sent: &BTreeMap<String, Instant>,
    ) -> Vec<PathBuf> {
        let active = self.active_site_id();
        let mut v: Vec<PathBuf> = std::fs::read_dir(self.crashes_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "txt"))
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                to_send(all, sent.get(name).copied(), &p.with_extension("sent"))
            })
            // To the site that was active when it was written (§N.43.1); one written in no
            // site to the next one.
            .filter(|p| {
                let site = self.crash_site(p);
                site == NO_SITE || site == active
            })
            .collect();
        v.sort();
        v.truncate(AT_ONCE);
        v
    }

    /// The active site's id, [`NO_SITE`] when none (or not known yet).
    fn active_site_id(&self) -> String {
        self.settings()
            .site
            .map(|slot| self.record(&slot).id)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| NO_SITE.to_owned())
    }

    /// The site a crash report belongs to: noted beside it (`.site`) the first time the
    /// Node sees it, as the site active then.
    fn crash_site(&self, p: &std::path::Path) -> String {
        let tag = p.with_extension("site");
        // (An empty one, left by a write cut short, is none: its report went to no site.)
        if let Ok(t) = std::fs::read_to_string(&tag)
            && !t.trim().is_empty()
        {
            return t.trim().to_owned();
        }
        let id = self.active_site_id();
        let _ = idn_common::fsutil::write_atomic(&tag, id.as_bytes());
        id
    }

    /// Notes the active site beside every crash report not noted yet (at the start, and
    /// before a switch), so each goes to the site it was written in. (A report kept while
    /// the Node runs is noted as it is kept: [`NodeCore::keep_crash`].)
    pub(super) fn tag_crashes(&self) {
        for e in std::fs::read_dir(self.crashes_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = e.path();
            if p.extension().is_some_and(|e| e == "txt") {
                self.crash_site(&p);
            }
        }
    }

    /// This machine's logs for the Site Manager (§N.16): the Node's own and each program's
    /// that told it where its log is, the newest part of each (256 KB; 600 KB in all,
    /// under the trust messages' 1 MiB).
    pub(super) fn log_snapshot(&self) -> Vec<Element> {
        let own = idn_open_protocol::diag::current();
        // Checked again now, as they are (the file or its folder made a link to the
        // Node's key since it was named: read with the Node's rights).
        let programs: Vec<(String, PathBuf)> = self
            .log_files()
            .into_iter()
            .filter(|(_, p)| self.still_a_program_log(p))
            .collect();
        let files = snapshot_order(own.clone(), programs);
        let mut left: u64 = 600 << 10;
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for (app, path) in files {
            if !seen.insert(path.clone()) || left == 0 {
                continue;
            }
            // On Windows a program's log only with its account known (the Node's own
            // apart).
            let mine = own.as_ref().is_some_and(|(_, p)| *p == path);
            if cfg!(windows) && !mine && self.log_owner(&path).is_none() {
                continue;
            }
            let e = Element::new("log")
                .with_attr("app", &app)
                .with_attr("path", &path.display().to_string());
            out.push(
                match idn_open_protocol::diag::tail_owned(
                    &path,
                    left.min(256 << 10),
                    self.log_owner(&path).as_ref(),
                ) {
                    Ok((text, cut)) => {
                        left = left.saturating_sub(text.len() as u64);
                        e.with_attr("cut", if cut { "true" } else { "false" })
                            .with_text(&text)
                    }
                    Err(err) => e.with_attr("error", &err.to_string()),
                },
            );
        }
        out
    }

    /// A program's crash report (§N.16): kept, and passed on to the site.
    pub(super) fn req_crash(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        match self.keep_crash(
            m.attr("name").unwrap_or(""),
            m.attr("app").unwrap_or(""),
            &m.text,
        ) {
            Ok(()) => rq.ok(),
            Err(e) => rq.refused(e),
        }
    }
}

/// The order a log snapshot reads the logs in, each taking from what is left of its
/// budget: the Node's own first (it was read last, and three large program logs left it
/// nothing), then the programs', the last to name its log first.
fn snapshot_order(
    own: Option<(String, PathBuf)>,
    programs: Vec<(String, PathBuf)>,
) -> Vec<(String, PathBuf)> {
    own.into_iter().chain(programs.into_iter().rev()).collect()
}

/// A crash report's site when it was written in none.
const NO_SITE: &str = "none";

/// A day: reports sent within it are sent again on a new connection.
const RESEND_WITHIN: Duration = Duration::from_secs(86_400);

/// Whether a report is to be sent: never sent (no `.sent` file, not sent since the Node
/// started); with `all`, also one sent within the last day.
fn to_send(all: bool, sent_here: Option<Instant>, sent_file: &Path) -> bool {
    let file = || std::fs::metadata(sent_file).and_then(|m| m.modified());
    if !all {
        return sent_here.is_none() && !sent_file.exists();
    }
    match sent_here {
        Some(t) => t.elapsed() < RESEND_WITHIN,
        None => match file() {
            Ok(t) => t.elapsed().is_ok_and(|d| d < RESEND_WITHIN),
            Err(_) => true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Node's own log is read first, so programs' large logs can't use up the
    /// snapshot's budget before it.
    #[test]
    fn a_log_snapshot_reads_the_nodes_own_log_first() {
        let f = |a: &str| (a.to_owned(), PathBuf::from(format!("/logs/{a}.log")));
        let order = snapshot_order(
            Some(f("idn-node")),
            vec![f("switcher"), f("mixer"), f("aoip")],
        );
        assert_eq!(
            order.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(),
            ["idn-node", "aoip", "mixer", "switcher"]
        );
        assert_eq!(snapshot_order(None, vec![f("mixer")]), [f("mixer")]);
    }

    /// A report whose note of its site was cut short (an empty file) is sent all the same.
    #[test]
    fn a_report_with_an_empty_site_note_is_sent() {
        let dir = idn_common::testing::TempDir::new("idn-node-crash-empty-note");
        let mut s = Settings::defaults();
        s.auto_site = false;
        s.save(&dir.join(SETTINGS_FILE)).unwrap();
        let core = NodeCore::start(dir.path()).unwrap();
        core.keep_crash("crash-x-20260102-101010-1.txt", "x", "it crashed")
            .unwrap();
        let note = core.crashes_dir().join("crash-x-20260102-101010-1.site");
        std::fs::write(&note, b"").unwrap();
        assert_eq!(core.crashes_to_send(false, &BTreeMap::new()).len(), 1);
        assert_eq!(std::fs::read_to_string(&note).unwrap(), NO_SITE);
    }

    /// Over the link a report is done with once the Site Manager answered for it: one it
    /// doesn't take stays, and is tried again after a while or on a new link, and nothing
    /// is sent twice there. Over the trust connection, which answers nothing, those of the
    /// last day go again on the next connection.
    #[test]
    fn a_report_goes_over_the_link_until_it_is_taken() {
        use idn_link::wire;
        let dir = idn_common::testing::TempDir::new("idn-node-crash-link");
        let mut s = Settings::defaults();
        s.auto_site = false;
        s.save(&dir.join(SETTINGS_FILE)).unwrap();
        let core = NodeCore::start(dir.path()).unwrap();
        let name = "crash-idn-mixer-20260102-101010-1.txt";
        core.keep_crash(name, "idn-mixer", &"x".repeat(300 << 10))
            .unwrap();
        let mut out = Outgoing::default();
        let look = |out: &mut Outgoing, way, new, status: u8| {
            let mut went = 0;
            if new {
                out.new_way();
            }
            out.send(&core, way, |m, tries| {
                assert_eq!(m.attr("name"), Some(name));
                assert_eq!(m.attr("app"), Some("idn-mixer"));
                assert_eq!(m.text.len() as u64, SENT_BYTES);
                went += 1;
                way == Way::Trust
                    || tries.answered(Ok((status, Vec::new())), Instant::now(), |_| ())
            });
            went
        };
        // An older Site Manager: kept, and not tried again on this link soon.
        assert_eq!(look(&mut out, Way::Link, true, wire::ST_UNKNOWN), 1);
        assert_eq!(look(&mut out, Way::Link, false, wire::ST_OK), 0);
        assert_eq!(core.crashes_to_send(false, &out.sent).len(), 1);
        // A new link: taken, and not sent again on another.
        assert_eq!(look(&mut out, Way::Link, true, wire::ST_OK), 1);
        assert!(core.crashes_to_send(false, &BTreeMap::new()).is_empty());
        assert_eq!(look(&mut out, Way::Link, true, wire::ST_OK), 0);
        assert_eq!(look(&mut out, Way::Trust, true, wire::ST_OK), 0);
        // (As after a restart of the Node: the `.sent` is of today.)
        let mut out = Outgoing::default();
        assert_eq!(look(&mut out, Way::Trust, true, wire::ST_OK), 1);
        assert_eq!(look(&mut out, Way::Trust, false, wire::ST_OK), 0);
        assert_eq!(look(&mut out, Way::Trust, true, wire::ST_OK), 1);
    }

    /// A new link that comes up while there is no certificate yet to send with (joined again
    /// after a revocation): once there is one, a report the last link's Site Manager didn't
    /// know goes at once, and so does one the last trust connection may have dropped.
    #[test]
    fn a_link_up_before_the_certificate_is_a_new_one_once_there_is_one() {
        use idn_link::wire;
        let dir = idn_common::testing::TempDir::new("idn-node-crash-link-first");
        let mut s = Settings::defaults();
        s.auto_site = false;
        s.save(&dir.join(SETTINGS_FILE)).unwrap();
        let core = NodeCore::start(dir.path()).unwrap();
        core.keep_crash("crash-x-20260102-101010-1.txt", "x", "it crashed")
            .unwrap();
        let look = |out: &mut Outgoing, way, status: u8| {
            let mut went = 0;
            out.send(&core, way, |_, tries| {
                went += 1;
                way == Way::Trust
                    || tries.answered(Ok((status, Vec::new())), Instant::now(), |_| ())
            });
            went
        };
        let mut out = Outgoing::default();
        out.new_way();
        assert_eq!(look(&mut out, Way::Link, wire::ST_UNKNOWN), 1);
        assert_eq!(look(&mut out, Way::Link, wire::ST_OK), 0, "left alone");
        // (Nothing sent at the look that found the link new.)
        out.new_way();
        assert_eq!(look(&mut out, Way::Trust, wire::ST_OK), 1);
        assert_eq!(look(&mut out, Way::Link, wire::ST_OK), 0, "sent");
        out.new_way();
        assert_eq!(look(&mut out, Way::Link, wire::ST_OK), 1, "again");
    }

    /// A report sent since the start is not sent again at the next look, even with its
    /// `.sent` file missing (it couldn't be written); on a new connection it is, within
    /// the day.
    #[test]
    fn a_report_sent_is_not_sent_at_each_look() {
        let dir = std::env::temp_dir().join(format!("idn-crash-send-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sent_file = dir.join("crash-x-20261127-101010-1.sent");
        let _ = std::fs::remove_file(&sent_file);
        assert!(to_send(false, None, &sent_file));
        assert!(!to_send(false, Some(Instant::now()), &sent_file));
        assert!(to_send(true, Some(Instant::now()), &sent_file));
        std::fs::write(&sent_file, b"").unwrap();
        assert!(!to_send(false, None, &sent_file));
        assert!(to_send(true, None, &sent_file));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
