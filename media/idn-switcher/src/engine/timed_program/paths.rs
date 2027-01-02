//! Pictures and sound followed together from a source to the program, on time given by hand: each
//! way they can take is a line of [`PATHS`]. The source's pictures are numbered, and every
//! [`APART`]th has a flash, with a click in the sound at the moment that picture was taken.
//!
//! [`follow`] sends them on their way and writes down what the program had ([`Seen`]): its
//! frames' numbers, and where its clicks are. [`judge`] says from that alone whether each frame
//! had the picture it is to have and each click was with its flash: what a program recorded
//! elsewhere had can be judged by the same lines.

use super::*;
use crate::frame::Sampling::S422;
use crate::multiview::{TileKind, TileSpec};
use crate::scene::{Item, ItemSource};
use idn_sound::time::{Account, start_of};

const RATE: u32 = 48_000;
const MS: u64 = 1_000_000;

/// The pictures' size, and the program's.
const SIZE: (usize, usize) = (176, 100);

/// Every so many pictures one has a flash.
const APART: u32 = 25;

/// How long it goes on, from when on it is judged, and up to when (the last clicks have to be
/// there), ns.
const ALL: u64 = 6_500 * MS;
const JUDGED: std::ops::Range<u64> = 3_000 * MS..6_000 * MS;

/// How long after a frame's moment the source takes its pictures, ns.
const TAKEN_AFTER: u64 = 2 * MS;

/// The most a click may be nearer to its flash or further from it than another, ns.
const APART_MOST: i64 = 500_000;

/// How the source's pictures come, and what gives them their time.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Comes {
    /// Over a network, between two frames; shown as they come.
    AsItIs,
    /// From this machine (a clip player's), stamped with the moment they are due.
    Here,
    /// Right at the frames' moments, a little before and after; the frame synchroniser places
    /// them.
    Synchroniser,
    /// At another rate than the program's: placed by the rule for that.
    RateRule,
}

impl Comes {
    /// How long picture `n` is on its way, ns.
    fn trip(self, n: u32) -> u64 {
        let least = match self {
            Comes::AsItIs | Comes::RateRule => 8 * MS,
            Comes::Here => MS,
            Comes::Synchroniser => 30 * MS,
        };
        least + [0, 1_500_000, 400_000, 2_300_000, 900_000][n as usize % 5]
    }
}

/// Where a scene is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Drawn {
    /// As part of the frame, of its pictures.
    WithTheFrame,
    /// On a thread of its own half a frame ahead, in memory.
    Ahead,
}

/// What the program shows of the camera.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Showing {
    Itself,
    /// Itself, with a picture delay (ms).
    Held(u32),
    /// A delay input of it (ms). Its pictures alone are late: what is heard is the camera.
    Late(u32),
    /// A delay input (ms) of a scene of it, drawn with the frame. Heard as that.
    LateScene(u32),
    Preset,
    /// A virtual shot, made by its worker half a frame ahead.
    Shot,
    /// A virtual shot as the GPU is told to cut it out.
    #[cfg(feature = "gpu")]
    ShotOnGpu,
    Scene(Drawn),
    SceneInAScene(Drawn),
    /// Itself and a scene of it, cut from one to the other every 40 frames.
    CutToAScene(Drawn),
}

/// A way pictures and sound can take.
#[derive(Clone, Copy, Debug)]
struct Path {
    name: &'static str,
    /// The source's pictures a second, and the program's.
    rates: (u32, u32),
    comes: Comes,
    shown: Showing,
    /// How many frames after the camera itself the program shows a picture of it.
    later: u32,
}

/// A line of the table.
const fn path(
    name: &'static str,
    rates: (u32, u32),
    comes: Comes,
    shown: Showing,
    later: u32,
) -> Path {
    Path {
        name,
        rates,
        comes,
        shown,
        later,
    }
}

use Comes::{AsItIs, Here, RateRule as ByRule, Synchroniser};
use Drawn::{Ahead as DrawnAhead, WithTheFrame};
use Showing::{CutToAScene, Held, Itself, Late, LateScene, Preset, Scene, SceneInAScene, Shot};

