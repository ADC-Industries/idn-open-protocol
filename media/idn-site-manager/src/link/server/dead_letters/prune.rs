//! Dead letters past their limits (a machine's most, their age) dropped, the oldest first,
//! and counted.

use super::*;

/// Dead letters are pruned past their limits ([`InboxLimits::dead_max_per_machine`],
/// [`InboxLimits::dead_max_age`]) at most this often (as they are made, and hourly), and what
/// a pruning dropped is logged then, once for them all.
const DEAD_PRUNE_EVERY: Duration = Duration::from_secs(60);
/// The most dead letters dropped in one write.
const DEAD_DROP_PER_WRITE: usize = 1_000;
/// The dead letters dropped past their limits so far, in [`COUNTS`].
const DEAD_DROPPED: &str = "dead_dropped";

/// What pruning reads of a dead letter (the rest, its item too, isn't kept).
#[derive(Deserialize)]
struct DeadAge {
    fingerprint: Option<String>,
    at_ms: i64,
}

/// Of the dead letters `rows` (number, machine, last refused; by number, oldest first),
/// those to drop, oldest first: each whose last refusal is before `before_ms` (`true`:
/// for its age alone), and each machine's beyond its newest `per_machine`.
fn dead_to_drop(
    rows: &[(u64, Option<String>, i64)],
    per_machine: u64,
    before_ms: i64,
) -> Vec<(u64, bool)> {
    let mut kept: HashMap<&str, u64> = HashMap::new();
    let mut gone = Vec::new();
    for (seq, fp, at) in rows.iter().rev() {
        if *at < before_ms {
            gone.push((*seq, true));
            continue;
        }
        if let Some(fp) = fp.as_deref() {
            let n = kept.entry(fp).or_insert(0);
            *n += 1;
            if *n > per_machine {
                gone.push((*seq, false));
            }
        }
    }
    gone.reverse();
    gone
}

