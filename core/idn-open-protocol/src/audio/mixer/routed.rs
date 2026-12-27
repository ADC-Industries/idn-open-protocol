//! The lanes of a routable receiver, one per transmitter ([`RoutedLanes`]): what every
//! program that plays routed sound does with a router's blocks, once.

use super::{Lane, LaneStats, site_stamp};
use crate::node::routing::{AudioReceiver, RoutedBlock};
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The latency a routed block's lane holds, by its receiver's own rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follow {
    /// This many ms, not adapted ([`Lane::follow_latency`]).
    Held(u32),
    /// The site's when it sets the receiver's, else the lane's own configuration, adapting
    /// if it was made so ([`Lane::follow_site`]).
    Site(Option<u32>),
}

/// The lanes routed sound plays on, by transmitter. Kept in a mutex by its receiver (the
/// router's handler pushes, from each transmitter's thread at once; a status or a change
/// of device looks in). The handler plays with [`play_in`](Self::play_in), which holds the
/// mutex only to find or make the lane and pushes with it let go: no route's sound waits
/// for another's push. Whoever only reports takes the lanes out
/// ([`handles`](Self::handles)) or asks [`stats_of`](Self::stats_of), and formats, prints
/// or logs with the mutex let go.
#[derive(Default)]
pub struct RoutedLanes {
    lanes: BTreeMap<String, Arc<Lane>>,
}

impl RoutedLanes {
    /// Each route's lane lock and cost to the Node with `rx`'s state, for its status and
    /// the Site Manager's ([`AudioReceiver::lanes_from`]).
    pub fn report_to(lanes: &Arc<Mutex<RoutedLanes>>, rx: &AudioReceiver) {
        let lanes = lanes.clone();
        rx.lanes_from(move |tx| {
            // (A statement of its own: the figures are read with the lanes let go.)
            let lane = lanes.lock_ok().lanes.get(tx).cloned();
            lane.map(|l| l.stats())
        });
    }

    /// Each lane's figures with its transmitter, by name, read with the lanes let go:
    /// `lanes` is held only while they are taken out.
    pub fn stats_of(lanes: &Mutex<RoutedLanes>) -> Vec<(String, LaneStats)> {
        let held = lanes.lock_ok().handles();
        held.into_iter().map(|(tx, l)| (tx, l.stats())).collect()
    }

    /// The lanes themselves with their transmitters, by name, to look at with the mutex
    /// let go. Not to be kept: a lane lives as long as its last handle.
    pub fn handles(&self) -> Vec<(String, Arc<Lane>)> {
        self.lanes
            .iter()
            .map(|(tx, l)| (tx.clone(), l.clone()))
            .collect()
    }

    /// Plays a routed block on its transmitter's lane: the lane made by `make` when there
    /// is none yet, its latency followed (`follow`), the block pushed with its site time
    /// and its sender's pacing ([`site_stamp`]). False: `make` had no lane to give (the
    /// device away), the block dropped.
    ///
    /// The latency is the receiver's own rule, given twice on purpose: what a lane is made
    /// with (`make`: where it starts, and what it goes back to) and what it follows with
    /// every block needn't be the same. Nothing is allocated for a transmitter that has
    /// its lane (its name is copied only when the lane is made).
    pub fn play(
        &mut self,
        b: &RoutedBlock<'_>,
        follow: Follow,
        make: impl FnOnce() -> Option<Lane>,
    ) -> bool {
        match self.lane_for(b.tx, make) {
            Some(lane) => {
                push(&lane, b, follow);
                true
            }
            None => false,
        }
    }

    /// [`play`](Self::play) for lanes kept in a mutex, from a router's handler: `lanes` is
    /// held only while the transmitter's lane is found (or made by `make`, the first
    /// time), and let go before the latency is followed and the block pushed. Blocks of
    /// one transmitter come one at a time (its thread's); those of different transmitters
    /// are pushed at the same time. A lane let go meanwhile ([`gone`](Self::gone),
    /// [`clear`](Self::clear)) takes this one block and fades out with it.
    pub fn play_in(
        lanes: &Mutex<RoutedLanes>,
        b: &RoutedBlock<'_>,
        follow: Follow,
        make: impl FnOnce() -> Option<Lane>,
    ) -> bool {
        // (A statement of its own: the push is made with the lanes let go.)
        let lane = lanes.lock_ok().lane_for(b.tx, make);
        match lane {
            Some(lane) => {
                push(&lane, b, follow);
                true
            }
            None => false,
        }
    }

    /// The transmitter's lane, made by `make` when there is none yet (`None`: it had none
    /// to give).
    fn lane_for(&mut self, tx: &str, make: impl FnOnce() -> Option<Lane>) -> Option<Arc<Lane>> {
        if let Some(lane) = self.lanes.get(tx) {
            return Some(lane.clone());
        }
        let lane = Arc::new(make()?);
        self.lanes.insert(tx.to_owned(), lane.clone());
        Some(lane)
    }