// (A line for each.)
#[rustfmt::skip]
const PATHS: &[Path] = &[
    path("camera", (30, 30), AsItIs, Itself, 0),
    path("camera, 60", (60, 60), AsItIs, Itself, 0),
    path("camera, 30 in 60", (30, 60), AsItIs, Itself, 0),
    path("camera, synchroniser", (30, 30), Synchroniser, Itself, 0),
    path("camera, synchroniser, 60", (60, 60), Synchroniser, Itself, 0),
    path("camera, rule, 25 in 60", (25, 60), ByRule, Itself, 0),
    path("camera, rule, 30 in 60", (30, 60), ByRule, Itself, 0),
    path("clip player", (30, 30), Here, Itself, 0),
    path("clip player, 30 in 60", (30, 60), Here, Itself, 0),
    path("clip player in a scene", (30, 30), Here, Scene(WithTheFrame), 0),
    path("picture delay", (30, 30), AsItIs, Held(100), 0),
    path("picture delay, synchroniser", (30, 30), Synchroniser, Held(45), 0),
    path("delay input", (30, 30), Synchroniser, Late(100), 3),
    path("delay input, a frame and a half", (30, 30), Synchroniser, Late(50), 2),
    path("delay input, 25 ms at 60", (60, 60), AsItIs, Late(25), 2),
    path("delay input, rule, 25 in 60", (25, 60), ByRule, Late(100), 6),
    path("delay input of a scene", (30, 30), Synchroniser, LateScene(100), 3),
    path("delay input of a scene, 60", (60, 60), AsItIs, LateScene(50), 3),
    path("delay input of a scene, rule, 25 in 60", (25, 60), ByRule, LateScene(100), 6),
    path("preset", (30, 30), AsItIs, Preset, 0),
    path("preset, synchroniser", (30, 30), Synchroniser, Preset, 0),
    path("shot", (30, 30), AsItIs, Shot, 0),
    path("shot, 60", (60, 60), AsItIs, Shot, 1),
    path("scene", (60, 60), AsItIs, Scene(WithTheFrame), 0),
    path("scene, rule, 25 in 60", (25, 60), ByRule, Scene(WithTheFrame), 0),
    path("scene ahead", (30, 30), AsItIs, Scene(DrawnAhead), 0),
    path("scene ahead, 60", (60, 60), AsItIs, Scene(DrawnAhead), 1),
    path("scene ahead, synchroniser", (30, 30), Synchroniser, Scene(DrawnAhead), 0),
    path("scene in a scene", (60, 60), AsItIs, SceneInAScene(WithTheFrame), 0),
    path("scene in a scene ahead", (60, 60), AsItIs, SceneInAScene(DrawnAhead), 1),
    path("cut", (30, 30), Synchroniser, CutToAScene(WithTheFrame), 0),
    path("cut, rule, 25 in 60", (25, 60), ByRule, CutToAScene(WithTheFrame), 0),
    path("cut, scene ahead", (30, 30), Synchroniser, CutToAScene(DrawnAhead), 0),
];

/// Those of a build with a GPU's code (no GPU is needed for them).
#[cfg(feature = "gpu")]
const WITH_GPU: &[Path] = &[path(
    "shot, cut out",
    (60, 60),
    AsItIs,
    Showing::ShotOnGpu,
    0,
)];
#[cfg(not(feature = "gpu"))]
const WITH_GPU: &[Path] = &[];

/// The `n`th of `a_second` a second, ns.
fn nth(n: u64, a_second: u32) -> u64 {
    n * 1_000_000_000 / u64::from(a_second)
}

/// When a source of `a_second` pictures takes picture `n`, ns.
fn taken(n: u32, a_second: u32) -> u64 {
    TAKEN_AFTER + nth(n.into(), a_second)
}

/// How far frame `k`'s moment is from where it should be, ns: a clock that follows another moves
/// it a little, both ways.
fn moved(k: u64) -> i64 {
    match k {
        0 => 0,
        _ => [0, 1_300, -700, 200, -2_000, 900, -100][k as usize % 7],
    }
}

/// What the program had. Times in ns from the first frame.
#[derive(Clone, Default)]
struct Seen {
    /// Each frame's picture: its number, and whether it has the flash.
    program: Vec<(u32, bool)>,
    /// The number of the picture the camera itself had in each frame.
    camera: Vec<u32>,
    /// Of some frames, by their number: the pictures in the multiview's tiles of the program
    /// and of the camera.
    tiles: Vec<(usize, [u32; 2])>,
    /// Where the clicks begin.
    clicks: Vec<i64>,
}

