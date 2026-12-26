//! The screens' logos and slideshows: where their files may be, and looking for them without
//! waiting for a disk that doesn't answer.

use super::*;

/// How long the screens wait for a look at their files. One that takes longer (a share that
/// stopped answering) goes on by itself, and what it finds is used at the next look after it.
const LOOK_WAIT: Duration = Duration::from_millis(500);
/// How long an answer that came after [`LOOK_WAIT`] is kept for the next look (every
/// [`RESOLVE_EVERY`] while its screen runs): later it may no longer be so.
const LATE_KEPT: Duration = Duration::from_secs(10);

/// What a look found, and when: a file's or folder's full path, empty when it isn't there or
/// may not be shown; `None` when there is no telling (its share fails, or isn't mounted).
type Found = (Instant, Option<String>);

/// The folders the screens' files may be in, and the looks at them under way.
pub(super) struct Files {
    dir: PathBuf,
    /// The machine's media folder, once it is known ([`Service::set_media`]).
    media: Mutex<Option<PathBuf>>,
    /// By the name looked for, as in [`names`]: `None` while its thread looks (one a name,
    /// however long it hangs), then what it found, until it is taken.
    looks: Mutex<BTreeMap<String, Option<Found>>>,
    answered: Condvar,
    /// [`LOOK_WAIT`], in ms.
    pub(super) wait_ms: AtomicU64,
    /// Called before each look for a logo's or slideshow's files on the disk.
    #[cfg(test)]
    pub(super) on_look: Mutex<Option<tests::OnLook>>,
}

/// `logo.png`, `logo.jpg` or `logo.jpeg` in `dir`, if there: its full path. One that is a
/// link out of `roots` isn't taken, as a logo given by name isn't (it was followed, to any
/// file of this machine).
fn logo_in(dir: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    ["logo.png", "logo.jpg", "logo.jpeg"]
        .iter()
        .find_map(|n| idn_common::fsutil::file_inside(roots, Path::new(n), Some(dir)))
}