    /// A transmitter no longer routed: its lane let go (what it holds fades out).
    pub fn gone(&mut self, tx: &str) {
        self.lanes.remove(tx);
    }

    /// Every lane let go (the device lost, the sound no longer taken): made afresh with
    /// the next blocks.
    pub fn clear(&mut self) {
        self.lanes.clear();
    }

    /// A transmitter's lane, once it has one.
    pub fn get(&self, tx: &str) -> Option<&Lane> {
        self.lanes.get(tx).map(|l| &**l)
    }

    /// The lanes with their transmitters, by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Lane)> {
        self.lanes.iter().map(|(tx, l)| (tx.as_str(), &**l))
    }

    /// The largest latency target of the lanes, ms (0: no lane).
    pub fn target_ms(&self) -> u32 {
        self.lanes
            .values()
            .map(|l| l.target_ms())
            .max()
            .unwrap_or(0)
    }
}

/// A routed block onto its lane: the latency followed, then the push with its site time
/// and its sender's pacing.
fn push(lane: &Lane, b: &RoutedBlock<'_>, follow: Follow) {
    match follow {
        Follow::Held(ms) => lane.follow_latency(ms),
        Follow::Site(ms) => lane.follow_site(ms),
    }
    let h = &b.audio.header;
    let (at, paced) = site_stamp(h.timestamp, h.metadata.as_deref());
    lane.push_timed_paced(h.sample_rate, &b.audio.channels, Some(b.map), at, paced);
}

