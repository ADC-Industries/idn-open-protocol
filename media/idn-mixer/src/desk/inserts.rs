//! The insert chains' way to the plugin host and back: the host, what a block waits for, the
//! chains built there with their latency, and the room their line-up needs.

use super::*;

/// What the desk sends its insert chains' blocks to: the plugin host, or a stand-in.
pub trait Inserts: Send + Sync {
    /// Sends block `seq` of these chains.
    fn submit(&self, seq: u64, chains: &[ChainAudio]);
    /// [`submit`](Self::submit), its results waited for `within` this long from now (`None`:
    /// no time is kept): what isn't done by then is left out of the answer.
    fn submit_within(&self, seq: u64, chains: &[ChainAudio], within: Option<Duration>) {
        let _ = within;
        self.submit(seq, chains);
    }
    /// Block `seq`'s results, waiting up to `wait` for them.
    fn take(&self, seq: u64, wait: Duration) -> Option<Vec<ChainAudio>>;
    /// A block's results, done with, handed back to be filled again (the clock thread
    /// frees nothing). Dropped where nothing takes them back.
    fn recycle(&self, _results: Vec<ChainAudio>) {}
}

/// A plugin host's address: whether two handles are the same host.
pub(super) fn host_key(p: &Arc<dyn Inserts>) -> usize {
    Arc::as_ptr(p) as *const () as usize
}

/// What a block waits for from the plugin host ([`Desk::plugin_ask`]): the host, the
/// block's number and how long.
pub struct PluginAsk {
    host: Arc<dyn Inserts>,
    seq: u64,
    wait: Duration,
}

impl PluginAsk {
    /// Waiting as long as `wait` (an export's pass has no clock to keep: a slow plugin
    /// is waited for instead of its block going on dry).
    pub fn patient(mut self, wait: Duration) -> PluginAsk {
        self.wait = wait;
        self
    }

    /// Waits for the results, with the desk let go: them, for
    /// [`Desk::process_fetched`], and the host, to hand back with [`Desk::give_back`].
    pub fn wait(self) -> (Fetched, Arc<dyn Inserts>) {
        let results = self.host.take(self.seq, self.wait);
        let fetched = Fetched {
            host: host_key(&self.host),
            seq: self.seq,
            results,
        };
        (fetched, self.host)
    }

    /// [`PluginAsk::wait`], given up soon after `stop` says so, and at once when the host
    /// has stopped.
    pub fn wait_unless(mut self, stop: impl Fn() -> bool) -> (Fetched, Arc<dyn Inserts>) {
        const LOOK_EVERY: Duration = Duration::from_millis(200);
        let end = Instant::now() + self.wait;
        while end.saturating_duration_since(Instant::now()) > LOOK_EVERY && !stop() {
            let asked = Instant::now();
            let results = self.host.take(self.seq, LOOK_EVERY);
            // (Nothing before its time was up: nothing will come.)
            if results.is_some() || asked.elapsed() < LOOK_EVERY {
                let fetched = Fetched {
                    host: host_key(&self.host),
                    seq: self.seq,
                    results,
                };
                return (fetched, self.host);
            }
        }
        self.wait = if stop() {
            Duration::ZERO
        } else {
            end.saturating_duration_since(Instant::now())
        };
        self.wait()
    }
}

/// Plugin hosts a desk let go of ([`Desk::set_plugins`]): dropped by the caller with the
/// desk let go (a host's last drop stops its process).
pub struct OldHosts {
    _old: Option<Arc<dyn Inserts>>,
    _retired: Option<Arc<dyn Inserts>>,
}

/// How long the desk waits for the last block's plugin results before passing it dry: at
/// most 0.5 ms, and a quarter of its block (a fixed 0.5 ms was three quarters of a
/// 32-sample block).
pub(super) fn plugin_wait(block: usize, hz: u32) -> Duration {
    Duration::from_micros((block as u64 * 1_000_000 / u64::from(hz) / 4).min(500))
}

/// How long from now the results of a block sent now are waited for, the next block due at
/// `next_due`: until then and [`plugin_wait`], less a little for the way back.
pub(super) fn results_within(next_due: Instant, block: usize, hz: u32) -> Duration {
    let left = next_due.saturating_duration_since(Instant::now());
    let all = left + plugin_wait(block, hz);
    all - (all / 4).min(Duration::from_micros(200))
}

/// Chains' latencies as the desk takes them: at most a second at `hz` (a plugin saying -1
/// as 4 294 967 295 samples had the clock thread ask for a 16 GiB delay line).
fn bounded_latency(mut chains: BTreeMap<u32, u32>, hz: u32) -> BTreeMap<u32, u32> {
    let most = hz;
    for l in chains.values_mut() {
        *l = (*l).min(most);
    }
    chains
}

