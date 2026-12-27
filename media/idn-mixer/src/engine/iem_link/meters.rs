//! The flow's channels' levels for the phones' meters (idn-iem.md §I.7.1): measured by the
//! flow thread while a phone reads them.

use super::*;

/// The flow's channels' levels as the flow thread measures them, for the phones that ask
/// on their push channels (`iem_meters`): only while one does.
#[derive(Default)]
pub(super) struct Meters {
    /// The channels measured (the desk channels' numbers, from 1), in the flow's order.
    ids: Vec<u16>,
    /// Each one's peak (held, falling) and mean square (averaged), linear.
    peak: Vec<f32>,
    ms: Vec<f32>,
    /// Blocks measured.
    seq: u64,
    /// When a phone's push channel last read them: none for [`METERS_IDLE`], not
    /// measured.
    read: Option<Instant>,
    /// Measured since measuring last started again: until then nothing is sent (the
    /// channels and levels from before the pause would be stale).
    fresh: bool,
    /// When the flow thread last measured them or said there is nothing to measure: none
    /// for [`METERS_STALE`] (the thread ended), nothing sent.
    at: Option<Instant>,
    /// Moves with every change to what a phone is sent.
    version: u64,
}

/// The phones' meters are measured while read within this long.
const METERS_IDLE: Duration = Duration::from_secs(2);

/// Meters the flow thread hasn't touched for this long are not sent (frozen levels
/// otherwise, the thread gone).
const METERS_STALE: Duration = Duration::from_secs(2);

impl Meters {
    pub(super) fn wanted(&self) -> bool {
        self.read.is_some_and(|t| t.elapsed() < METERS_IDLE)
    }

    /// Nothing measured: the list empty, nothing sent until the next measurement.
    pub(super) fn forget(&mut self) {
        self.ids.clear();
        self.peak.clear();
        self.ms.clear();
        self.fresh = false;
        self.at = None;
        self.version += 1;
    }

    /// The flow thread has nothing to measure (no block): an empty list, sent to a phone
    /// reading them.
    pub(super) fn none_now(&mut self) {
        if !self.ids.is_empty() {
            self.ids.clear();
            self.peak.clear();
            self.ms.clear();
            self.version += 1;
        }
        if self.wanted() {
            self.version += u64::from(!self.fresh);
            self.fresh = true;
            self.at = Some(Instant::now());
        }
    }

    /// One block of the flow's channels `ids` (from 0); `fall`: what a level keeps of
    /// itself over a block.
    pub(super) fn measure(&mut self, ids: &[usize], audio: &[Vec<f32>], fall: f32) {
        let same = self.ids.len() == ids.len()
            && self
                .ids
                .iter()
                .zip(ids)
                .all(|(&a, &b)| usize::from(a) == b + 1);
        if !same {
            self.ids = ids.iter().map(|&i| (i + 1) as u16).collect();
            self.peak = vec![0.0; ids.len()];
            self.ms = vec![0.0; ids.len()];
        }
        // (As the phone's own output meter: idn_iem::levels::measure.)
        for ((x, p), m) in audio.iter().zip(&mut self.peak).zip(&mut self.ms) {
            idn_iem::levels::measure(p, m, x.iter().copied(), fall);
        }
        self.seq += 1;
        self.fresh = true;
        self.at = Some(Instant::now());
        self.version += 1;
    }
}

impl Hub {
    /// The phones' meters now (idn-iem.md §I.7.1): `{"seq", "ch": {"<id>": [peak dB,
    /// RMS dB]}}`, one decimal; each flow channel after its processing and before its
    /// fader, as the flow carries it. Read, they are measured for a while
    /// ([`METERS_IDLE`]); after a pause they start again from silence, the channels
    /// looked at again, and nothing (null) comes until the first block is measured; nor
    /// while the flow thread hasn't measured for [`METERS_STALE`] (it ended).
    ///
    /// Built once for each measurement, whatever the number of phones; the levels copied
    /// with the meters held and written out after (the flow thread takes them every
    /// block).
    pub fn meters(&self) -> Value {
        let built_for = |version: u64| {
            self.meters_json
                .lock_ok()
                .as_ref()
                .filter(|(v, _)| *v == version)
                .map(|(_, j)| j.clone())
        };
        let (version, seq, ids, peak, ms) = {
            let mut m = self.meters.lock_ok();
            let stale = m.at.is_none_or(|t| t.elapsed() > METERS_STALE);
            if !m.wanted() || (m.fresh && stale) {
                m.forget();
            }
            m.read = Some(Instant::now());
            if !m.fresh {
                return Value::Null;
            }
            if let Some(j) = built_for(m.version) {
                return j;
            }
            (
                m.version,
                m.seq,
                m.ids.clone(),
                m.peak.clone(),
                m.ms.clone(),
            )
        };
        let db = idn_iem::levels::level_db;
        let ch: serde_json::Map<String, Value> = ids
            .iter()
            .zip(peak.iter().zip(&ms))
            .map(|(id, (&p, &ms))| (id.to_string(), json!([db(p), db(ms.max(0.0).sqrt())])))
            .collect();
        let j = json!({"seq": seq, "ch": ch});
        // (Kept unless a newer one was built meanwhile.)
        let mut built = self.meters_json.lock_ok();
        if built.as_ref().is_none_or(|(v, _)| *v < version) {
            *built = Some((version, j.clone()));
        }
        j
    }
}

#[cfg(test)]
mod meter_tests {
    use super::Meters;

    /// A NaN or infinity in the flow, or a wild sample, leaves the levels finite; a
    /// measurement marks them fresh.
    #[test]
    fn meters_stay_finite() {
        let mut m = Meters::default();
        assert!(!m.fresh);
        let block = vec![
            vec![f32::NAN, 0.5, f32::INFINITY],
            vec![f32::NEG_INFINITY, f32::MAX, -f32::MAX],
        ];
        for _ in 0..1000 {
            m.measure(&[0, 1], &block, 0.9);
        }
        assert!(m.fresh);
        assert_eq!(m.ids, vec![1u16, 2]);
        assert!(
            m.peak.iter().chain(&m.ms).all(|v| v.is_finite()),
            "{:?} {:?}",
            m.peak,
            m.ms
        );
        assert!((m.peak[0] - 0.5).abs() < 1e-6);
    }

    /// Forgotten (the flow thread ended, or the meters went unread): nothing to send, and
    /// what a phone is sent moves on; an empty list is sent while read with no block.
    #[test]
    fn meters_forget_and_say_none() {
        let mut m = Meters::default();
        m.measure(&[0], &[vec![0.5; 8]], 0.9);
        let v = m.version;
        assert!(m.fresh && m.at.is_some());
        m.forget();
        assert!(!m.fresh && m.at.is_none() && m.ids.is_empty());
        assert!(m.version > v);
        // Not read: nothing said.
        m.none_now();
        assert!(!m.fresh);
        m.read = Some(std::time::Instant::now());
        let v = m.version;
        m.none_now();
        assert!(m.fresh && m.ids.is_empty() && m.at.is_some());
        assert!(m.version > v);
        // Again, nothing changed: the same message.
        let v = m.version;
        m.none_now();
        assert_eq!(m.version, v);
    }
}
