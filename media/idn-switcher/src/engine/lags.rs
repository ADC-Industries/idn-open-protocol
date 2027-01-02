//! How old the inputs' pictures are as they are shown, and which input's age the program's
//! sound is placed by.

/// So many of them are looked at.
const LAGS: usize = 15;

/// How long after an input's pictures were taken they are shown, one for each of its last 15
/// pictures, by the first frame that shows it.
///
/// A picture shown again is no new lag: the frame clock has gone on by a frame since. (Counted,
/// a source of half the program's frames gave two lags a frame apart in turn, eight of the one
/// and seven of the other in the window, and with each frame the other way round.)
///
/// What counts is their median: where pictures arrive close to the frame clock's tick, some
/// frames show a picture one newer than the rest, and a smoothed mean put the sound a few ms
/// off for every frame (+4 ms); the median follows what most pictures show, and a real change
/// within 8 of them.
#[derive(Default)]
pub(super) struct Lags {
    last: std::collections::VecDeque<i64>,
    /// The time of the picture the last one is of.
    picture: Option<i64>,
}

impl Lags {
    /// One frame's: the time of the `picture` it shows, and its lag; `None`, there is nothing
    /// to go by: those before are let go too.
    pub(super) fn add(&mut self, picture: i64, lag: Option<i64>) {
        let Some(lag) = lag else {
            *self = Lags::default();
            return;
        };
        if self.picture.replace(picture) == Some(picture) {
            return;
        }
        self.last.push_back(lag);
        if self.last.len() > LAGS {
            self.last.pop_front();
        }
    }

    /// Whether there are as many as are looked at.
    pub(super) fn full(&self) -> bool {
        self.last.len() == LAGS
    }

    /// Their median, 100 ns.
    pub(super) fn middle(&self) -> Option<i64> {
        let mut lags: Vec<i64> = self.last.iter().copied().collect();
        lags.sort_unstable();
        lags.get(lags.len() / 2).copied()
    }
}

/// The input the program's sound is placed by, of those `heard` (each with its level,
/// loudest first) that are `aired`: `lead` while it is on air and heard at any level, else
/// the loudest. One at no level (muted) leads only while nothing on air is heard: what it
/// says is not of the sound that goes out. (One that is on air and no longer wanted, while
/// the next source is waited for, stays.)
pub(super) fn lead_of(
    lead: Option<u32>,
    heard: &[(u32, f32)],
    aired: impl Fn(u32) -> bool,
) -> Option<u32> {
    let sounding = heard.iter().any(|h| h.1 > 0.0 && aired(h.0));
    let leads = |level: f32| level > 0.0 || !sounding;
    let level = |id: u32| heard.iter().find(|h| h.0 == id).map(|h| h.1);
    if let Some(l) = lead
        && aired(l)
        && level(l).is_none_or(leads)
    {
        return lead;
    }
    heard.iter().find(|h| aired(h.0) && leads(h.1)).map(|h| h.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lag of an input of `pictures` a second in a program of `frames`, after each frame,
    /// 100 ns: each picture is there 35 ms after it was taken.
    fn lags(pictures: i64, frames: i64) -> Vec<i64> {
        const S: i64 = 10_000_000;
        let mut lags = Lags::default();
        (0..200)
            .map(|k| {
                let due = 100 * S + k * S / frames + 350_000;
                let picture = 100 * S + (k * pictures / frames) * S / pictures;
                lags.add(picture, Some(due - picture));
                lags.middle().unwrap()
            })
            .collect()
    }

    /// Each picture of a source shown for two frames: the sound is placed the same with both.
    #[test]
    fn a_picture_shown_twice_moves_no_sound() {
        for (pictures, frames) in [(30, 60), (25, 50), (60, 60)] {
            for (k, lag) in lags(pictures, frames).into_iter().enumerate() {
                assert!(
                    (lag - 350_000).abs() <= 1,
                    "{pictures} in {frames}, frame {k}: {lag}"
                );
            }
        }
        // 30 in 24: every frame shows a new picture, up to 25 ms after it was there, by turns.
        // There is no one lag, and the median goes to and fro between the middle two.
        let mut uneven = lags(30, 24).split_off(20);
        uneven.sort_unstable();
        uneven.dedup_by(|a, b| (*a - *b).abs() <= 2);
        assert_eq!(uneven.len(), 2, "{uneven:?}");
        assert!((uneven[0] - 350_000 - 83_333).abs() <= 2, "{uneven:?}");
        assert!((uneven[1] - 350_000 - 166_666).abs() <= 2, "{uneven:?}");
    }

    /// The lag is the median of the last: one picture in three that is a frame newer moves
    /// nothing.
    #[test]
    fn a_lag_is_the_median_of_the_last() {
        let mut lags = Lags::default();
        assert_eq!(lags.middle(), None);
        for k in 0..15 {
            lags.add(k, Some(if k % 3 == 0 { 680_000 } else { 350_000 }));
        }
        assert_eq!(lags.middle(), Some(350_000));
    }

    /// Without a new picture the lag stays; with nothing to go by it is forgotten, and the
    /// same picture counts again after.
    #[test]
    fn a_lag_stays_until_there_is_nothing_to_go_by() {
        let mut lags = Lags::default();
        lags.add(1, Some(-5));
        lags.add(1, Some(300));
        assert_eq!(lags.middle(), Some(-5));
        lags.add(1, None);
        assert_eq!(lags.middle(), None);
        lags.add(1, Some(7));
        assert_eq!(lags.middle(), Some(7));
    }

    /// The lead stays while it is on air and heard, however the levels change; a muted input
    /// never leads beside one that is heard, whatever led before, so a cut away and back
    /// leaves the same lead; alone, or with nothing heard, it does.
    #[test]
    fn a_muted_input_does_not_lead_beside_one_that_is_heard() {
        let all = |_: u32| true;
        // (Loudest first: the desk 2 is heard, the clip 1 is muted.)
        let scene = [(2, 1.0), (1, 0.0)];
        assert_eq!(lead_of(None, &scene, all), Some(2));
        assert_eq!(lead_of(Some(1), &scene, all), Some(2));
        assert_eq!(lead_of(Some(2), &scene, all), Some(2));
        // A level change that makes another the loudest moves nothing.
        assert_eq!(lead_of(Some(1), &[(2, 1.0), (1, 0.1)], all), Some(1));
        // Nothing heard: the first on air, and it stays.
        let quiet = [(1, 0.0), (2, 0.0)];
        assert_eq!(lead_of(None, &quiet, all), Some(1));
        assert_eq!(lead_of(Some(2), &quiet, all), Some(2));
        // The heard one not on air yet: the muted one meanwhile, then the heard one.
        assert_eq!(lead_of(None, &scene, |id| id == 1), Some(1));
        assert_eq!(lead_of(Some(1), &scene, all), Some(2));
        // On air still and no longer wanted, while the next is waited for: it stays.
        assert_eq!(lead_of(Some(3), &scene, |id| id == 3), Some(3));
        assert_eq!(lead_of(Some(3), &scene, |id| id != 3), Some(2));
        assert_eq!(lead_of(Some(3), &[], |_| false), None);
    }
}
