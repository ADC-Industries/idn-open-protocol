//! How late the pictures of a frame are, said in one place each frame, for the sound to be placed
//! by ([`TimedPlan`]) and the state's figures of it ([`note_sound_held`]): the picture each input
//! shows, by the time it was taken, and what held it; what a scene or a virtual shot that isn't
//! made of the frame's own pictures adds; and how long after it is due the frame leaves. All that
//! delays a picture is in the frame's own pictures ([`Pictures`]) by then, and the sound looks
//! nowhere else.
//!
//! It ends where the frame is handed to its output: what the way from there takes is measured
//! there, and no part of it. And it moves no stamp: a frame's picture and its sound are stamped
//! with the moment the frame is due, whatever is said here.

use super::*;

/// A picture in a scene this much older than its input's own is of another time, 100 ns.
const SCENE_MOST: i64 = 20_000_000;

/// The buses whose pictures have sound placed by them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Bus {
    Program,
    Preview,
}

/// What the picture is made of that an input shows in a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MadeOf {
    /// Of the pictures its inputs show in the same frame, or it is an input's own.
    ThisFrame,
    /// Of those it says itself ([`Picked::inside`]): made ahead of the frame.
    Before,
    /// It isn't made yet: the one there is of another time.
    NotYet,
}

/// An input's picture in the frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Own {
    /// When it was taken, as its source stamps it (100 ns; 0: not known).
    time: i64,
    /// How long the frame synchroniser held it, µs.
    wait_us: u32,
}

/// One frame's table.
pub(super) struct Delays {
    /// How long after the frame is due its picture leaves: a frame, where the GPU's comes out
    /// with the next.
    leaves: Duration,
    of: BTreeMap<u32, Own>,
    /// What each bus shows, where that was made ahead of the frame, with the times of the
    /// pictures in it.
    buses: [Option<(u32, Arc<Inside>)>; 2],
}

/// How long after it is due a frame's picture leaves: composed on the GPU with the next frame, but
/// where the switcher was started to read it out in the same turn
/// ([`SwitcherConfig::same_frame`]); from the CPU at once.
pub(super) fn leaves_after(on_gpu: bool, same_frame: bool, period: Duration) -> Duration {
    if on_gpu && !same_frame {
        period
    } else {
        Duration::ZERO
    }
}

impl Delays {
    /// Of the frame `pics` are of, which leaves `leaves` after it is due. `buses`: what the
    /// program and the preview show (a scene that passes one input through is that input);
    /// `made`: what an input's picture there is made of.
    pub(super) fn of(
        pics: &Pictures,
        leaves: Duration,
        buses: [Option<u32>; 2],
        made: impl Fn(u32) -> MadeOf,
    ) -> Delays {
        let own = |p: &Picked| Own {
            time: p.time,
            wait_us: p.wait_us,
        };
        let shows = |id: Option<u32>| {
            let id = id.filter(|&id| made(id) == MadeOf::Before)?;
            Some((id, pics.get(id)?.inside.clone()?))
        };
        Delays {
            leaves,
            of: pics.all().map(|p| (p.slot.id, own(p))).collect(),
            buses: buses.map(shows),
        }
    }

    /// How long after it is due the frame leaves.
    pub(super) fn leaves(&self) -> Duration {
        self.leaves
    }

    /// The program's own, for the state.
    pub(super) fn planned(&self) -> PlannedDelay {
        let program = self.buses[Bus::Program as usize].as_ref();
        let inside = program.into_iter().flat_map(|(_, inside)| inside.iter());
        let later = inside.filter_map(|(&id, &time)| {
            let own = self.time(id);
            (own != 0 && time != 0).then(|| own.saturating_sub(time))
        });
        let most = later.max().filter(|later| (0..=SCENE_MOST).contains(later));
        PlannedDelay {
            output: self.leaves,
            scene: Duration::from_nanos(most.unwrap_or(0) as u64 * 100),
        }
    }

    /// The time of input `id`'s picture (0: not known).
    pub(super) fn time(&self, id: u32) -> i64 {
        self.of.get(&id).map_or(0, |o| o.time)
    }

    /// How long the frame synchroniser held it, µs.
    pub(super) fn wait_us(&self, id: u32) -> u32 {
        self.of.get(&id).map_or(0, |o| o.wait_us)
    }

