//! Changes of titles and lists whose files don't answer in time (a disk that wakes up, a share
//! whose server is gone): the command that made one says that it waits, its files are read on a
//! thread of the change's own, and it is made once they are. The newest change of an input is
//! the one made: another of it, made meanwhile or waiting too, takes its place.

use super::media::NOT_WAITED_FOR;
use super::*;
use crate::engine::TitlePictures;
use crate::title::Title;
use std::collections::BTreeMap;

/// What an input is changed to.
#[derive(Clone)]
pub(super) enum Change {
    /// A title's layers, as a whole.
    Title(Box<Title>),
    /// A list's items, as given.
    #[cfg(feature = "ffmpeg")]
    List(Value),
}

/// What was read for one.
enum Read {
    Title(TitlePictures),
    #[cfg(feature = "ffmpeg")]
    List(ListRead),
}

/// A list as kept, and its items as they are played.
#[cfg(feature = "ffmpeg")]
pub(super) type ListRead = (Value, Vec<idn_ffmpeg::player::ListItem>);

/// Reads a list's items from what the API was given: its folder, and where each file is.
#[cfg(feature = "ffmpeg")]
pub(super) fn read_list(given: &Value, files: &MediaFiles) -> Result<ListRead, String> {
    let made = list_made(given, files)?;
    let items = list_items(&made, files)?;
    Ok((made, items))
}

impl Change {
    /// Reads what it needs, until `gone` says that nobody waits for it any more.
    fn read(&self, files: &MediaFiles, gone: &(dyn Fn() -> bool + Sync)) -> Result<Read, String> {
        match self {
            Change::Title(t) => {
                files.ask_again(t.pictures());
                files.title_pictures(&t.pictures(), gone).map(Read::Title)
            }
            #[cfg(feature = "ffmpeg")]
            Change::List(given) => match gone() {
                true => Err(NOT_WAITED_FOR.into()),
                false => read_list(given, files).map(Read::List),
            },
        }
    }

    /// As JSON, its addresses whole: for hiding them in an error.
    fn json(&self) -> Value {
        match self {
            Change::Title(t) => t.to_json(),
            #[cfg(feature = "ffmpeg")]
            Change::List(given) => given.clone(),
        }
    }
}

/// One that waits for its files.
struct Waiting {
    /// Which it is: one put in its place has another.
    number: u64,
    change: Change,
    /// Its files are being read.
    begun: bool,
}

/// The changes waiting for their files, by input.
#[derive(Default)]
pub(super) struct Changes {
    waiting: Mutex<BTreeMap<u32, Waiting>>,
    last: std::sync::atomic::AtomicU64,
    /// Held while one is made, so that an older one never lands after a newer. (Taken before
    /// `waiting`, and never while a file is read.)
    making: Mutex<()>,
}

impl Changes {
    /// Makes a change of input `id`, by `make`, for which nothing is waited: one that waited
    /// is over then.
    pub(super) fn now<T>(
        &self,
        id: u32,
        make: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let _one = self.making.lock_ok();
        let made = make()?;
        self.waiting.lock_ok().remove(&id);
        Ok(made)
    }

    /// `change` waits for its files, in place of one of the input that did.
    fn put(&self, id: u32, change: Change) {
        let number = self.last.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let new = Waiting {
            number,
            change,
            begun: false,
        };
        self.waiting.lock_ok().insert(id, new);
    }

    /// Those whose files nobody reads yet: read from now on.
    fn begin(&self) -> Vec<(u32, u64, Change)> {
        let mut waiting = self.waiting.lock_ok();
        let new = waiting.iter_mut().filter(|(_, w)| !w.begun);
        new.map(|(id, w)| {
            w.begun = true;
            (*id, w.number, w.change.clone())
        })
        .collect()
    }

    /// Whether the change `number` of input `id` still waits.
    fn waits(&self, id: u32, number: u64) -> bool {
        let waiting = self.waiting.lock_ok();
        waiting.get(&id).is_some_and(|w| w.number == number)
    }

    /// The change `number` of input `id`, as it is by now, no longer waiting.
    fn take(&self, id: u32, number: u64) -> Option<Change> {
        let mut waiting = self.waiting.lock_ok();
        if waiting.get(&id)?.number != number {
            return None;
        }
        waiting.remove(&id).map(|w| w.change)
    }

    /// The input `id` is gone.
    pub(super) fn forget(&self, id: u32) {
        self.waiting.lock_ok().remove(&id);
    }

    /// All inputs are made anew: none waits any more, and none is being made.
    pub(super) fn forget_all(&self) {
        let _one = self.making.lock_ok();
        self.waiting.lock_ok().clear();
    }

    /// Fields of the title `id` were set: also in the layers that wait, which would bring the
    /// ones from before back.
    pub(super) fn fields(&self, id: u32, fields: &BTreeMap<String, String>) {
        let mut waiting = self.waiting.lock_ok();
        match waiting.get_mut(&id).map(|w| &mut w.change) {
            Some(Change::Title(t)) => {
                let new = fields.iter().map(|(k, v)| (k.clone(), v.clone()));
                t.fields.extend(new);
            }
            #[cfg(feature = "ffmpeg")]
            Some(Change::List(_)) => {}
            None => {}
        }
    }
}

