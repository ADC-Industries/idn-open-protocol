//! The screen's sound card, kept open on a thread of its own: opened again when it wasn't
//! there at the start (an HDMI output or a USB card that comes up late) or went away, as
//! the desk's and the switcher's cards are ([`idn_audio::reopen`]). Off the receiving
//! thread: a card slow to open never holds a picture up.

use super::Link;
use idn_audio::reopen::Reopen;
use idn_audio::timed::TimedIn;
use idn_audio::{DeviceState, Playback, PlaybackConfig};
use idn_common::sync::LockOk as _;
use idn_common::worker::Worker;
use idn_display_proto::proto::{SoundCardState, SoundCardStats};
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The card is asked for a buffer of about a quarter of this, ms.
const CARD_MS: u32 = 40;

/// How often the card is looked at.
const LOOK_EVERY: Duration = Duration::from_millis(200);

/// What the receiving thread reads of the card.
#[derive(Default)]
struct Now {
    /// The card is open.
    open: bool,
    /// The playing end on a card just opened, until the receiving thread takes it
    /// ([`Card::end`]).
    end: Option<TimedIn>,
    /// The first try to open it is over.
    tried: bool,
}

/// The card, kept open until this is dropped.
pub(super) struct Card {
    now: Arc<Mutex<Now>>,
    _worker: Option<Worker>,
}

impl Card {
    /// The sound card `audio` names (as [`super::Config::audio`]), its state put in what
    /// `link` has seen; `None` when none is asked for.
    pub(super) fn keep(audio: &Option<String>, link: &Arc<Link>) -> Option<Card> {
        let device = audio.clone()?;
        let device = Some(device).filter(|d| !d.is_empty() && d != "default");
        let name = device.clone().unwrap_or_else(|| "default".into());
        let now = Arc::new(Mutex::new(Now::default()));
        let (shared, link) = (now.clone(), link.clone());
        let worker = Worker::spawn("idn-display-card", move |stop| {
            let cfg = PlaybackConfig {
                device,
                latency_ms: CARD_MS,
                ..Default::default()
            };
            let open = || -> io::Result<Playback> {
                shared.lock_ok().open = false;
                let p = Playback::start(&cfg)?;
                let end = p.timed().just_started().keeps_its_clock();
                let mut now = shared.lock_ok();
                now.open = true;
                now.end = Some(end);
                drop(now);
                Ok(p)
            };
            let mut kept = Kept::new(name, Reopen::default(), open());
            shared.lock_ok().tried = true;
            loop {
                kept.look(seen, open);
                link.seen.lock_ok().sound_card = Some(kept.stats.clone());
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(LOOK_EVERY);
            }
            shared.lock_ok().open = false;
        });
        let worker = worker
            .inspect_err(|e| {
                idn_common::err_line!("idn-display: no thread for the sound card: {e}");
                now.lock_ok().tried = true;
            })
            .ok();
        Some(Card {
            now,
            _worker: worker,
        })
    }

    /// Whether the card is open: a newly opened card's playing end is put in `end`.
    pub(super) fn end(&self, end: &mut Option<TimedIn>) -> bool {
        let mut now = self.now.lock_ok();
        if let Some(new) = now.end.take() {
            *end = Some(new);
        }
        now.open
    }

    /// Whether the source's sound is wanted: the card is open, or being opened for the
    /// first time.
    pub(super) fn wanted(&self) -> bool {
        let n = self.now.lock_ok();
        n.open || !n.tried
    }
}

/// Why the open card counts as lost, if it does, and whether it took any sound yet.
fn seen(p: &Playback) -> (Option<String>, bool) {
    let s = p.status();
    let lost = (s.state == DeviceState::Lost).then(|| {
        // (Not the status's own words: they count the seconds.)
        s.last_error.unwrap_or_else(|| {
            "it takes no sound (unplugged, taken by another program, or its driver stopped)".into()
        })
    });
    (lost, p.clock().is_some_and(|c| c.0 > 0))
}

/// A card and its tries, with what the status says of it.
struct Kept<T> {
    card: io::Result<T>,
    again: Reopen,
    stats: SoundCardStats,
}

impl<T> Kept<T> {
    /// `card`: how its first try went.
    fn new(device: String, again: Reopen, card: io::Result<T>) -> Kept<T> {
        Kept {
            card,
            again,
            stats: SoundCardStats {
                device,
                state: SoundCardState::Open,
                error: None,
            },
        }
    }