/// Picture `n`: ten bars across say its number, bright ones for one; the eleventh is the flash.
fn numbered(n: u32) -> Arc<Frame> {
    let (w, h) = SIZE;
    let code = n | (u32::from(n.is_multiple_of(APART)) << 10);
    let row: Vec<u8> = (0..w)
        .map(|x| {
            if (code >> (x * 11 / w)) & 1 == 1 {
                235
            } else {
                16
            }
        })
        .collect();
    let mut f = Frame::black(w, h);
    f.y_mut().copy_from_slice(&row.repeat(h));
    Arc::new(f)
}

/// The number, and the flash, of the picture in the part (x, y, width, height) of `f`.
fn read(f: &Frame, (x, y, w, h): (usize, usize, usize, usize)) -> (u32, bool) {
    let row = &f.y()[(y + h / 2) * f.width..];
    let bright = |bar: usize| row[x + (2 * bar + 1) * w / 22] > 125;
    let number = (0..10).map(|bar| u32::from(bright(bar)) << bar).sum();
    (number, bright(10))
}

/// All of a picture.
fn whole(f: &Frame) -> (usize, usize, usize, usize) {
    (0, 0, f.width, f.height)
}

/// Whether what the program had on its way `p` is what it is to have; and how much later than
/// its flash's frame each click is, ns (the middle one's).
fn judge(p: &Path, seen: &Seen) -> Result<i64, String> {
    let (source, program) = p.rates;
    let later = p.later as usize;
    let due = |k: usize| nth(k as u64, program);
    let frames: Vec<usize> = (later..seen.program.len())
        .filter(|&k| JUDGED.contains(&due(k)))
        .collect();
    if frames.len() < 30 {
        return Err(format!("{} frames", frames.len()));
    }
    // Each frame's picture, and in the multiview.
    let number = |k: usize| seen.program[k].0;
    for &k in &frames {
        let is = seen.camera[k - later];
        if number(k) != is {
            return Err(format!("frame {k}: picture {}, not {is}", number(k)));
        }
    }
    for &(k, tiles) in &seen.tiles {
        if tiles != [number(k), seen.camera[k]] {
            return Err(format!("frame {k}: {tiles:?} in the multiview"));
        }
    }
    // Every number once and in order, or as often as the rates ask for: `most` frames have
    // `new` pictures, each for as many frames as the next but for one.
    let mut runs = vec![1usize];
    for k in frames.windows(2) {
        match number(k[1]).wrapping_sub(number(k[0])) {
            0 => *runs.last_mut().expect("one") += 1,
            1 => runs.push(1),
            _ => {
                return Err(format!(
                    "frame {}: {} after {}",
                    k[1],
                    number(k[1]),
                    number(k[0])
                ));
            }
        }
    }
    let both = (1..=source).rfind(|n| source.is_multiple_of(*n) && program.is_multiple_of(*n));
    let both = both.unwrap_or(1);
    let (most, new) = ((program / both) as usize, (source / both) as usize);
    // (The first and the last are cut off by the time looked at.)
    let runs = runs.get(1..runs.len() - 1).unwrap_or_default();
    let even = runs
        .iter()
        .all(|r| (most / new..=most.div_ceil(new)).contains(r));
    if runs.len() < new || !even || runs.windows(new).any(|r| r.iter().sum::<usize>() != most) {
        return Err(format!(
            "{source} in {program}, each shown for so many frames: {runs:?}"
        ));
    }
    // The flashes, each by its first frame, and the clicks.
    let period = nth(1, program);
    let (held, early) = match p.shown {
        Held(ms) => (u64::from(ms) * MS, 0),
        Late(_) | LateScene(_) => (0, u64::from(p.later) * period),
        _ => (0, 0),
    };
    let mut off = Vec::new();
    for k in frames.windows(2) {
        let (n, flash) = seen.program[k[1]];
        if flash != n.is_multiple_of(APART) {
            return Err(format!("frame {}: a flash with picture {n}: {flash}", k[1]));
        }
        if !flash || number(k[0]) == n {
            continue;
        }
        // (No older than the way there and four frames ask for.)
        let (least, way) = (held + u64::from(p.later) * period, p.comes.trip(n));
        let age = due(k[1]).saturating_sub(taken(n, source));
        if !(least..=least + way + 4 * period).contains(&age) {
            return Err(format!("picture {n} is shown {age} ns after it was taken"));
        }
        let with = (due(k[1]) - early) as i64;
        let near = seen.clicks.iter().map(|c| c - with).min_by_key(|d| d.abs());
        off.push(near.ok_or("no click")?);
    }
    let half = (period.max(nth(1, source)) / 2) as i64;
    let (Some(&first), Some(&last)) = (off.iter().min(), off.iter().max()) else {
        return Err("no flash".into());
    };
    if off.len() < 2 || first < -half || last > half || last - first > APART_MOST {
        return Err(format!(
            "the clicks are so far from their flashes, ns: {off:?}"
        ));
    }
    // (One click for each flash, none twice.)
    let apart = nth(APART.into(), source) as i64;
    for c in seen.clicks.windows(2) {
        if (c[1] - c[0] - apart).abs() > APART_MOST && JUDGED.contains(&(c[0] as u64)) {
            return Err(format!("clicks {} ns apart", c[1] - c[0]));
        }
    }
    off.sort_unstable();
    Ok(off[off.len() / 2])
}