impl Service {
    /// The pictures of `title` the engine hasn't read yet, waited for as long as a new input's
    /// files. `None`: they didn't answer in time.
    pub(super) fn read_for_title(&self, title: &Title) -> Option<Result<TitlePictures, String>> {
        let unread = self.sw.title_pictures_unread(title);
        let files = &self.media.files;
        // (Mostly: no thread, and no disk is asked.)
        if unread.is_empty() && !files.any_bad() {
            return Some(Ok(TitlePictures::new()));
        }
        let all: Vec<String> = title.pictures().into_iter().map(str::to_owned).collect();
        files.within(self.media.open_wait, move |files, gone| {
            files.ask_again(all.iter().map(String::as_str));
            let unread: Vec<&str> = unread.iter().map(String::as_str).collect();
            files.title_pictures(&unread, gone)
        })
    }

    /// `change` of input `id` waits for its files: read on a thread of its own from now on. The
    /// command's answer: why it waits.
    pub(super) fn change_later(&self, id: u32, change: Change) -> Value {
        let far = |n: &str| n.contains("://") || n.starts_with("library:");
        let why = match &change {
            Change::Title(t) if t.pictures().into_iter().any(far) => NOT_ANSWERED,
            #[cfg(feature = "ffmpeg")]
            Change::List(v) if v["items"].to_string().contains("library:") => NOT_ANSWERED,
            _ => DISK_NOT_ANSWERED,
        };
        self.changes.put(id, change);
        // (The thread that tries the saved inputs again begins it.)
        self.ask_retry();
        json!({"waiting": why})
    }

    /// Reads the files of the changes that wait and aren't read yet, each on a thread of its
    /// own, and makes each once its files are there. Such a thread holds neither the service nor
    /// its engine meanwhile.
    pub(super) fn begin_changes(service: &std::sync::Weak<Self>) {
        let Some(api) = service.upgrade() else {
            return;
        };
        let (files, new) = (api.media.files.clone(), api.changes.begin());
        drop(api);
        for (id, number, change) in new {
            let (of, files) = (service.clone(), files.clone());
            let started = std::thread::Builder::new()
                .name("idn-switcher-change".into())
                .spawn(move || {
                    let gone = || {
                        let still = |api: Arc<Service>| {
                            api.retry_now.lock_ok().is_some() && api.changes.waits(id, number)
                        };
                        !of.upgrade().is_some_and(still)
                    };
                    let read = change.read(&files, &gone);
                    if let Some(api) = of.upgrade() {
                        api.change_read(id, number, read);
                    }
                });
            if let Err(e) = started
                && let Some(api) = service.upgrade()
            {
                api.change_read(id, number, Err(e.to_string()));
            }
        }
    }

    /// The files of the change `number` of input `id` answered: it is made, unless another took
    /// its place or the service closed.
    fn change_read(&self, id: u32, number: u64, read: Result<Read, String>) {
        if self.retry_now.lock_ok().is_none() {
            return;
        }
        let whole;
        let made = {
            let _one = self.changes.making.lock_ok();
            let Some(change) = self.changes.take(id, number) else {
                return;
            };
            whole = change.json();
            read.and_then(|read| match (change, read) {
                (Change::Title(t), Read::Title(p)) => self.sw.set_title_with(id, *t, p),
                #[cfg(feature = "ffmpeg")]
                (Change::List(_), Read::List(l)) => self.put_list_items(id, l),
                #[cfg(feature = "ffmpeg")]
                _ => Ok(()),
            })
        };
        let label = self.label_of(id);
        idn_open_protocol::log::log(&match &made {
            Ok(()) => format!("switcher: the input {label}: its files answered, it is changed now"),
            Err(e) => format!(
                "switcher: the input {label} isn't changed ({})",
                hide_in_text(e, &whole)
            ),
        });
        if made.is_ok() {
            self.save_sources();
            self.show_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(name: &str) -> Change {
        let fields = [("name".to_owned(), name.to_owned())].into();
        Change::Title(Box::new(Title {
            fields,
            ..Default::default()
        }))
    }

    fn name_in(c: Option<Change>) -> Option<String> {
        match c? {
            Change::Title(t) => t.fields.get("name").cloned(),
            #[cfg(feature = "ffmpeg")]
            Change::List(_) => None,
        }
    }

    /// The newest change of an input is the one that is made, whichever's files answer first;
    /// one that waits for nothing ends those that wait, unless it is refused.
    #[test]
    fn the_newest_change_is_made() {
        let all = Changes::default();
        all.put(1, title("old"));
        let old = all.begin().remove(0);
        assert!(all.begin().is_empty(), "read once");
        all.put(1, title("new"));
        all.put(2, title("other"));
        assert!(!all.waits(1, old.1) && all.take(1, old.1).is_none());
        let begun = all.begin();
        assert_eq!(begun.len(), 2);
        assert!(all.now(1, || Err::<(), _>("no".into())).is_err());
        assert!(all.waits(1, begun[0].1), "refused: it waits on");
        assert_eq!(all.now(1, || Ok(5)), Ok(5));
        assert!(all.take(1, begun[0].1).is_none());
        assert_eq!(name_in(all.take(2, begun[1].1)).as_deref(), Some("other"));
        all.put(3, title("gone"));
        all.forget(3);
        all.put(4, title("gone too"));
        all.forget_all();
        assert!(all.begin().is_empty());
    }

    /// A field set while a title's layers wait isn't set back by them.
    #[test]
    fn a_field_set_meanwhile_stays() {
        let all = Changes::default();
        all.put(1, title("before"));
        let (_, number, _) = all.begin().remove(0);
        all.fields(1, &[("name".to_owned(), "after".to_owned())].into());
        all.fields(2, &BTreeMap::new());
        assert_eq!(name_in(all.take(1, number)).as_deref(), Some("after"));
    }
}