impl Desk {
    /// Where insert chains' blocks go, and the chains built there now (chain number →
    /// its latency in samples). Strips without a chain pass on unchanged, delayed to line
    /// up with the others. The host it had (and one the clock thread handed back, see
    /// [`Desk::give_back`]) come back, for the caller to drop with the desk let go: a
    /// host's last drop stops its process.
    pub fn set_plugins(
        &mut self,
        plugins: Option<Arc<dyn Inserts>>,
        chains: BTreeMap<u32, u32>,
    ) -> OldHosts {
        self.set_plugins_in(plugins, chains, &mut Rings::default())
    }

    /// As [`Desk::set_plugins`], the delay lines' longer rings taken from `rings` (made with
    /// the desk let go: [`Desk::rings_wanted`]).
    pub fn set_plugins_in(
        &mut self,
        plugins: Option<Arc<dyn Inserts>>,
        chains: BTreeMap<u32, u32>,
        rings: &mut Rings,
    ) -> OldHosts {
        let old = std::mem::replace(&mut self.inserts.plugins, plugins);
        self.inserts.chains = if self.inserts.plugins.is_some() {
            bounded_latency(chains, self.hz)
        } else {
            BTreeMap::new()
        };
        self.make_room_for_chains(rings);
        OldHosts {
            _old: old,
            _retired: self.inserts.retired.take(),
        }
    }

    /// When the block after this one is due, as the desk's clock runs (`None`: no clock runs
    /// it, as in an export): how long this one's plugin results are waited for.
    pub fn next_due(&mut self, at: Option<Instant>) {
        self.inserts.next_due = at;
    }

    /// What the next block waits for from the plugin host, if anything (the last block's
    /// results): waited for by the clock thread with the desk let go ([`PluginAsk::wait`]),
    /// then handed to [`Desk::process_fetched`].
    pub fn plugin_ask(&self) -> Option<PluginAsk> {
        let host = self
            .inserts
            .plugins
            .as_ref()
            .filter(|_| self.inserts.sent && !self.inserts.chains.is_empty())?;
        Some(PluginAsk {
            host: host.clone(),
            seq: self.inserts.seq.checked_sub(1)?,
            wait: plugin_wait(self.block, self.hz),
        })
    }

    /// The number the next block has with the plugin host.
    #[cfg(test)]
    pub(crate) fn next_block(&self) -> u64 {
        self.inserts.seq
    }

    /// The first chain of the last block sent that has no result in `fetched`, waited for
    /// ([`PluginAsk::wait`]): its strip would go on without its plugins for that block.
    pub fn unanswered(&self, fetched: &Fetched) -> Option<u32> {
        let came = |id: u32| {
            let mut all = fetched.results.iter().flatten();
            all.any(|r| r.chain == id && r.frames as usize == self.block)
        };
        let x = &self.inserts;
        let sent = x.outgoing.get(..x.sent_n).unwrap_or_default();
        // (Not one taken off the desk since.)
        sent.iter()
            .map(|c| c.chain)
            .find(|id| x.chains.contains_key(id) && !came(*id))
    }

    /// The host [`PluginAsk::wait`] waited on, handed back under the desk's lock: kept
    /// when the desk let go of it meanwhile (a plugin change), so its last drop (which
    /// stops its process) is never on the clock thread; the next [`Desk::set_plugins`]
    /// hands it to the control side. Still the desk's: only a count goes down here.
    pub fn give_back(&mut self, host: Arc<dyn Inserts>) {
        let current = self
            .inserts
            .plugins
            .as_ref()
            .is_some_and(|p| host_key(p) == host_key(&host));
        if !current && self.inserts.retired.is_none() {
            self.inserts.retired = Some(host);
        }
    }

    /// The chains' latency changed (a parameter); where blocks go stays. The delay lines'
    /// longer rings are taken from `rings` (see [`Desk::set_plugins_in`]).
    pub fn set_chains_in(&mut self, chains: BTreeMap<u32, u32>, rings: &mut Rings) {
        if self.inserts.plugins.is_some() {
            self.inserts.chains = bounded_latency(chains, self.hz);
            self.make_room_for_chains(rings);
        }
    }