/// The camera: its sound in blocks of 10 ms, 2 to 4 ms on the network, and its pictures.
struct Camera {
    path: Path,
    rx: SourceIn,
    /// Its next block's first sample, and its next picture.
    block: SampleNo,
    picture: u32,
    /// Where its clicks are.
    clicks: Vec<SampleNo>,
}

/// The time given by hand: the first frame's moment, on each of the clocks.
#[derive(Clone, Copy)]
struct Start {
    at: Instant,
    mono: i64,
    base: Ns,
}

impl Camera {
    /// What has come by `now` goes to its input's `slot`, as the input's threads do it.
    fn until(&mut self, now: u64, t: &Timed, from: Start, slot: &Slot) {
        const BLOCK: usize = 480;
        loop {
            let end = (start_of(self.block + BLOCK as i64, RATE) - from.base) as u64;
            let on_its_way = [2, 4, 3, 2, 3][(self.block / BLOCK as i64) as usize % 5] * MS;
            let came = end + on_its_way;
            if came > now {
                break;
            }
            let at = t.clock.at(from.mono + came as i64);
            let account = at.outer(Account::taken(self.block, RATE, INNER));
            let stamp = ((start_of(self.block, RATE) - from.base) / 100) as i64;
            let mut x = [0f32; BLOCK];
            for (i, v) in x.iter_mut().enumerate() {
                let place = self.block + i as i64;
                if self.clicks.iter().any(|&c| (c..c + 48).contains(&place)) {
                    *v = 0.5;
                }
            }
            if (self.rx).arrived(Some(&account), RATE, Some(stamp), [&x, &x], &at) {
                *slot.sound.tap.lock_ok() = Some(self.rx.tap());
            }
            let came = idn_open_protocol::ptp::mono_ns();
            slot.sound.came_mono.store(came, Ordering::Relaxed);
            self.block += BLOCK as i64;
        }
        let (source, program) = self.path.rates;
        loop {
            let n = self.picture;
            let its = taken(n, source);
            let came = its + self.path.comes.trip(n);
            if came > now {
                return;
            }
            let at = from.at + Duration::from_nanos(came);
            if self.path.comes == Comes::RateRule {
                let k = came / nth(1, program);
                let due = from.at + Duration::from_nanos(nth(k, program));
                let clock = (due, Duration::from_nanos(nth(1, program)), k);
                let mut rule = slot.pics.rate.lock_ok();
                rule.note(Some(clock), (source, 1), (program, 1));
            }
            let f = numbered(n);
            comes(slot, (f.clone(), f), Some((its / 100) as i64), at, at);
            self.picture += 1;
        }
    }
}

/// The scene `id` as `drawer` draws it of what `from` shows.
fn drawn_of(
    id: u32,
    defs: &BTreeMap<u32, Vec<Item>>,
    from: &dyn Shows,
    drawer: &mut SceneDrawer,
) -> SceneMade {
    let mut drawn = BTreeMap::new();
    draw_scene(id, defs, from, SIZE.0, SIZE.1, 0, &mut drawn, drawer);
    drawn.remove(&id).expect("drawn")
}