    /// The picture of input `id` that `bus` shows, where that isn't the one the input itself
    /// shows in this frame: the scene or shot it is in, and its time.
    pub(super) fn in_bus(&self, bus: Bus, id: u32) -> Option<(u32, i64)> {
        let (shown, inside) = self.buses[bus as usize].as_ref()?;
        let time = inside.get(&id).copied().filter(|&t| t != 0)?;
        (*shown != id).then_some((*shown, time))
    }
}

/// How old an input's pictures are in a scene or a shot on a bus: as an input's own
/// ([`Lags`]), told as soon as the first is there. Then it stays until there are enough of them
/// to go by, or each of the first few would move the sound.
#[derive(Default)]
pub(super) struct AgeInBus {
    /// The input, and the scene or shot it is in.
    of: Option<(u32, u32)>,
    lags: Lags,
    is: Option<i64>,
}

impl AgeInBus {
    /// One frame's: the time of the `picture`, and its age (`None`: not known); how old it is
    /// taken to be, 100 ns.
    pub(super) fn add(&mut self, of: (u32, u32), picture: i64, age: Option<i64>) -> Option<i64> {
        if self.of != Some(of) {
            *self = AgeInBus {
                of: Some(of),
                ..AgeInBus::default()
            };
        }
        if age.is_some() {
            self.lags.add(picture, age);
            if self.is.is_none() || self.lags.full() {
                self.is = self.lags.middle();
            }
        }
        self.is
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// The table says of each input the time of the picture the frame shows and what held it;
    /// of an input in a scene made ahead, the time of the one that is in it; and nothing of a
    /// scene made of the frame's own pictures or not made yet.
    #[test]
    fn the_table_says_how_late_each_picture_is() {
        let (_sw, inputs, ids) = taken_out("DelayTable", (320, 180), |sw| {
            let add = |name| sw.add_input(name, Source::Feed).unwrap();
            vec![add("Camera"), add("Other"), add("Scene")]
        });
        let [camera, other, scene] = ids[..] else {
            panic!("three inputs")
        };
        let grey = |y| Arc::new(Frame::solid(320, 180, Ycc(y, 128, 128)));
        let (t0, period) = (Instant::now() + Duration::from_secs(3600), MS(40));
        // The camera's pictures have the number of their frame as their time; the scene of
        // frame 5 was drawn of its picture before.
        for k in 1..=5u32 {
            let came = t0 + period * k - MS(30);
            let f = grey(50 + k as u8);
            let time = Some(i64::from(k) * 400_000);
            comes(&inputs[&camera], (f.clone(), f), time, came, came);
        }
        let inside = Arc::new(Inside::from([(camera, 4 * 400_000)]));
        let frame = (t0 + period * 5, period);
        store_for(&inputs[&scene], grey(99), frame, Some(inside));
        let pics = Pictures::pick(&inputs, frame.0, period);
        let of = |buses, made| Delays::of(&pics, period, buses, move |_| made);
        let d = of([Some(scene), Some(camera)], MadeOf::Before);
        assert_eq!(d.leaves(), period);
        let planned = |output, scene| PlannedDelay { output, scene };
        assert_eq!(d.planned(), planned(period, MS(40)));
        assert_eq!((d.time(camera), d.wait_us(camera)), (5 * 400_000, 0));
        assert_eq!((d.time(other), d.time(77)), (0, 0));
        assert_eq!(d.in_bus(Bus::Program, camera), Some((scene, 4 * 400_000)));
        assert_eq!(d.in_bus(Bus::Program, other), None, "not in it");
        assert_eq!(d.in_bus(Bus::Preview, camera), None, "itself");
        for made in [MadeOf::ThisFrame, MadeOf::NotYet] {
            let d = of([Some(scene), None], made);
            assert_eq!(d.in_bus(Bus::Program, camera), None, "{made:?}");
            assert_eq!(d.planned(), planned(period, Duration::ZERO), "{made:?}");
        }
    }

    /// A camera in a scene drawn ahead of the frames is older than on its own only where its
    /// picture comes after the drawing for its frame began, and the figure says by how much:
    /// not at all, one frame, or two while drawing takes long. By when the frame synchroniser
    /// has the pictures there, and how long drawing takes; 50 a second.
    #[test]
    fn a_scene_drawn_ahead_says_how_much_older_its_camera_is() {
        use crate::scene::{Item, ItemSource};
        let (_sw, inputs, ids) = taken_out("DelayAhead", (320, 180), |sw| {
            let add = |name| sw.add_input(name, Source::Feed).unwrap();
            vec![add("Camera"), add("Scene")]
        });
        let [camera, scene] = ids[..] else {
            panic!("two inputs")
        };
        let layer = Item {
            source: ItemSource::Input(camera),
            ..Default::default()
        };
        // (Of two layers: drawn, not passed through.)
        let patch = Item {
            source: ItemSource::Colour(Ycc::WHITE),
            rect: (0.9, 0.9, 0.1, 0.1),
            ..Default::default()
        };
        let defs = BTreeMap::from([(scene, vec![layer, patch])]);
        let (w, h, period) = (320, 180, MS(20));
        let grey = |n: u64| Arc::new(Frame::solid(w, h, Ycc(20 + 5 * n as u8, 128, 128)));
        let mut drawer = SceneDrawer::default();
        // How long a picture is on its way, and how long before its frame it is there then; how
        // long drawing takes, ms; and how many frames older the camera is in the scene.
        for (trip, there, making, older) in [
            (5, 15, 2, 0),
            (12, 8, 2, 1),
            (17, 23, 2, 0),
            (5, 15, 12, 1),
            (17, 23, 12, 0),
            (5, 15, 40, 2),
            (12, 8, 40, 2),
            (17, 23, 40, 1),
        ] {
            let what = format!("{trip} ms on its way, drawn in {making} ms");
            let t0 = Instant::now() + Duration::from_secs(3600);
            for slot in inputs.values() {
                *slot.pics.store.lock_ok() = PictureStore::default();
                *slot.pics.sync.lock_ok() = Default::default();
            }
            inputs::sync_on_for_test(&inputs[&camera], t0, (50, 1));
            let lead = lead_for(MS(making), period).as_millis() as u64;
            for ms in 0..=600u64 {
                let now = t0 + MS(ms);
                if let Some(taken) = ms.checked_sub(trip).filter(|t| t.is_multiple_of(20)) {
                    let f = grey(taken / 20);
                    let time = Some(taken as i64 * 10_000);
                    comes(&inputs[&camera], (f.clone(), f), time, now, now);
                    let waits = inputs[&camera].pics.sync_us.load(Ordering::Relaxed);
                    assert_eq!(u64::from(waits), there * 1000, "{what}");
                }
                if (ms + lead).is_multiple_of(20) {
                    let frame = (now + MS(lead), period);
                    let from = Ahead {
                        inputs: &inputs,
                        frame,
                    };
                    let mut drawn = BTreeMap::new();
                    draw_scene(scene, &defs, &from, w, h, 0, &mut drawn, &mut drawer);
                    let made = drawn.remove(&scene).expect("drawn");
                    store_for(&inputs[&scene], made.pic, frame, Some(made.inside));
                }
                if !ms.is_multiple_of(20) {
                    continue;
                }
                let pics = Pictures::pick(&inputs, now, period);
                // (The first have no picture two frames before them, or one without a time.)
                if ms < 120 {
                    continue;
                }
                let buses = [Some(scene), None];
                let d = Delays::of(&pics, Duration::ZERO, buses, |_| MadeOf::Before);
                assert_eq!(d.planned().scene, period * older, "{what}: at {ms} ms");
                // (What is seen is what is said.)
                let y = |id| i64::from(pics.picture(id).expect("a picture").y()[0]);
                let off = y(camera) - y(scene) - 5 * i64::from(older);
                assert!(off.abs() <= 1, "{what}: at {ms} ms: {off}");
            }
        }
    }

    /// The age in a scene is known with the first picture, and moves once, when there are enough
    /// to go by; a picture shown again is no new one; another scene begins anew.
    #[test]
    fn an_age_in_a_scene_moves_no_sound_for_nothing() {
        let mut a = AgeInBus::default();
        assert_eq!(a.add((1, 9), 10, None), None);
        assert_eq!(a.add((1, 9), 10, Some(600)), Some(600));
        for k in 1..14 {
            let age = if k % 3 == 0 { 600 } else { 400 };
            assert_eq!(a.add((1, 9), 10 + k, Some(age)), Some(600), "{k}");
            assert_eq!(a.add((1, 9), 10 + k, Some(900)), Some(600), "{k} again");
        }
        assert_eq!(a.add((1, 9), 40, Some(400)), Some(400));
        assert_eq!(a.add((1, 9), 41, None), Some(400), "not known now");
        assert_eq!(a.add((1, 8), 41, Some(800)), Some(800));
        assert_eq!(a.add((2, 8), 41, Some(100)), Some(100));
    }
}
