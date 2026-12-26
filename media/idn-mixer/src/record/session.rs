//! A recording opened to play ([`Session`]): its tracks, edit list and growing files.

use super::*;

/// A recording to play: its files, which desk input each channel goes to, its length.
pub struct Session {
    pub(super) files: Vec<TrackIn>,
    pub(super) labels: Vec<String>,
    pub rate: u32,
    /// Its length: the recording's, or with an edit list ([`Session::set_plan`]) the
    /// timeline's.
    pub frames: u64,
    /// The recording's own length.
    pub(super) recorded: u64,
    /// The edit list it is read through (§M.37): places are then the timeline's.
    pub(super) plan: Option<Arc<edit::play::Plan>>,
    /// The stretchers of the list's time-stretched regions being played, by region.
    pub(super) stretched: std::collections::HashMap<String, Runner>,
    /// What those regions are fed past their edges, by region (read when first needed).
    pub(super) ends: std::collections::HashMap<String, Option<Ends>>,
    /// The frame the files are at (read up to): where a track whose file comes later is
    /// taken from.
    pub(super) at: u64,
    /// The folder of a recording another desk is still making, followed as it grows
    /// ([`Session::look`]); `None` once it is finished, or for one that was.
    pub(super) follow: Option<PathBuf>,
    /// The folder of one whose desk paused for longer than [`GONE_AFTER`] and hasn't ended
    /// it: looked at still, and followed again once it goes on (a disk that stalled for ten
    /// seconds ended the following for good).
    pub(super) paused: Option<PathBuf>,
    /// The length it will have (frames), while it is followed and its mark says so: a
    /// copy still being fetched of a recording that is finished where it comes from.
    pub(super) whole: Option<u64>,
}