/// Sends the camera's pictures and sound down the way `path`; each frame's picture leaves
/// `leaves` after it is due. `tiles`: some frames' multiviews are looked at too.
fn follow(path: &Path, leaves: Duration, tiles: bool) -> Seen {
    let (source, program) = path.rates;
    let (sw, inputs, ids) = taken_out(path.name, SIZE, |sw| {
        let add = |name: &str, source| sw.add_input(name, source).unwrap();
        let camera = add("Camera", Source::Colour(Ycc::BLACK));
        if let Held(ms) = path.shown {
            sw.input_delays(camera, ms, 0).unwrap();
        }
        let other = match path.shown {
            Late(by_ms) => Source::Delay {
                input: camera,
                by_ms,
            },
            Preset => Source::Ptz { camera, preset: 1 },
            // (Without its worker below: only this makes its pictures.)
            Shot => Source::Virtual {
                input: camera,
                view: View::WHOLE,
            },
            #[cfg(feature = "gpu")]
            Showing::ShotOnGpu => Source::Virtual {
                input: camera,
                view: View::WHOLE,
            },
            _ => Source::Feed,
        };
        let is_shot = matches!(other, Source::Virtual { .. });
        let other = add("Other", other);
        if is_shot {
            let worker = sw.slot(other).unwrap();
            worker.link.stop.store(true, Ordering::Relaxed);
        }
        let inner = match path.shown {
            LateScene(by_ms) => Source::Delay {
                input: other,
                by_ms,
            },
            _ => Source::Feed,
        };
        vec![camera, other, add("Inner", inner)]
    });
    let [camera, other, inner] = ids[..] else {
        panic!("three inputs")
    };
    let sh = &sw.shared;
    let (w, h) = SIZE;
    // Scenes of two layers: drawn, not passed through. (The patch is below the bars' middle.)
    let of = |id: u32| {
        let layer = Item {
            source: ItemSource::Input(id),
            ..Default::default()
        };
        let patch = Item {
            source: ItemSource::Colour(Ycc::WHITE),
            rect: (0.9, 0.9, 0.1, 0.1),
            ..Default::default()
        };
        vec![layer, patch]
    };
    let (defs, scene) = match path.shown {
        Scene(how) | CutToAScene(how) => (BTreeMap::from([(other, of(camera))]), Some(how)),
        LateScene(_) => {
            let scene = BTreeMap::from([(other, of(camera))]);
            (scene, Some(WithTheFrame))
        }
        SceneInAScene(how) => {
            let both = [(other, of(inner)), (inner, of(camera))];
            (BTreeMap::from(both), Some(how))
        }
        _ => (BTreeMap::new(), None),
    };
    let defs = Arc::new(defs);
    let made_ahead = scene == Some(DrawnAhead) || path.shown == Shot;

    let t = Arc::new(Timed::new(RATE));
    let period = Duration::from_nanos(nth(1, program));
    let mut plan = TimedPlan::new(t.clone(), period);
    // (An hour from now: nothing made here is late by the machine's own clock.)
    let start = Instant::now() + Duration::from_secs(3600);
    let mono = mono_of(start);
    let from = Start {
        at: start,
        mono,
        base: t.clock.at(mono).now,
    };
    if path.comes == Comes::Synchroniser {
        inputs::sync_on_for_test(&inputs[&camera], start, (program.into(), 1));
    }
    let clicks = (0u32..)
        .map(|n| taken(n * APART, source))
        .take_while(|&at| at < ALL)
        .map(|at| sample_at(from.base + Ns::from(at), RATE));
    let mut cam = Camera {
        path: *path,
        rx: t.source(),
        block: sample_at(from.base, RATE) + 1,
        picture: 0,
        clicks: clicks.collect(),
    };
    let mut state = sh.state.lock_ok().clone();
    state.audio = match path.shown {
        Late(_) | LateScene(_) => AudioSource::Input(camera),
        _ => AudioSource::FollowProgram,
    };
    state.last_stage.on = false;
    let layout =
        [(TileKind::Program, 0.0), (TileKind::Input(camera), 0.5)].map(|(kind, x)| TileSpec {
            kind,
            rect: (x, 0.0, 0.5, 0.5),
            label: false,
            tally: false,
        });
    let black = Arc::new(Frame::black(w, h));
    let mut drawer = SceneDrawer::default();
    let mut seen = Seen::default();
    let (mut began, mut sound) = (None::<SampleNo>, Vec::<f32>::new());
    // The next frame, the next one something is made ahead for, and the sound's next turn.
    let (mut k, mut ahead, mut turn) = (0u64, 1u64, 0u64);
    loop {
        let due = nth(k, program);
        let wake = nth(ahead, program) - nth(1, program) / 2;
        let now = due.min(wake).min(turn);
        if now > ALL {
            break;
        }
        cam.until(now, &t, from, &inputs[&camera]);
        if now == wake {
            let frame = (start + Duration::from_nanos(nth(ahead, program)), period);
            ahead += 1;
            if path.shown == Shot {
                let slot = &inputs[&camera];
                let its = slot.pics.store.lock_ok().at(frame.0, hold_of(slot));
                if let Some(d) = its
                    && let Some(f) = d.frame
                {
                    let inside = made_of(camera, d.time, d.inside.as_ref());
                    store_for(&inputs[&other], f, frame, inside);
                }
            } else if made_ahead {
                let shows = Ahead {
                    inputs: &inputs,
                    frame,
                };
                let made = drawn_of(other, &defs, &shows, &mut drawer);
                store_for(&inputs[&other], made.pic, frame, Some(made.inside));
            }
            continue;
        }
        if now == due {
            // A frame, in the frame clock's order.
            // (Its moment is off by a little, one way and the other.)
            let at = start + Duration::from_nanos(due.saturating_add_signed(moved(k)));
            state.program = Some(match path.shown {
                Itself | Held(_) => camera,
                LateScene(_) => inner,
                CutToAScene(_) if (k / 40).is_multiple_of(2) => camera,
                _ => other,
            });
            let mut pics = Pictures::pick(&inputs, at, period);
            let delays = Delays::of(&pics, leaves, [state.program, None], |id| {
                if made_ahead && id == other {
                    MadeOf::Before
                } else {
                    MadeOf::ThisFrame
                }
            });
            plan.plan(sh, &state, &inputs, &defs, &delays, at);
            if scene == Some(WithTheFrame) {
                let made = drawn_of(other, &defs, &pics, &mut drawer);
                let both = (made.pic.clone(), made.pic);
                pics.drawn(other, both, made.inside, (at, period));
            }
            #[allow(unused_mut)]
            let mut out = {
                let pic = picker(&pics, &black, w, h, S422);
                match cpu_compose(&state, &pics, w, h, &pic) {
                    Composed::Shared(f) => f,
                    Composed::Owned(f) => Arc::new(f),
                }
            };
            #[cfg(feature = "gpu")]
            if path.shown == Showing::ShotOnGpu {
                let run = ViewRun {
                    from: View::WHOLE,
                    to: View::WHOLE,
                    start,
                    secs: 0.0,
                };
                let views = BTreeMap::from([(other, run)]);
                let scene = gpu_scene(&state, &pics, w, h, &black, &views, at);
                out = scene.program.pic;
            }
            seen.program.push(read(&out, whole(&out)));
            let its = pics.picture(camera).unwrap_or_else(|| black.clone());
            seen.camera.push(read(&its, whole(&its)).0);
            if tiles && JUDGED.contains(&due) && k.is_multiple_of(53) {
                let mut job = MultiviewJob::for_test((&state, &layout[..]), &pics, defs.clone());
                multiview_frame(sh, &mut job, out.clone(), &black, &mut None);
                let all = sh.mv.multiview.lock_ok().1.clone().expect("drawn");
                // (A margin of 4 pixels about each picture.)
                let of = layout.each_ref().map(|tile| {
                    let r = tile.pixels();
                    read(&all, (r.x + 4, r.y + 4, r.w - 8, r.h - 8)).0
                });
                seen.tiles.push((k as usize, of));
            }
            k += 1;
            continue;
        }
        turn += MS;
        let mut mix = t.mix.lock_ok();
        let orders = t.orders_rx.lock_ok();
        while let Ok(ask) = orders.try_recv() {
            mix.ask(ask);
        }
        let at = t.clock.at(mono + now as i64);
        mix.step(at.now, INNER, |id, g| {
            let next = *began.get_or_insert(g.account.first) + sound.len() as i64;
            assert_eq!(
                (id, g.account.first),
                (PROGRAM, next),
                "a hole in the numbers"
            );
            let mut x = vec![0.0; g.len];
            assert!(t.program[0].read(g.account.first, &mut x).whole());
            sound.extend(x);
        });
        while mix.take_gone().is_some() {}
    }
    let began = began.expect("sound");
    let mut loud = false;
    for (i, v) in sound.iter().enumerate() {
        let was = std::mem::replace(&mut loud, *v > 0.25);
        if loud && !was {
            let at = start_of(began + i as i64, RATE) - from.base;
            seen.clicks.push(at as i64);
        }
    }
    seen
}

