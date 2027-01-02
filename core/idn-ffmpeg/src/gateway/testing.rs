//! A group without its encode thread, for the tests of its parts.

use super::*;

/// A group with these destinations, its packets and parameters given by the test.
pub(super) fn group(dests: Vec<Arc<Dest>>) -> Arc<Group> {
    Arc::new(Group {
        id: sharing::next_encode(),
        settings: StreamSettings::default(),
        own: true,
        at_leisure: false,
        leaving: Mutex::default(),
        streams: AtomicBool::new(false),
        files: AtomicBool::new(true),
        rate: Arc::new(AtomicU32::new(48_000)),
        sdr_only: AtomicBool::new(false),
        bitrate: AtomicU64::new(6_000_000),
        input: Mutex::default(),
        ready: Condvar::new(),
        dests: Mutex::new(dests),
        params: Mutex::default(),
        keyframe: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        skipped: AtomicU64::new(0),
        last_skip: Mutex::new(None),
        started: Instant::now(),
        heard_sound: AtomicBool::new(false),
        sound_move_us: AtomicI32::new(0),
        sound_left_out: AtomicU64::new(0),
        sound_moved: AtomicU32::new(0),
        hdr: Arc::default(),
    })
}

/// A recording to `path` with `settings`.
pub(super) fn recording(path: PathBuf, settings: &StreamSettings) -> Arc<Dest> {
    Dest::new(
        Destination::File(path, Container::Mp4),
        None,
        None,
        6_000_000,
        settings,
        &StartClock::default(),
    )
}