    /// One look: the card opened again by `open` when it is time to, then its state (`seen`:
    /// as [`seen`]). A card opened again counts as open once it takes sound: one that opens
    /// and never plays would go back and forth with every try.
    fn look(
        &mut self,
        seen: impl Fn(&T) -> (Option<String>, bool),
        open: impl FnOnce() -> io::Result<T>,
    ) {
        self.again.keep(
            &mut self.card,
            |c| {
                let (lost, moved) = seen(c);
                (lost.is_some(), moved)
            },
            open,
        );
        let was = self.stats.state;
        let (state, error) = match &self.card {
            Err(e) => (SoundCardState::Missing, Some(e.to_string())),
            Ok(c) => match seen(c) {
                (Some(why), _) => (SoundCardState::Lost, Some(why)),
                (None, false) if was != SoundCardState::Open => return,
                (None, _) => (SoundCardState::Open, None),
            },
        };
        let device = &self.stats.device;
        let line = match &error {
            Some(e) => format!("idn-display: sound card {device}: {e} (tried again later)"),
            None => format!("idn-display: sound card {device} opened again"),
        };
        if (error.is_some() || was != SoundCardState::Open) && self.again.say(&line) {
            idn_common::err_line!("{line}");
        }
        self.stats.state = state;
        self.stats.error = error;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Instant;

    /// Looks at the card every few ms until `done`.
    fn look_until<T>(
        kept: &mut Kept<T>,
        seen: impl Fn(&T) -> (Option<String>, bool),
        open: impl Fn() -> io::Result<T>,
        done: impl Fn(&Kept<T>) -> bool,
    ) {
        let start = Instant::now();
        while !done(kept) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{:?}",
                kept.stats
            );
            kept.look(&seen, &open);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// An open card's playing end is given once, and the sound is wanted until the card is
    /// closed.
    #[test]
    fn a_card_gives_its_playing_end_once() {
        let card = Card {
            now: Arc::default(),
            _worker: None,
        };
        let mut end = None;
        assert!(card.wanted(), "being opened for the first time");
        assert!(!card.end(&mut end));
        *card.now.lock_ok() = Now {
            open: true,
            end: Some(idn_audio::timed::ends(48_000, 2).0),
            tried: true,
        };
        assert!(card.wanted() && card.end(&mut end) && end.is_some());
        end = None;
        assert!(card.end(&mut end) && end.is_none(), "given once");
        card.now.lock_ok().open = false;
        assert!(!card.wanted() && !card.end(&mut end));
    }

    fn quick() -> Reopen {
        Reopen::new(Duration::from_millis(10), Duration::from_millis(40))
    }

    fn not_there() -> io::Error {
        io::Error::other("no such device")
    }

    /// A card that isn't there at the start is missing, with why, and is opened once it is.
    #[test]
    fn a_card_that_comes_up_late_is_opened() {
        let tries = Cell::new(0);
        let open = || {
            tries.set(tries.get() + 1);
            if tries.get() < 3 {
                Err(not_there())
            } else {
                Ok(7)
            }
        };
        let playing = |_: &i32| (None, true);
        let mut kept = Kept::new("HDMI".into(), quick(), Err(not_there()));
        kept.look(playing, open);
        assert_eq!(kept.stats.state, SoundCardState::Missing);
        assert_eq!(kept.stats.error.as_deref(), Some("no such device"));
        look_until(&mut kept, playing, open, |k| k.card.is_ok());
        assert_eq!(tries.get(), 3);
        assert_eq!(kept.stats.state, SoundCardState::Open);
        assert_eq!(kept.stats.error, None);
        // Open: left alone.
        std::thread::sleep(Duration::from_millis(60));
        kept.look(playing, open);
        assert_eq!(tries.get(), 3);
    }

    /// A card that goes away while it plays is lost, then opened again; it counts as open
    /// only once the new one takes sound.
    #[test]
    fn a_card_that_goes_away_is_opened_again() {
        // (The card's number: the first is gone, the second not playing yet.)
        let plays = Cell::new(false);
        let seen = |n: &i32| match n {
            1 => (Some("unplugged".to_owned()), true),
            _ => (None, plays.get()),
        };
        let mut kept = Kept::new("USB".into(), quick(), Ok(1));
        kept.look(seen, || Ok(2));
        assert_eq!(kept.stats.state, SoundCardState::Lost);
        assert_eq!(kept.stats.error.as_deref(), Some("unplugged"));
        look_until(&mut kept, seen, || Ok(2), |k| matches!(k.card, Ok(2)));
        assert_eq!(kept.stats.state, SoundCardState::Lost);
        plays.set(true);
        kept.look(seen, || Ok(3));
        assert_eq!(kept.stats.state, SoundCardState::Open);
        assert!(matches!(kept.card, Ok(2)));
    }
}