/// Down every way a source has to the program, each frame shows the picture it is to show, every
/// number once and in order or as often as the rates ask for, in the multiview too; and each
/// click is with its flash, at one distance from start to end. The same where the frame's
/// picture leaves a frame after it is due, as a GPU's does, and where the switcher is set to
/// read it out in its own turn.
#[test]
fn pictures_and_sound_stay_together_on_every_path() {
    let all: Vec<&Path> = PATHS.iter().chain(WITH_GPU).collect();
    std::thread::scope(|s| {
        for some in all.chunks(all.len().div_ceil(4)) {
            s.spawn(move || {
                for p in some {
                    let frame = Duration::from_nanos(nth(1, p.rates.1));
                    // (Whether the GPU composes, and the setting.)
                    let ways = [(false, false), (true, false), (true, true)];
                    let ways = ways.map(|(on_gpu, same_frame)| {
                        let cfg = SwitcherConfig {
                            same_frame,
                            ..Default::default()
                        };
                        leaves_after(on_gpu, same_frame_set(&cfg), frame)
                    });
                    // (The third is the first again: looked at once.)
                    assert_eq!(ways[2], ways[0]);
                    let off =
                        [(ways[2], true), (ways[1], false)].map(|(leaves, tiles)| {
                            match judge(p, &follow(p, leaves, tiles)) {
                                Ok(off) => off,
                                Err(e) => panic!("{}, leaving {leaves:?} late: {e}", p.name),
                            }
                        });
                    let apart = (off[0] - off[1]).abs();
                    assert!(apart <= APART_MOST, "{}: {off:?}", p.name);
                }
            });
        }
    });
}