/// What each program did with its blocks before it used [`RoutedLanes`]: the expected
/// configurations and latencies are worked out from those programs' own code, one test
/// each, not taken from a run.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{LaneConfig, Mixer};
    use crate::input::AudioIn;
    use crate::media::AudioHeader;
    use idn_common::net::Path;

    const TX: &str = "DESK (Main)";
    const GM: &str = "00-1d-00-00-00-00-5e-21";

    /// 2 ms of a ramp in stereo, `metadata` with it.
    fn audio(metadata: Option<String>) -> AudioIn {
        let ch: Vec<f32> = (0..96).map(|i| i as f32 / 960.0).collect();
        AudioIn {
            header: AudioHeader {
                fourcc: AudioHeader::FOWT,
                samples: 96,
                channels: 2,
                sample_rate: 48_000,
                timecode: 0,
                timestamp: crate::api::timestamp_now(),
                metadata,
            },
            channels: vec![ch.clone(), ch],
            via: "tcp",
            received: std::time::Instant::now(),
            present_at: None,
            present_site_us: None,
            home: None,
        }
    }

    fn block(audio: &AudioIn, latency_ms: Option<u32>, path: Path) -> RoutedBlock<'_> {
        RoutedBlock {
            tx: TX,
            audio,
            map: &[(0, 0), (1, 1)],
            latency_ms,
            path,
        }
    }

    /// The latency the lane holds now, and whether it adapts.
    fn holds(l: &RoutedLanes) -> (u32, bool) {
        let c = l.get(TX).expect("a lane").cfg.lock_ok();
        (c.latency_ms, c.adaptive)
    }

    fn adapting(latency_ms: u32) -> LaneConfig {
        LaneConfig {
            latency_ms,
            adaptive: true,
            ..Default::default()
        }
    }

    /// The routed side of a host's plugin (60 ms; the site's never under 30): made at and
    /// held at the wanted latency, and changed with it.
    #[test]
    fn held_at_a_floor() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let mut l = RoutedLanes::default();
        for (site, want) in [(None, 60), (Some(10), 30), (Some(80), 80), (None, 60)] {
            let held = site.map_or(60, |ms: u32| ms.max(30));
            assert!(
                l.play(&block(&a, site, Path::Wired), Follow::Held(held), || {
                    Some(mixer.lane(&LaneConfig {
                        latency_ms: held,
                        ..Default::default()
                    }))
                })
            );
            assert_eq!(holds(&l), (want, false));
            assert_eq!(l.target_ms(), want);
        }
        assert_eq!(l.get(TX).unwrap().stats().blocks_in, 4);
    }

    /// The ASIO driver: made at its own latency, held at the nearer one of a desk on this
    /// machine from the first block on; the site's wins.
    #[test]
    fn made_at_one_latency_and_held_at_another() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let mut l = RoutedLanes::default();
        let make = || {
            Some(mixer.lane(&LaneConfig {
                latency_ms: 10,
                ..Default::default()
            }))
        };
        l.play(&block(&a, None, Path::Local), Follow::Held(6), make);
        assert_eq!(l.get(TX).unwrap().own.latency_ms, 10);
        assert_eq!((holds(&l), l.target_ms()), ((6, false), 6));
        l.play(&block(&a, Some(25), Path::Local), Follow::Held(25), make);
        assert_eq!((holds(&l), l.target_ms()), ((25, false), 25));
    }

    /// A sound card's receiver, adapting: from the path's start, whatever it is; the
    /// site's latency held while it sets one, then adapting again.
    #[test]
    fn adapting_from_the_paths_start() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let mut l = RoutedLanes::default();
        for (site, want) in [(None, (60, true)), (Some(12), (12, false))] {
            let b = block(&a, site, Path::Tunnel);
            l.play(&b, Follow::Site(b.latency_ms), || {
                Some(mixer.lane(&adapting(b.path.start_ms())))
            });
            assert_eq!(holds(&l), want);
        }
        l.play(&block(&a, None, Path::Tunnel), Follow::Site(None), || None);
        assert!(holds(&l).1, "adapting again");
    }

    /// An editor's return and the switcher: from the path's start, at most their own
    /// buffer; the switcher's delay on top of a latency the site sets, and in the lane's
    /// own configuration otherwise.
    #[test]
    fn adapting_with_a_delay_on_top() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let (own, delay) = (20, 80);
        let play = |l: &mut RoutedLanes, site: Option<u32>| {
            let b = block(&a, site, Path::Wireless);
            l.play(&b, Follow::Site(b.latency_ms.map(|m| m + delay)), || {
                Some(mixer.lane(&LaneConfig {
                    extra_ms: delay,
                    ..adapting(b.latency_ms.unwrap_or(b.path.start_ms().min(own)))
                }))
            });
        };
        let mut l = RoutedLanes::default();
        play(&mut l, None);
        assert_eq!(holds(&l), (20, true));
        assert_eq!(l.get(TX).unwrap().own.extra_ms, 80);
        play(&mut l, Some(15));
        assert_eq!(holds(&l), (95, false));
        // Set by the site from its first block: held at once.
        let mut l = RoutedLanes::default();
        play(&mut l, Some(15));
        assert_eq!((holds(&l), l.target_ms()), ((95, false), 95));
    }

    /// The network audio device: never under its floor, and held at it once it has grown.
    #[test]
    fn adapting_over_a_floor_that_grows() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let at_start = 9;
        let play = |l: &mut RoutedLanes, site: Option<u32>, floor: u32| {
            let b = block(&a, site, Path::Local);
            let follow = Follow::Site(if floor > at_start {
                Some(b.latency_ms.unwrap_or(0).max(floor))
            } else {
                b.latency_ms.map(|l| l.max(floor))
            });
            l.play(&b, follow, || {
                Some(mixer.lane(&LaneConfig {
                    min_ms: floor,
                    ..adapting(b.latency_ms.unwrap_or(b.path.start_ms().min(20)).max(floor))
                }))
            });
        };
        let mut l = RoutedLanes::default();
        play(&mut l, None, at_start);
        assert_eq!(holds(&l), (9, true));
        assert_eq!(l.get(TX).unwrap().own.min_ms, 9);
        play(&mut l, Some(4), at_start);
        assert_eq!(holds(&l), (9, false));
        play(&mut l, None, 13);
        assert_eq!(holds(&l), (13, false));
    }

    /// The device away: the block dropped, no lane kept; made with the next block once it
    /// is back. A lane there is isn't made again.
    #[test]
    fn no_lane_to_give_drops_the_block() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let b = block(&a, None, Path::Wired);
        let mut l = RoutedLanes::default();
        assert!(!l.play(&b, Follow::Site(None), || None));
        assert!(l.get(TX).is_none());
        assert_eq!(l.target_ms(), 0);
        assert!(l.play(&b, Follow::Site(None), || Some(mixer.lane(&adapting(10)))));
        assert!(l.play(&b, Follow::Site(None), || panic!("made again")));
        l.gone(TX);
        assert!(l.iter().next().is_none());
    }

    /// A status reads the lanes' figures with the lanes let go: while it waits for one
    /// lane's (a push has them), the other routes' blocks still get in; and a lane whose
    /// push is under way answers at once.
    #[test]
    fn a_status_never_holds_the_lanes() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let lanes = Arc::new(Mutex::new(RoutedLanes::default()));
        lanes
            .lock_ok()
            .play(&block(&a, None, Path::Wired), Follow::Held(60), || {
                Some(mixer.lane(&LaneConfig::default()))
            });
        let (_, lane) = lanes.lock_ok().handles().remove(0);
        let ask = || {
            let (lanes, (said, answer)) = (lanes.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || said.send(RoutedLanes::stats_of(&lanes)));
            answer
        };
        let wait = std::time::Duration::from_secs(10);
        // A push under way.
        let pushing = lane.inner.lock_ok();
        let got = ask().recv_timeout(wait).expect("answered during a push");
        drop(pushing);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].0.as_str(), got[0].1.blocks_in), (TX, 1));
        assert_eq!(got[0].1.device, lane.stats().device);
        assert!(!got[0].1.device.is_empty());
        // The figures themselves held: the status waits, the lanes are free.
        let figures = lane.stats.lock_ok();
        let answer = ask();
        assert!(
            answer
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err()
        );
        let free = lanes.try_lock_ok().is_some();
        drop(figures);
        assert!(free, "the lanes held while the status waits");
        assert_eq!(answer.recv_timeout(wait).expect("answered").len(), 1);
    }

    /// A push under way on one transmitter's lane holds up neither another transmitter's
    /// block nor whoever looks in: the lanes are held for the lookup alone.
    #[test]
    fn one_routes_push_never_holds_anothers() {
        let mixer = Mixer::new(48_000, 2, "test");
        let a = audio(None);
        let lanes = Arc::new(Mutex::new(RoutedLanes::default()));
        let make = || Some(mixer.lane(&LaneConfig::default()));
        assert!(RoutedLanes::play_in(
            &lanes,
            &block(&a, None, Path::Wired),
            Follow::Held(60),
            make
        ));
        let (_, lane) = lanes.lock_ok().handles().remove(0);
        // The first transmitter's push under way, and a second block of it waiting on it.
        let pushing = lane.inner.lock_ok();
        let (said, waits) = std::sync::mpsc::channel();
        let second = {
            let (lanes, a) = (lanes.clone(), audio(None));
            std::thread::spawn(move || {
                let b = block(&a, None, Path::Wired);
                said.send(()).unwrap();
                RoutedLanes::play_in(&lanes, &b, Follow::Held(60), || panic!("made again"))
            })
        };
        waits.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // Another transmitter's block gets in meanwhile.
        let other = RoutedBlock {
            tx: "OTHER (Main)",
            ..block(&a, None, Path::Wired)
        };
        assert!(RoutedLanes::play_in(&lanes, &other, Follow::Held(60), make));
        assert_eq!(
            lanes
                .lock_ok()
                .get("OTHER (Main)")
                .unwrap()
                .stats()
                .blocks_in,
            1
        );
        assert_eq!(lane.stats().blocks_in, 1, "the second still waits");
        drop(pushing);
        assert!(second.join().unwrap());
        assert_eq!(lane.stats().blocks_in, 2);
    }

    /// The samples and where they lie in the lane are those of the calls the programs made
    /// themselves: the follow, then the push with the block's map and stamp.
    #[test]
    fn the_sound_lies_where_a_push_puts_it() {
        let (m1, m2) = (Mixer::new(48_000, 2, "test"), Mixer::new(48_000, 2, "test"));
        let cfg = LaneConfig::default();
        let a = audio(None);
        let b = block(&a, None, Path::Wired);
        let mut l = RoutedLanes::default();
        let by_hand = m2.lane(&cfg);
        // (Enough for the resampler to give some out, too little to start playing.)
        for _ in 0..12 {
            l.play(&b, Follow::Held(60), || Some(m1.lane(&cfg)));
            by_hand.follow_latency(60);
            by_hand.push_timed(48_000, &a.channels, Some(b.map), None);
        }
        let ring = |l: &Lane| l.shared.ring.lock_ok().data.clone();
        assert!(!ring(&by_hand).is_empty());
        assert_eq!(ring(l.get(TX).unwrap()), ring(&by_hand));
    }

    /// The stamp: by time on this machine's grandmaster only, the sender's pacing told as
    /// its mark says it; it changes nothing on a mixer that isn't paced by the site (the
    /// programs that didn't pass it on).
    #[test]
    fn stamps_and_pacing_come_from_the_mark() {
        crate::node::clock::set_test(GM);
        let mark = crate::ext::clock_metadata(GM);
        let other = crate::ext::clock_metadata("00-1d-00-00-00-00-5e-22");
        let paced = crate::ext::with_paced(mark.clone());
        for (metadata, want) in [
            (None, (false, false)),
            (Some(other), (false, false)),
            (Some(mark), (true, false)),
            (Some(paced), (true, true)),
        ] {
            let mixer = Mixer::new(48_000, 2, "test");
            let a = audio(metadata);
            let mut l = RoutedLanes::default();
            l.play(&block(&a, None, Path::Wired), Follow::Held(60), || {
                Some(mixer.lane(&LaneConfig::default()))
            });
            let lane = l.get(TX).unwrap();
            let i = lane.inner.lock_ok();
            assert_eq!((i.timed, i.paced), want);
            assert!(
                !lane
                    .shared
                    .site_paced
                    .load(std::sync::atomic::Ordering::Relaxed)
            );
        }
    }
}
