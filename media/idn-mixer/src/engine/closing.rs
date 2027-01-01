//! The desk's end: the desk saved, a recording finished, its threads waited for.

use super::*;

/// The longest a desk that stops while it records asks its plugins for their states, for the
/// settings kept with the recording: its files are finished after that, in the time a
/// program's stop has.
const STATES_AT_CLOSE: Duration = Duration::from_secs(1);

/// The longest a desk that stops waits for the markers finished recordings are still owed.
const MARKERS_AT_CLOSE: Duration = Duration::from_secs(10);

/// On a stop (a signal through `shutdown`, or the console dropped): the desk saved, a
/// recording finished, its headers written, then the plugins' states and the desk saved
/// with them.
pub(super) fn final_save(shared: &Shared) {
    // (First: a recording's disk that hangs is waited for below, and the time a stop has
    // may end there.)
    let mut saved = workers::SavedDesk::default();
    save_desk(shared, &mut saved);
    kept_delays::keep(shared, true);
    // A recording finished, its headers written (the
    // Node's restart of its network desk, on a rate change, cut its last
    // seconds).
    let _ = recording::end_recording(shared, Some(STATES_AT_CLOSE), || {});
    // (On a thread of its own: a disk that hangs holds the stop up no longer than that.)
    let markers = std::thread::Builder::new()
        .name("idn-mixer-markers-end".into())
        .spawn(crate::record::markers::settle_all);
    if let Ok(t) = markers {
        idn_common::worker::join_within(t, MARKERS_AT_CLOSE);
    }
    store_states(shared, false, None);
    save_desk(shared, &mut saved);
}

impl Drop for Console {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.clock.take() {
            let _ = t.join();
        }
        if let Some(t) = self.watch.take() {
            let _ = t.join();
        }
        if let Some(t) = self.problems_watch.take() {
            let _ = t.join();
        }
        if let Some(t) = self.follow.take() {
            let _ = t.join();
        }
        if let Some(t) = self.switcher_outputs.take() {
            let _ = t.join();
        }
        if let Some(t) = self.x32_watch.take() {
            let _ = t.join();
        }
        if let Some(t) = self.feedback.take() {
            let _ = t.join();
        }
        if let Some(t) = self.following.take() {
            let _ = t.join();
        }
        for t in self.iem_threads.drain(..) {
            let _ = t.join();
        }
        // An export under way stops with the desk.
        self.shared.render.stop();
        render::keep(&self.shared);
        // The mix moves being written finished (§M.35).
        self.moves_stop();
        // The edit list open let go: another desk may open it (§M.37).
        edit::let_go(&self.shared);
        // (Its client stops with it: the X32 forgets the subscription 10 s later.)
        self.shared.x32.lock_ok().client.take();
        // An embedder that drops the console without `shutdown::run_hooks` loses nothing.
        final_save(&self.shared);
    }
}