/// What is wrong is seen: a picture left out, one shown twice, one of another frame, a click too
/// far off, one that wanders, one that is missing, and a multiview of another picture.
#[test]
fn what_is_not_together_is_seen() {
    let p = path("made up", (30, 30), AsItIs, Itself, 0);
    // (Each picture shown a frame after its number's.)
    let flash = |n: u32| (n, n.is_multiple_of(APART));
    let camera: Vec<u32> = (0..195u32).map(|k| k.saturating_sub(1)).collect();
    let good = Seen {
        program: camera.iter().map(|&n| flash(n)).collect(),
        tiles: vec![(100, [99, 99])],
        clicks: (0..8)
            .map(|i| nth(i * 25 + 1, 30) as i64 + 1_000_000)
            .collect(),
        camera,
    };
    assert_eq!(judge(&p, &good), Ok(1_000_000));
    let wrong = |what: &str, change: &dyn Fn(&mut Seen)| {
        let mut seen = good.clone();
        change(&mut seen);
        assert!(judge(&p, &seen).is_err(), "{what}");
    };
    wrong("not the camera's", &|s| s.program[120] = flash(118));
    wrong("shown twice", &|s| {
        s.camera[120] = 118;
        s.program[120] = flash(118);
    });
    wrong("a frame later from there on", &|s| {
        for k in 120..195 {
            s.camera[k] -= 1;
            s.program[k] = flash(s.camera[k]);
        }
    });
    wrong("all clicks 20 ms off", &|s| {
        s.clicks.iter_mut().for_each(|c| *c += 20_000_000);
    });
    wrong("a click that wanders", &|s| s.clicks[5] += 2_000_000);
    wrong("a click missing", &|s| {
        s.clicks.remove(5);
    });
    wrong("another picture in the multiview", &|s| {
        s.tiles[0].1 = [99, 98]
    });
}