impl Session {
    /// A folder: by its `session.json` (each track to the input it was recorded from), or
    /// its WAV files by name, their channels to desk inputs 1, 2, … in order. A track the
    /// manifest names whose file isn't there is silent ([`Session::missing`]); one left by
    /// a desk that stopped before it finished it has its tracks' lengths from their sizes
    /// (their headers stayed behind).
    pub fn open(dir: &Path) -> io::Result<Session> {
        let mut files = Vec::new();
        let mut labels = Vec::new();
        let folder = RecordingFolder::new(dir);
        let manifest = match folder.manifest() {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(e),
            m => m.ok(),
        };
        if let Some(m) = &manifest {
            for t in m.tracks() {
                let Some(file) = t.file_anywhere() else {
                    return Err(idn_common::err::invalid_data(format!(
                        "{:?}: not a file in the session's folder",
                        t.file_said()
                    )));
                };
                // (At most the desk's largest: a huge number overflowed.)
                let input = t.value()["input"].as_u64().unwrap_or(1).clamp(1, 4096) as usize - 1;
                let path = dir.join(file);
                // (Not there: silent, one channel as a desk records them, until it comes.)
                let parts = match Parts::open(&path) {
                    Ok(w) => Some(w),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                };
                labels.push(format!("{} → In {}", t.name().unwrap_or(file), input + 1));
                let ch = parts.as_ref().map_or(1, |w| w.channels as usize);
                files.push(TrackIn {
                    file: file.to_owned(),
                    path,
                    parts,
                    map: (input..input + ch).collect(),
                    next: None,
                    number: t
                        .channel()
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(files.len() as u32 + 1),
                });
            }
        } else {
            let mut next = 0;
            for p in folder.wav_files()? {
                let w = Parts::open(&p)?;
                let ch = w.channels as usize;
                let name = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                labels.push(if ch == 1 {
                    format!("{name} → In {}", next + 1)
                } else {
                    format!("{name} → In {}–{}", next + 1, next + ch)
                });
                files.push(TrackIn {
                    file: p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: p,
                    parts: Some(w),
                    map: (next..next + ch).collect(),
                    next: None,
                    number: files.len() as u32 + 1,
                });
                next += ch;
            }
        }
        let rates: Vec<u32> = files
            .iter()
            .filter_map(|t| t.parts.as_ref().map(|w| w.rate))
            .collect();
        let Some(&rate) = rates.first() else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no recording here"));
        };
        if rates.iter().any(|&r| r != rate) {
            return Err(idn_common::err::invalid_data("its files' rates differ"));
        }
        // (Two tracks of one number: by their order instead.)
        let mut numbers: Vec<u32> = files.iter().map(|t| t.number).collect();
        numbers.sort_unstable();
        numbers.dedup();
        if numbers.len() != files.len() {
            for (i, t) in files.iter_mut().enumerate() {
                t.number = i as u32 + 1;
            }
        }
        if left_unfinished(dir) {
            for w in files.iter_mut().filter_map(|t| t.parts.as_mut()) {
                w.look(false, true);
            }
        }
        let mut s = Session {
            files,
            labels,
            rate,
            frames: 0,
            recorded: 0,
            plan: None,
            stretched: std::collections::HashMap::new(),
            ends: std::collections::HashMap::new(),
            at: 0,
            follow: None,
            paused: None,
            whole: None,
        };
        let frames = s.lengths().max();
        s.recorded = frames.unwrap_or(0);
        s.frames = s.recorded;
        Ok(s)
    }

    /// The recording's own length, frames (with an edit list too).
    pub fn recorded(&self) -> u64 {
        self.recorded
    }

    /// Its tracks, by the number an edit list's lanes have them by (the manifest's
    /// `channel`; without one, from 1 in the folder's order), each with the frames it holds now: while the recording is
    /// followed what every track has, else the track's own (0: its file isn't there).
    pub fn lanes(&self) -> Vec<(u32, u64)> {
        (0..self.files.len())
            .map(|i| (self.files[i].number, self.lane_len(i)))
            .collect()
    }

    /// What is recorded, as an edit list's operations need to know it (no zero
    /// crossings: [`edit::Ground::zero`] answers none).
    pub fn ground(&self) -> edit::Lengths {
        edit::Lengths {
            tracks: self.lanes().into_iter().collect(),
            frames: Some(self.recorded),
            growing: self.follow.is_some(),
        }
    }

    pub(super) fn lane_len(&self, track: usize) -> u64 {
        if self.follow.is_some() {
            return self.recorded;
        }
        self.files[track].parts.as_ref().map_or(0, |p| p.frames)
    }

    pub(super) fn lane_len_of(&self, lane: edit::Lane) -> u64 {
        match lane {
            edit::Lane::All => self.recorded,
            edit::Lane::Track(n) => self
                .files
                .iter()
                .position(|t| t.number == n)
                .map_or(0, |i| self.lane_len(i)),
        }
    }

    /// Read through an edit list from now on (`None`: as recorded): [`Session::seek`]
    /// and [`Session::read`] are then on the list's timeline, and `frames` its length.
    /// The place it is at stays, as a place on the new timeline.
    pub fn set_plan(&mut self, plan: Option<Arc<edit::play::Plan>>) {
        self.plan = plan;
        self.stretched.clear();
        self.ends.clear();
        for t in &mut self.files {
            t.next = None;
        }
        self.measure();
    }

    /// Its length: the timeline's with an edit list, else the recording's.
    pub(super) fn measure(&mut self) {
        self.frames = match &self.plan {
            Some(p) => p.frames(|lane| self.lane_len_of(lane)),
            None => self.recorded,
        };
    }

    /// A track's samples of the recording from frame `from`, into `into` (a list a
    /// channel, filled; silence past the file's end and for a file that isn't there).
    pub(super) fn fetch(t: &mut TrackIn, from: u64, into: &mut [Vec<f32>]) -> io::Result<()> {
        let Some(p) = &mut t.parts else {
            return Ok(());
        };
        let n = into.first().map_or(0, Vec::len);
        if t.next != Some(from) {
            p.seek(from)?;
        }
        for c in into.iter_mut() {
            c.clear();
        }
        let got = p.read(n, into);
        for c in into.iter_mut() {
            c.resize(n, 0.0);
        }
        t.next = got.as_ref().ok().map(|g| from + *g as u64);
        got.map(|_| ())
    }

    /// A stretched region of track `t` as its stretcher is fed it, for `into`'s span
    /// from frame `from` (in the stretcher's frames: the region's own samples are `x..y`
    /// there, read from the recording `shift` frames on), added into `into`: inside it
    /// the recording, past its edges (within `lo..hi`) its `ends` repeated, nothing
    /// from around it. `ends` is read when first needed, the track `len` long, for a
    /// stretcher of frame length `frame`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn feed_region(
        t: &mut TrackIn,
        len: u64,
        from: i64,
        (x, y): (i64, i64),
        (lo, hi): (i64, i64),
        shift: i64,
        ends: &mut Option<Ends>,
        frame: usize,
        into: &mut [Vec<f32>],
    ) -> io::Result<()> {
        let to = from + into.first().map_or(0, Vec::len) as i64;
        Session::fetch_span(t, from + shift, (x + shift, y + shift), len, into)?;
        let before = (from.max(lo), to.min(x));
        let after = (from.max(y), to.min(hi));
        if before.0 >= before.1 && after.0 >= after.1 {
            return Ok(());
        }
        if ends.is_none() {
            let start = u64::try_from(x + shift).unwrap_or(0);
            let source = u64::try_from(y - x).unwrap_or(0);
            *ends = Some(Ends::read(t, start, source, len, frame)?);
        }
        let Some(e) = ends.as_ref() else {
            return Ok(());
        };
        for (c, o) in into.iter_mut().enumerate() {
            for ((a, b), edge, tile) in [(before, x, e.head.get(c)), (after, y, e.tail.get(c))] {
                let Some(tile) = tile.filter(|t| !t.is_empty()) else {
                    continue;
                };
                let n = tile.len() as i64;
                for q in a..b {
                    o[(q - from) as usize] += tile[(q - edge).rem_euclid(n) as usize];
                }
            }
        }
        Ok(())
    }

    /// A track's samples of the recording for `into`'s span from frame `from` (before
    /// the recording's start when negative) added into `into`, only those inside
    /// `lo..hi` (and the recording, `0..len`); the rest of it left as it is.
    pub(super) fn fetch_span(
        t: &mut TrackIn,
        from: i64,
        (lo, hi): (i64, i64),
        len: u64,
        into: &mut [Vec<f32>],
    ) -> io::Result<()> {
        let want = into.first().map_or(0, Vec::len) as i64;
        let len = i64::try_from(len).unwrap_or(i64::MAX);
        let (x, y) = (from.max(lo).max(0), (from + want).min(hi).min(len));
        if x >= y {
            return Ok(());
        }
        let mut part = vec![vec![0f32; (y - x) as usize]; into.len()];
        Session::fetch(t, x as u64, &mut part)?;
        for (o, v) in into.iter_mut().zip(&part) {
            for (o, v) in o[(x - from) as usize..(y - from) as usize]
                .iter_mut()
                .zip(v)
            {
                *o += *v;
            }
        }
        Ok(())
    }

    /// The lengths of the tracks there.
    pub(super) fn lengths(&self) -> impl Iterator<Item = u64> + '_ {
        self.files
            .iter()
            .filter_map(|t| t.parts.as_ref().map(|w| w.frames))
    }

    /// The recording in `dir` as it is now: one another desk is still making (its
    /// growing mark, changed within [`GONE_AFTER`], and not made by a desk of this
    /// program) followed as it grows, its length what every track has on the disk
    /// ([`Session::look`]); else as [`Session::open`] opens it.
    pub fn open_now(dir: &Path) -> io::Result<Session> {
        let mut s = Session::open(dir)?;
        if !made_here(dir) {
            match making(dir) {
                Making::Now => {
                    s.follow = Some(dir.to_owned());
                    s.look();
                }
                Making::Paused => s.paused = Some(dir.to_owned()),
                Making::Ended | Making::Unknown => {}
            }
        }
        Ok(s)
    }

    /// Whether [`look`](Self::look) is to be called now and then: it follows a recording
    /// being made, or one that may go on.
    pub fn looking(&self) -> bool {
        self.follow.is_some() || self.paused.is_some()
    }

    /// Whether it follows a recording being made.
    pub fn following(&self) -> bool {
        self.follow.is_some()
    }

    /// A recording being made looked at again (§M.36): each track's length from its
    /// files' sizes now (never their headers), a track's new parts found, the length the
    /// shortest track's; a track whose file wasn't there taken in once its file is there
    /// and as far as the others are. Once it is no longer being made ([`being_made`]: its
    /// growing mark gone, or nothing of it changed within [`GONE_AFTER`]), the final
    /// lengths, from the sizes still (short of a finished track's marker chunks: a desk
    /// that stopped before it finished left its headers behind, so all that was written
    /// is played), the length the longest track's, and it is followed no more; again when
    /// it goes on before the library's rule takes it as ended ([`Making::Paused`]). While
    /// its folder can't be looked at, it stays as it was. Nothing for a recording not
    /// followed.
    pub fn look(&mut self) {
        let Some(dir) = self.follow.clone().or_else(|| self.paused.clone()) else {
            return;
        };
        let dir = &dir;
        let state = making(dir);
        let growing = match state {
            Making::Unknown => return,
            Making::Now => true,
            Making::Paused | Making::Ended => false,
        };
        // (Paused, and looked at so before: its lengths are the final ones already.)
        if self.follow.is_none() && !growing {
            if state == Making::Ended {
                self.paused = None;
            }
            return;
        }
        for t in &mut self.files {
            if let Some(p) = &mut t.parts {
                p.look(growing, true);
                continue;
            }
            // (One channel at this rate, as the manifest's tracks are; taken where the
            // others are, once it has that much: a seek short of that would leave it
            // behind them as it grows.)
            let Ok(mut p) = Parts::open(&t.path) else {
                continue;
            };
            p.look(growing, true);
            let fits = usize::from(p.channels) == t.map.len() && p.rate == self.rate;
            if fits && (p.frames >= self.at || !growing) && p.seek(self.at).is_ok() {
                t.parts = Some(p);
            }
        }
        let frames = if growing {
            self.lengths().min()
        } else {
            self.lengths().max()
        };
        self.recorded = frames.unwrap_or(0);
        // (A copy still being fetched of a finished recording says how long it will be.)
        self.whole = idn_library::recording::whole_seconds(dir)
            .filter(|_| growing)
            .map(|s| (s * f64::from(self.rate)) as u64);
        self.follow = growing.then(|| dir.clone());
        self.paused = (state == Making::Paused).then(|| dir.clone());
        self.measure();
    }

    /// Every track's label (`Name → In N`), those whose files aren't there too.
    pub fn labels(&self) -> Vec<String> {
        self.labels.clone()
    }

    /// The labels of the tracks there.
    pub fn labels_there(&self) -> Vec<String> {
        self.files
            .iter()
            .zip(&self.labels)
            .filter(|(t, _)| t.parts.is_some())
            .map(|(_, l)| l.clone())
            .collect()
    }

    /// The files of the tracks the manifest names that aren't there (silent).
    pub fn missing(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|t| t.parts.is_none())
            .map(|t| t.file.clone())
            .collect()
    }

    /// The desk inputs those tracks play to.
    pub fn missing_inputs(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .files
            .iter()
            .filter(|t| t.parts.is_none())
            .flat_map(|t| t.map.iter().copied())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The desk inputs it plays to.
    pub fn inputs(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .files
            .iter()
            .flat_map(|t| t.map.iter().copied())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The desk input each of a block's tracks plays to, in its order ([`Session::read`]):
    /// those `inputs` has.
    pub(super) fn order(&self, inputs: usize) -> Vec<usize> {
        self.files
            .iter()
            .flat_map(|t| t.map.iter().copied())
            .filter(|&i| i < inputs)
            .collect()
    }

    pub(crate) fn seek(&mut self, frame: u64) -> io::Result<()> {
        self.at = frame;
        // (Through an edit list each region's read finds its own place in the files.)
        if self.plan.is_some() {
            return Ok(());
        }
        for w in self.files.iter_mut().filter_map(|t| t.parts.as_mut()) {
            w.seek(frame)?;
        }
        Ok(())
    }

    /// [`Session::read`] through the edit list: each track's lane over the next `n`
    /// frames of the timeline. A time-stretched region goes through a stretcher of its
    /// own; a span stretched on every lane together through one for all its tracks.
    pub(super) fn read_edited(
        &mut self,
        plan: &edit::play::Plan,
        n: usize,
        inputs: usize,
    ) -> io::Result<Option<Block>> {
        let any = self.at < self.frames;
        let (at, rate) = (self.at, self.rate);
        let lens: Vec<u64> = (0..self.files.len()).map(|i| self.lane_len(i)).collect();
        let (files, runners, ends) = (&mut self.files, &mut self.stretched, &mut self.ends);
        let mut all: Vec<Vec<Vec<f32>>> = files
            .iter()
            .map(|t| vec![vec![0f32; n]; t.map.len()])
            .collect();
        let mut scratch = Vec::new();
        // The stretchers used in this block: the others are let go.
        let mut live: Vec<&str> = Vec::new();
        for (i, t) in files.iter_mut().enumerate().filter(|_| any) {
            let (len, chans) = (lens[i], &mut all[i]);
            let lane = edit::Lane::Track(t.number);
            plan.lane_into(lane, len, at, chans, &mut scratch, &mut |from, into| {
                Session::fetch(t, from, into)
            })?;
            for p in plan.touching(lane, at, n as u64, len) {
                let (a, b) = (p.at.max(at), p.end_now(len).min(at + n as u64));
                if !p.stretched || p.group.is_some() || p.gain == 0.0 || a >= b {
                    continue;
                }
                live.push(&p.id);
                let r = runners
                    .entry(p.id.clone())
                    .or_insert_with(|| Runner::new(chans.len(), rate));
                let source = p.source.unwrap_or(0);
                let ratio = source as f64 / (p.end_now(len) - p.at).max(1) as f64;
                // (Fed the region's own samples alone, in the recording's frames, its
                // ends repeated past its edges.)
                let (x, frame) = (i64::try_from(p.start).unwrap_or(i64::MAX), r.frame_len());
                let own = (x, x + i64::try_from(source).unwrap_or(0));
                let end = ends.entry(p.id.clone()).or_default();
                let made = r.pull(
                    a,
                    (b - a) as usize,
                    ratio,
                    p.source_at(a, len),
                    &mut |from, into| {
                        let every = (i64::MIN, i64::MAX);
                        Session::feed_region(t, len, from, own, every, 0, end, frame, into)
                    },
                )?;
                let off = (a - at) as usize;
                for (o, m) in chans.iter_mut().zip(made) {
                    for (k, (x, y)) in o[off..].iter_mut().zip(m).enumerate() {
                        *x += *y * p.gain_now(a + k as u64, len);
                    }
                }
            }
        }
        for (gi, g) in plan.groups().iter().enumerate().filter(|_| any) {
            let (a, b) = (g.at.max(at), g.end.min(at + n as u64));
            if a >= b {
                continue;
            }
            // The tracks with regions in the group, each with them.
            let members: Vec<(usize, Vec<&edit::play::Piece>)> = files
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let lane = plan.lane(edit::Lane::Track(t.number));
                    let of = |p: &&edit::play::Piece| p.group.is_some_and(|(x, _)| x == gi);
                    (i, lane.iter().filter(of).collect::<Vec<_>>())
                })
                .filter(|(_, p)| !p.is_empty())
                .collect();
            let channels: usize = members.iter().map(|(i, _)| files[*i].map.len()).sum();
            if channels == 0 {
                continue;
            }
            live.push(&g.id);
            let r = runners
                .entry(g.id.clone())
                .or_insert_with(|| Runner::new(channels, rate));
            if r.sx.channels() != channels {
                *r = Runner::new(channels, rate);
            }
            let len = (g.end - g.at).max(1);
            let ratio = g.source as f64 / len as f64;
            let first =
                u64::try_from(u128::from(a - g.at) * u128::from(g.source) / u128::from(len))
                    .unwrap_or(u64::MAX);
            // (What the stretcher is fed: the group as it was before the stretch, every
            // region's own recording at its place in it, its ends repeated on past its
            // edges where nothing else of the track is: before the group, after it, and
            // half way into a hole each side. Nothing from outside the regions. Where
            // it is heard the regions' gains say after the stretch.)
            let (reach, frame) = (i64::try_from(r.reach()).unwrap_or(i64::MAX), r.frame_len());
            let spans: Vec<Vec<Span>> = members
                .iter()
                .map(|(_, pieces)| {
                    let edge = |p: &edit::play::Piece| {
                        let before = i64::try_from(p.group.map_or(0, |g| g.1)).unwrap_or(0);
                        (
                            before,
                            before + i64::try_from(p.source.unwrap_or(0)).unwrap_or(0),
                        )
                    };
                    (0..pieces.len())
                        .map(|j| {
                            let (x, y) = edge(pieces[j]);
                            let lo = match j.checked_sub(1).map(|h| edge(pieces[h]).1) {
                                Some(e) => x - (x - e - (x - e) / 2).clamp(0, reach),
                                None => x - reach,
                            };
                            let hi = match pieces.get(j + 1).map(|&q| edge(q).0) {
                                Some(s) => y + ((s - y) / 2).clamp(0, reach),
                                None => y + reach,
                            };
                            let shift = i64::try_from(pieces[j].start).unwrap_or(i64::MAX) - x;
                            (x, y, lo, hi, shift)
                        })
                        .collect()
                })
                .collect();
            for (_, pieces) in &members {
                for p in pieces {
                    ends.entry(p.id.clone()).or_default();
                }
            }
            let mut feed = |from: i64, into: &mut [Vec<f32>]| -> io::Result<()> {
                let mut c0 = 0;
                for ((i, pieces), spans) in members.iter().zip(&spans) {
                    let ch = files[*i].map.len();
                    for (p, &(x, y, lo, hi, shift)) in pieces.iter().zip(spans) {
                        let Some(end) = ends.get_mut(&p.id) else {
                            continue;
                        };
                        Session::feed_region(
                            &mut files[*i],
                            lens[*i],
                            from,
                            (x, y),
                            (lo, hi),
                            shift,
                            end,
                            frame,
                            &mut into[c0..c0 + ch],
                        )?;
                    }
                    c0 += ch;
                }
                Ok(())
            };
            let made = r.pull(a, (b - a) as usize, ratio, first, &mut feed)?;
            let off = (a - at) as usize;
            let mut c0 = 0;
            for (i, pieces) in &members {
                for o in all[*i].iter_mut() {
                    for (k, (x, y)) in o[off..].iter_mut().zip(&made[c0]).enumerate() {
                        let t = a + k as u64;
                        let p = pieces.iter().find(|p| p.at <= t && t < p.end_now(lens[*i]));
                        *x += *y * p.map_or(0.0, |p| p.gain_now(t, lens[*i]));
                    }
                    c0 += 1;
                }
            }
        }
        runners.retain(|id, _| live.contains(&id.as_str()));
        let mut out = Vec::new();
        for (t, mut chans) in files.iter().zip(all) {
            for (c, &input) in t.map.iter().enumerate() {
                if input < inputs {
                    out.push((input, std::mem::take(&mut chans[c])));
                }
            }
        }
        self.at += n as u64;
        Ok(any.then_some(out))
    }

    /// The next `n` frames, by desk input (`inputs` lists, each `n` long; silence past a
    /// file's end, and for a track whose file isn't there); `None` at the end.
    pub(crate) fn read(&mut self, n: usize, inputs: usize) -> io::Result<Option<Block>> {
        if let Some(plan) = self.plan.clone() {
            return self.read_edited(&plan, n, inputs);
        }
        let mut any = false;
        let mut out = Vec::new();
        for t in &mut self.files {
            let mut chans = vec![Vec::with_capacity(n); t.map.len()];
            if let Some(w) = &mut t.parts {
                any |= w.read(n, &mut chans)? > 0;
            }
            for (c, &input) in t.map.iter().enumerate() {
                if input < inputs {
                    let mut v = std::mem::take(&mut chans[c]);
                    v.resize(n, 0.0);
                    out.push((input, v));
                }
            }
        }
        self.at += n as u64;
        Ok(any.then_some(out))
    }
}