    /// The line-up delays' room (their rings from `rings`) and the bus stages' buffers for
    /// the chains now, with the chains set (the clock thread made them, and grew them, as it came to
    /// them). As much as each will delay by, no more.
    fn make_room_for_chains(&mut self, rings: &mut Rings) {
        let block = self.block;
        // The channels' stage: each its chain's latency, or the rest of the longest.
        if let Some(&longest) = self
            .inserts
            .chains
            .range(0..MAIN_CHAIN)
            .map(|(_, l)| l)
            .max()
        {
            for d in self.lineup.delay.iter_mut().chain(&mut self.lineup.dry) {
                d.reserve_from(longest as usize, rings);
            }
        } else {
            // No channel has plugins now: its delay lines stop here, and start silent when
            // plugins come back (they replayed the sound from when they last ran).
            for d in self.lineup.delay.iter_mut().chain(&mut self.lineup.dry) {
                d.restart();
            }
            self.lineup.wet.fill(Wet::default());
        }
        // The bus stages, and the buses lagged to line up with each; a stage with no
        // plugins now set to start afresh, as the channels'.
        let (groups, mains, last) = stage_strips();
        if let Some(longest) = stage_longest(&groups, &self.inserts.chains).map(|l| l as usize) {
            stage_room(
                &mut self.lineup.group_stage,
                groups.len(),
                block,
                longest,
                rings,
            );
            let lag = block + longest;
            self.lineup.lag_sums.reserve(lag, rings);
            self.lineup.lag_stream_sums.reserve(lag, rings);
            self.lineup.lag_solo_sums.reserve(lag, rings);
        } else {
            stage_rest(&mut self.lineup.group_stage);
        }
        if let Some(longest) = stage_longest(&mains, &self.inserts.chains).map(|l| l as usize) {
            stage_room(
                &mut self.lineup.bus_stage,
                mains.len(),
                block,
                longest,
                rings,
            );
            let lag = block + longest;
            self.lineup.lag_groups.reserve(lag, rings);
            self.lineup.lag_fx.reserve(lag, rings);
            self.lineup.lag_solo.reserve(lag, rings);
        } else {
            stage_rest(&mut self.lineup.bus_stage);
        }
        if let Some(longest) = stage_longest(&last, &self.inserts.chains).map(|l| l as usize) {
            stage_room(
                &mut self.lineup.out_stage,
                last.len(),
                block,
                longest,
                rings,
            );
            let lag = block + longest;
            for l in [
                &mut self.lineup.lag_rest,
                &mut self.lineup.lag_rest_groups,
                &mut self.lineup.lag_rest_fx,
                &mut self.lineup.lag_rest_stream,
            ] {
                l.reserve(lag, rings);
            }
        } else {
            stage_rest(&mut self.lineup.out_stage);
        }
        // A block's buffer for each chain to the plugins, and room in the list of those
        // expected back (the clock thread made and grew them at a chain's first block; bug
        // run 2026-12).
        let chains = self.inserts.chains.len();
        while self.inserts.outgoing.len() < chains {
            self.inserts.outgoing.push(ChainAudio {
                chain: 0,
                channels: 0,
                frames: 0,
                data: Vec::with_capacity(2 * block),
            });
        }
        self.inserts
            .expect
            .reserve(chains.saturating_sub(self.inserts.expect.len()));
        self.said
            .put_plugin_latency(self.plugin_latency(), self.stage_latency(0..MAIN_CHAIN));
    }

    /// A stage's latency now, in samples: a block and its longest chain, while it has any.
    fn stage_latency(&self, r: std::ops::Range<u32>) -> usize {
        // (Nothing collected: read under the desk's lock, which the clock thread takes.)
        self.inserts
            .chains
            .range(r)
            .map(|(_, &l)| l)
            .max()
            .map_or(0, |l| self.block + l as usize)
    }

    /// The latency the insert chains add now, in samples (for each stage that has any
    /// plugins, a block and its longest chain: channels, groups, main and aux, matrix and
    /// headphones).
    pub fn plugin_latency(&self) -> u32 {
        (self.stage_latency(0..MAIN_CHAIN)
            + self.stage_latency(GROUP_CHAIN..MATRIX_CHAIN)
            + self.stage_latency(MAIN_CHAIN..GROUP_CHAIN)
            + self.stage_latency(MATRIX_CHAIN..u32::MAX)) as u32
    }

    /// How much later than its input an export's sound comes out now, in samples: a
    /// channel's ([`Desk::export_stem`]) and a bus's ([`Desk::export_bus`]; every bus
    /// alike, but for its own noise suppression: [`Desk::export_bus_denoise`]). The
    /// channels' line-up while one runs noise suppression, then the stages of plugins it has
    /// been through. As of the last block.
    pub fn export_latency(&self) -> (usize, usize) {
        let suppressed = self.denoise_latency();
        (
            suppressed + self.stage_latency(0..MAIN_CHAIN),
            suppressed + self.plugin_latency() as usize,
        )
    }
}