/// `p` with its `.` and `..` worked out by name alone, the disk not looked at.
fn lexical(p: &Path) -> PathBuf {
    use std::path::Component as C;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            C::CurDir => {}
            C::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// The logo in `s`, as named; empty: the site's.
fn logo_of(s: &Settings) -> &str {
    s.fallback.logo.trim()
}

/// The slideshow's folder in `s`, as named; empty: none.
fn slides_of(s: &Settings) -> &str {
    s.fallback.slideshow.trim()
}

/// What is looked for to resolve `s`: its logo (an empty name: the site's logo) and its
/// slideshow's folder.
pub(super) fn names(s: &Settings) -> Vec<String> {
    let slides = Some(slides_of(s)).filter(|p| !p.is_empty());
    [Some(logo_of(s)), slides]
        .into_iter()
        .flatten()
        .map(str::to_owned)
        .collect()
}

/// The settings `given` as the screen's process gets them, with what was `found` for their
/// [`names`]: the logo (or the site's) and the slideshow's folder as full paths. One whose
/// look hasn't answered, or couldn't tell, stays what the running screen has (`was`) while its name is the
/// same, else it is as one that isn't there.
pub(super) fn resolved(
    given: &Settings,
    found: &BTreeMap<String, String>,
    was: Option<&Resolved>,
) -> Settings {
    let path = |of: fn(&Settings) -> &str| -> String {
        found.get(of(given)).cloned().unwrap_or_else(|| {
            was.filter(|(before, _, _)| of(before) == of(given))
                .map(|(_, _, out)| of(out).to_owned())
                .unwrap_or_default()
        })
    };
    let mut s = given.clone();
    // (The TV's adapter is the service's: not the process's.)
    s.cec.clear();
    s.fallback.logo = path(logo_of);
    if !slides_of(given).is_empty() {
        s.fallback.slideshow = path(slides_of);
    }
    s
}

impl Files {
    pub(super) fn new(dir: &Path, media: Option<PathBuf>) -> Arc<Files> {
        Arc::new(Files {
            dir: dir.to_owned(),
            media: Mutex::new(media),
            looks: Mutex::default(),
            answered: Condvar::new(),
            wait_ms: AtomicU64::new(LOOK_WAIT.as_millis() as u64),
            #[cfg(test)]
            on_look: Mutex::default(),
        })
    }

    /// The media folder now.
    fn media(&self) -> Option<PathBuf> {
        self.media.lock_ok().clone()
    }

    /// The folders the screens' files may be in: the state folder and the media folder.
    fn roots(&self) -> Vec<PathBuf> {
        [Some(self.dir.clone()), self.media()]
            .into_iter()
            .flatten()
            .collect()
    }

    /// The media folder is `media` from now on; what was found with the one before isn't
    /// used any more.
    pub(super) fn set_media(&self, media: Option<PathBuf>) {
        *self.media.lock_ok() = media;
        self.looks.lock_ok().retain(|_, l| l.is_none());
    }

    /// What is there now for each of `names`, by name: a name whose look has no answer in
    /// [`LOOK_WAIT`], or a disk that couldn't tell, is left out. Each is looked for on a thread of its own; one still
    /// looking from before isn't waited for again, nor is a second one started beside it.
    pub(super) fn look(self: &Arc<Self>, names: &BTreeSet<String>) -> BTreeMap<String, String> {
        let mut looks = self.looks.lock_ok();
        looks.retain(|_, l| l.as_ref().is_none_or(|(at, _)| at.elapsed() < LATE_KEPT));
        let mut asked: Vec<&String> = Vec::new();
        for name in names {
            // (Still looking, or an answer that came late: taken below.)
            if looks.contains_key(name) {
                continue;
            }
            let (files, n) = (self.clone(), name.clone());
            let started = std::thread::Builder::new()
                .name("idn-display-look".into())
                .spawn(move || {
                    let path = files.find(&n);
                    files
                        .looks
                        .lock_ok()
                        .insert(n, Some((Instant::now(), path)));
                    files.answered.notify_all();
                });
            // (Its answer waits for the lock held here.)
            if started.is_ok() {
                looks.insert(name.clone(), None);
                asked.push(name);
            }
        }
        let wait = Duration::from_millis(self.wait_ms.load(Ordering::Relaxed));
        let (mut looks, _) = self
            .answered
            .wait_timeout_while(looks, wait, |l| {
                asked.iter().any(|n| matches!(l.get(*n), Some(None)))
            })
            .unwrap_or_else(|e| e.into_inner());
        let mut found = BTreeMap::new();
        for name in names {
            if matches!(looks.get(name), Some(Some(_)))
                && let Some((_, Some(path))) = looks.remove(name).flatten()
            {
                found.insert(name.clone(), path);
            }
        }
        found
    }

    /// The full path of `name` as in [`names`], empty when there is none to show; `None`
    /// when there is no telling ([`Files::away`]: a share that failed took the logo off the
    /// screens, just when the fallback was wanted).
    pub(crate) fn find(&self, name: &str) -> Option<String> {
        let path = if name.is_empty() {
            self.looking();
            let roots = self.roots();
            self.media()
                .and_then(|m| logo_in(&m, &roots))
                .or_else(|| logo_in(&self.dir, &roots))
        } else {
            self.allowed(name).ok()
        };
        match path {
            Some(p) => Some(p.display().to_string()),
            None if self.away(name) => None,
            None => Some(String::new()),
        }
    }

    /// Whether `name`, not found, may only be out of reach: the disk fails in another way
    /// than "not there", or the media folder it is in is itself missing or empty (a share
    /// not mounted now).
    fn away(&self, name: &str) -> bool {
        let media = self.media();
        let base = media.as_deref().unwrap_or(&self.dir);
        let path = base.join(name);
        // (A network path outside isn't touched.)
        if !path.starts_with(base) && idn_common::fsutil::on_network(&path) {
            return false;
        }
        use std::io::ErrorKind as K;
        let missing = |k: K| matches!(k, K::NotFound | K::NotADirectory);
        if std::fs::metadata(&path).is_err_and(|e| !missing(e.kind())) {
            return true;
        }
        path.starts_with(base)
            && !path
                .try_exists()
                .is_ok_and(|there| there && !name.is_empty())
            && media
                .as_deref()
                .is_some_and(|m| std::fs::read_dir(m).map_or(true, |mut l| l.next().is_none()))
    }

    /// `path` if it is inside the state folder or the media folder (a logo or a slide:
    /// no other file of this machine may be shown, or read back as a thumbnail).
    /// (Looks at the disk: never with the service's `inner` held.)
    /// A logo is a file, a slideshow a folder: either is taken (
    /// the shared check, `idn_common::fsutil`). Relative paths are in the
    /// media folder (the state folder without one).
    pub(super) fn allowed(&self, path: &str) -> Result<PathBuf, String> {
        use idn_common::fsutil::{dir_inside, file_inside};
        self.looking();
        let media = self.media();
        let base = media.as_deref().unwrap_or(&self.dir);
        let given = Path::new(path.trim());
        let roots = self.roots();
        if let Some(real) =
            file_inside(&roots, given, Some(base)).or_else(|| dir_inside(&roots, given, Some(base)))
        {
            return Ok(real);
        }
        // Outside the folders by its name: one answer, whatever is there or isn't, and
        // without the folders' own paths (it was the system's error for a file that isn't
        // there and another for one that is: whoever may change a screen could ask which
        // files this machine has).
        let p = lexical(&base.join(given));
        let inside = roots.iter().any(|r| p.starts_with(lexical(r)));
        // (A network path isn't touched even for the message.)
        if inside
            && !idn_common::fsutil::on_network(&p)
            && let Err(e) = p.canonicalize()
        {
            return Err(format!("{}: {e}", given.display()));
        }
        Err(format!(
            "{}: not in the media folder or the screens' own folder",
            given.display()
        ))
    }

    /// How many looks have no answer yet.
    #[cfg(test)]
    pub(super) fn looks_under_way(&self) -> usize {
        self.looks
            .lock_ok()
            .values()
            .filter(|l| l.is_none())
            .count()
    }

    /// Tells the tests that the disk is about to be looked at.
    fn looking(&self) {
        #[cfg(test)]
        {
            let look = self.on_look.lock_ok().clone();
            if let Some(look) = look {
                look();
            }
        }
    }
}