impl SiteManager {
    /// Dead letters dropped past their limits so far.
    pub(super) fn dead_dropped(&self) -> u64 {
        self.0
            .store
            .read(|r| r.get(COUNTS, DEAD_DROPPED))
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    /// Whether a pruning of the dead letters is due ([`DEAD_PRUNE_EVERY`] since the
    /// last); from now on, not again for a while.
    pub(in crate::link::server) fn dead_prune_due(&self) -> bool {
        let mut last = self.0.dead_pruned.lock_ok();
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < DEAD_PRUNE_EVERY) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// A pruning when one is due, off the caller's thread (a machine's batch or a
    /// refusal doesn't wait for it).
    pub(super) fn dead_prune_soon(&self) {
        if !self.dead_prune_due() {
            return;
        }
        let me = self.clone();
        self.0.rt.spawn_blocking(move || me.dead_prune_logged());
    }

    /// [`dead_prune`](Self::dead_prune), what it dropped logged (once for them all) and
    /// told in the open count.
    pub(in crate::link::server) fn dead_prune_logged(&self) {
        match self.dead_prune() {
            Ok(0) => {}
            Ok(n) => {
                self.log(&format!(
                    "site manager: {n} dead letter(s) dropped past their limits ({} a \
                     machine, {} days; IDN_DEAD_MAX_PER_MACHINE, IDN_DEAD_MAX_DAYS), {} so far",
                    self.0.cfg.inbox.dead_max_per_machine,
                    self.0.cfg.inbox.dead_max_age.as_secs() / 86_400,
                    self.dead_dropped()
                ));
                self.dead_announce();
            }
            Err(e) => self.log(&format!("site manager: dead letters not pruned: {e}")),
        }
    }

    /// Dead letters past their limits dropped, oldest first, in writes of at most
    /// [`DEAD_DROP_PER_WRITE`]: each machine's beyond its newest
    /// [`InboxLimits::dead_max_per_machine`], and each last refused longer than
    /// [`InboxLimits::dead_max_age`] ago (one refused again meanwhile stays). Each counted in
    /// [`COUNTS`]. How many were dropped. (none ever was, and a machine's
    /// full inbox made them without end, filling the disk all the same.)
    pub(in crate::link::server) fn dead_prune(&self) -> io::Result<u64> {
        let before_ms = wire::now_ms() - self.0.cfg.inbox.dead_max_age.as_millis() as i64;
        let mut rows = Vec::new();
        self.0.store.read(|r| {
            r.scan(DEAD, .., false, |k, v| {
                if let Ok(d) = serde_json::from_slice::<DeadAge>(&v) {
                    rows.push((k, d.fingerprint, d.at_ms));
                }
                Ok(true)
            })
        })?;
        let gone = dead_to_drop(&rows, self.0.cfg.inbox.dead_max_per_machine, before_ms);
        let mut dropped = 0;
        for some in gone.chunks(DEAD_DROP_PER_WRITE) {
            dropped += self.0.store.write(|w| {
                let mut n = 0u64;
                for &(seq, for_age) in some {
                    let young = for_age
                        && w.get(DEAD, &seq)?
                            .and_then(|v| serde_json::from_slice::<DeadAge>(&v).ok())
                            .is_some_and(|d| d.at_ms >= before_ms);
                    if !young && w.remove(DEAD, &seq)?.is_some() {
                        n += 1;
                    }
                }
                let total = w.get(COUNTS, DEAD_DROPPED)?.unwrap_or(0) + n;
                w.insert(COUNTS, DEAD_DROPPED, &total)?;
                Ok(n)
            })?;
        }
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::dead;
    use super::*;

    /// Each machine keeps its newest dead letters up to its limit; any past its age goes
    #[test]
    fn the_oldest_dead_letters_past_the_limits_go() {
        let (a, b) = (Some("a".to_owned()), Some("b".to_owned()));
        let rows: Vec<(u64, Option<String>, i64)> = vec![
            (1, None, 5),
            (2, a.clone(), 50),
            (3, b.clone(), 50),
            (4, a.clone(), 50),
            (5, a.clone(), 50),
            (6, None, 50),
            (7, a.clone(), 50),
            (8, b.clone(), 5),
        ];
        // Two a machine, refused at 10 or later.
        assert_eq!(
            dead_to_drop(&rows, 2, 10),
            [(1, true), (2, false), (4, false), (8, true)]
        );
        assert!(dead_to_drop(&rows, 4, 0).is_empty());
    }

    /// A Site Manager prunes its dead letters: a machine's beyond its limit, the oldest
    /// first, and one past its age; counted, the count in what is retained on
    /// `idn/site/dead-letters` (a full inbox made them without end).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dead_letters_past_their_limits_are_dropped() {
        let d = idn_common::testing::TempDir::new("idn-sm-dead-prune");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            inbox: InboxLimits {
                dead_max_per_machine: 3,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let now = wire::now_ms();
        let made: Vec<u64> =
            sm.0.store
                .write(|w| {
                    let mut made = Vec::new();
                    for i in 0..5u8 {
                        let mut x = dead(&format!("{i:02x}"), Some(a.as_str()));
                        x.at_ms = now;
                        made.push(dead_new(w, &x)?);
                    }
                    let mut x = dead("bb", Some(b.as_str()));
                    x.at_ms = now;
                    made.push(dead_new(w, &x)?);
                    // Last refused long ago (`at_ms` 0): past any age.
                    made.push(dead_new(w, &dead("cc", Some(b.as_str())))?);
                    Ok(made)
                })
                .unwrap();
        // (The start's own hourly pruning may run meanwhile: what is left is looked at.)
        sm.dead_prune().unwrap();
        let left: Vec<u64> = sm
            .dead_letters(true)
            .unwrap()
            .iter()
            .filter_map(|v| v["n"].as_u64())
            .collect();
        // Newest first: a's newest three and b's young one.
        assert_eq!(left, [made[5], made[4], made[3], made[2]]);
        assert_eq!(sm.dead_dropped(), 3);
        assert_eq!(sm.dead_prune().unwrap(), 0, "nothing more to drop");
        assert_eq!(sm.dead_dropped(), 3);
        sm.shutdown().await;
    }
}
