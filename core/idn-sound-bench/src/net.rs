//! Simulated networks: delay, jitter, loss and reordering.
//!
//! A [`Link`] carries packets of any type one way, from [`Link::send`] to the closure it
//! was made with. Two links make a path there and back.
//!
//! For each packet the link decides at once, when it is sent, whether it is lost and when
//! it arrives. The arrival is an event in the [`Sim`]. So a change of the path
//! ([`Link::set_config`], [`Link::outage`]) counts for packets sent from then on, not for
//! those on their way.

use crate::rng::Rng;
use crate::sim::{MS, Ns, Sim, US};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// What a simulated path does to packets.
///
/// A packet's delay is the fixed part, plus jitter, plus now and then a spike. Its chance
/// of being lost is [`loss`](Self::loss), or [`burst_loss`](Self::burst_loss) while the
/// path is in a bad state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NetConfig {
    /// The fixed part of the delay.
    pub delay_ns: Ns,
    /// The mean of the jitter, before the cap (exponential).
    pub jitter_mean_ns: Ns,
    /// The most the jitter can be.
    pub jitter_max_ns: Ns,
    /// The chance per packet of a spike: a longer extra delay.
    pub spike_chance: f64,
    /// The shortest spike.
    pub spike_min_ns: Ns,
    /// The longest spike.
    pub spike_max_ns: Ns,
    /// The chance per packet of being lost, outside the bad state.
    pub loss: f64,
    /// The chance per packet that the path goes into the bad state, from that packet on.
    pub burst_chance: f64,
    /// How many packets the bad state lasts on average. Less than 1 counts as 1.
    pub burst_mean_packets: f64,
    /// The chance per packet of being lost inside the bad state.
    pub burst_loss: f64,
    /// The chance per packet of arriving twice.
    pub duplicate: f64,
    /// True: no packet arrives before one sent earlier. A late packet holds back those
    /// behind it, as a queue does. False: each packet has a delay of its own, so packets
    /// can pass each other.
    pub keep_order: bool,
    /// The seed of the path's random numbers.
    pub seed: u64,
}

impl NetConfig {
    /// A path with no delay that loses nothing.
    pub fn ideal() -> Self {
        Self {
            delay_ns: 0,
            jitter_mean_ns: 0,
            jitter_max_ns: 0,
            spike_chance: 0.0,
            spike_min_ns: 0,
            spike_max_ns: 0,
            loss: 0.0,
            burst_chance: 0.0,
            burst_mean_packets: 1.0,
            burst_loss: 0.0,
            duplicate: 0.0,
            keep_order: true,
            seed: 0,
        }
    }

    /// A path like a cable and a switch: short, nearly even, nothing lost. An invented
    /// test shape, not a measurement.
    pub fn wired() -> Self {
        Self {
            delay_ns: 200 * US,
            jitter_mean_ns: 20 * US,
            jitter_max_ns: 500 * US,
            ..Self::ideal()
        }
    }

    /// A path like a fair wireless network: some jitter, rare spikes and losses. An
    /// invented test shape, not a measurement.
    pub fn wifi() -> Self {
        Self {
            delay_ns: 2 * MS,
            jitter_mean_ns: MS,
            jitter_max_ns: 15 * MS,
            spike_chance: 0.002,
            spike_min_ns: 10 * MS,
            spike_max_ns: 40 * MS,
            loss: 0.001,
            burst_chance: 0.000_2,
            burst_mean_packets: 5.0,
            burst_loss: 0.5,
            ..Self::ideal()
        }
    }

    /// A path like a crowded or distant wireless network: strong jitter, long spikes,
    /// losses in bursts and a few packets twice. An invented test shape, not a
    /// measurement.
    pub fn bad_wifi() -> Self {
        Self {
            delay_ns: 4 * MS,
            jitter_mean_ns: 4 * MS,
            jitter_max_ns: 40 * MS,
            spike_chance: 0.01,
            spike_min_ns: 20 * MS,
            spike_max_ns: 120 * MS,
            loss: 0.01,
            burst_chance: 0.002,
            burst_mean_packets: 12.0,
            burst_loss: 0.7,
            duplicate: 0.001,
            ..Self::ideal()
        }
    }

    /// The same path with another seed.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// One packet's delay. Always takes the same count of random numbers.
    fn draw_delay(&self, rng: &mut Rng) -> Ns {
        let jitter = rng
            .wait(self.jitter_mean_ns as f64)
            .min(self.jitter_max_ns as f64) as Ns;
        let spikes = rng.chance(self.spike_chance);
        let spike = rng.range(self.spike_min_ns as f64, self.spike_max_ns as f64) as Ns;
        self.delay_ns
            .saturating_add(jitter)
            .saturating_add(if spikes { spike } else { 0 })
    }
}

/// How one packet came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arrival {
    /// The true time it was sent.
    pub sent: Ns,
    /// The true time it arrived: now.
    pub arrived: Ns,
    /// Its place in the order of sending, from 0. Lost packets count too.
    pub seq: u64,
    /// True for the second copy of a packet that arrives twice.
    pub duplicate: bool,
}

/// What a link did so far. Inside the receiver the packet it got is counted already.
///
/// Second copies count in `duplicated` only. So when nothing is on its way, `arrived` and
/// `lost` add up to `sent`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NetStats {
    /// Packets given to the link.
    pub sent: u64,
    /// Packets that arrived.
    pub arrived: u64,
    /// Packets lost.
    pub lost: u64,
    /// Second copies that arrived.
    pub duplicated: u64,
    /// Packets that arrived after one that was sent later.
    pub out_of_order: u64,
    /// The longest a packet took.
    pub worst_delay_ns: Ns,
    /// How long the packets took on average. 0 before the first.
    pub mean_delay_ns: f64,
}

type Receiver<T> = Box<dyn FnMut(&mut Sim, T, &Arrival)>;

struct State {
    config: NetConfig,
    rng: Rng,
    /// True while the path is in its bad state.
    bad: bool,
    /// The latest arrival decided so far.
    last_arrival: Ns,
    /// The highest place in the order of sending that has arrived.
    highest: Option<u64>,
    outages: Vec<(Ns, Ns)>,
    /// The counts. The mean is worked out when asked for.
    stats: NetStats,
    total_delay: Ns,
}

impl State {
    /// Decides what happens to a packet sent at `now`: its place in the order, when it
    /// arrives, and when its second copy does.
    fn decide(&mut self, now: Ns) -> (u64, Option<Ns>, Option<Ns>) {
        let seq = self.stats.sent;
        self.stats.sent += 1;

        // Every packet takes the same count of random numbers, whatever becomes of it, so
        // one setting does not change what the others draw.
        let config = self.config;
        let enters = self.rng.chance(config.burst_chance);
        let loss_draw = self.rng.unit();
        let leaves = self.rng.chance(1.0 / config.burst_mean_packets.max(1.0));
        let first = config.draw_delay(&mut self.rng);
        let twice = self.rng.chance(config.duplicate);
        let second = config.draw_delay(&mut self.rng);

        self.bad |= enters;
        let chance = if self.bad {
            config.burst_loss
        } else {
            config.loss
        };
        if leaves {
            self.bad = false;
        }
        self.outages.retain(|&(_, until)| until > now);
        let out = self.outages.iter().any(|&(from, _)| from <= now);
        if out || loss_draw < chance {
            self.stats.lost += 1;
            return (seq, None, None);
        }

        let arrival = self.arrival(now.saturating_add(first));
        // The second copy is the one that comes later, or there would be nothing to call
        // it a copy of.
        let copy = twice.then(|| self.arrival(now.saturating_add(second).max(arrival)));
        (seq, Some(arrival), copy)
    }

    /// Holds an arrival back behind those before it, if the path keeps order.
    fn arrival(&mut self, at: Ns) -> Ns {
        let at = if self.config.keep_order {
            at.max(self.last_arrival)
        } else {
            at
        };
        self.last_arrival = self.last_arrival.max(at);
        at
    }

    /// Counts a packet that arrived.
    fn count(&mut self, arrival: &Arrival) {
        if arrival.duplicate {
            self.stats.duplicated += 1;
            return;
        }
        let delay = arrival.arrived - arrival.sent;
        self.stats.arrived += 1;
        self.stats.worst_delay_ns = self.stats.worst_delay_ns.max(delay);
        self.total_delay = self.total_delay.saturating_add(delay);
        if self.highest.is_some_and(|h| arrival.seq < h) {
            self.stats.out_of_order += 1;
        } else {
            self.highest = Some(arrival.seq);
        }
    }
}

struct Inner<T> {
    state: RefCell<State>,
    /// Taken out while it is called, so that nothing is borrowed meanwhile.
    receiver: Cell<Option<Receiver<T>>>,
}

impl<T> Inner<T> {
    fn arrive(&self, sim: &mut Sim, packet: T, arrival: &Arrival) {
        self.state.borrow_mut().count(arrival);
        let mut receiver = self
            .receiver
            .take()
            .expect("a link's receiver must not run the simulation itself");
        receiver(sim, packet, arrival);
        self.receiver.set(Some(receiver));
    }
}

/// A simulated path, one way. A cheap handle: clones are the same path.
pub struct Link<T> {
    inner: Rc<Inner<T>>,
}

// Written out because a derived one would ask for packets that can be cloned.
impl<T> Clone for Link<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Link<T> {
    /// A path that hands every packet that arrives to `on_arrive`.
    ///
    /// The receiver may send on this link or another, read the stats and change the path.
    /// It must not run the [`Sim`] itself (`step`, `run_until`): the link panics when a
    /// packet arrives while its receiver still runs.
    pub fn new(
        config: NetConfig,
        on_arrive: impl FnMut(&mut Sim, T, &Arrival) + 'static,
    ) -> Link<T> {
        let receiver: Receiver<T> = Box::new(on_arrive);
        Link {
            inner: Rc::new(Inner {
                state: RefCell::new(State {
                    config,
                    rng: Rng::new(config.seed),
                    bad: false,
                    last_arrival: 0,
                    highest: None,
                    outages: Vec::new(),
                    stats: NetStats::default(),
                    total_delay: 0,
                }),
                receiver: Cell::new(Some(receiver)),
            }),
        }
    }

    /// Changes the path for packets sent from now on. The random numbers go on where they
    /// were: the new config's seed is not used.
    pub fn set_config(&self, config: NetConfig) {
        self.inner.state.borrow_mut().config = config;
    }

    /// What the path does now.
    pub fn config(&self) -> NetConfig {
        self.inner.state.borrow().config
    }

    /// Loses every packet sent from the time `from` up to, not including, `until`. Several
    /// outages may be set, in any order.
    pub fn outage(&self, from: Ns, until: Ns) {
        self.inner.state.borrow_mut().outages.push((from, until));
    }

    /// What the link did so far.
    pub fn stats(&self) -> NetStats {
        let state = self.inner.state.borrow();
        NetStats {
            mean_delay_ns: state.total_delay as f64 / state.stats.arrived.max(1) as f64,
            ..state.stats
        }
    }
}

impl<T: Clone + 'static> Link<T> {
    /// Sends a packet now. Even with no delay it arrives as an event of its own, after the
    /// work that sent it.
    ///
    /// The packet must be `Clone` because the path may deliver it twice. It is cloned only
    /// then. Put a packet that cannot be cloned in an `Rc`.
    pub fn send(&self, sim: &mut Sim, packet: T) {
        let sent = sim.now();
        let (seq, first, second) = self.inner.state.borrow_mut().decide(sent);
        let Some(first) = first else {
            return;
        };
        let copy = second.map(|at| (at, packet.clone()));
        self.queue(sim, first, packet, (sent, seq, false));
        if let Some((at, packet)) = copy {
            self.queue(sim, at, packet, (sent, seq, true));
        }
    }

    fn queue(&self, sim: &mut Sim, at: Ns, packet: T, (sent, seq, duplicate): (Ns, u64, bool)) {
        let inner = self.inner.clone();
        sim.at(at, move |s| {
            let arrival = Arrival {
                sent,
                arrived: s.now(),
                seq,
                duplicate,
            };
            inner.arrive(s, packet, &arrival);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SECOND;

    type Seen = Rc<RefCell<Vec<(u64, Arrival)>>>;

    /// A link that notes what arrives.
    fn noting(config: NetConfig) -> (Link<u64>, Seen) {
        let seen: Seen = Rc::default();
        let s2 = seen.clone();
        let link = Link::new(config, move |s, packet, a| {
            assert_eq!(a.arrived, s.now());
            s2.borrow_mut().push((packet, *a));
        });
        (link, seen)
    }

    /// Queues `count` packets, numbered from 0, one every `every` from time 0.
    fn feed(sim: &mut Sim, link: &Link<u64>, count: u64, every: Ns) {
        for i in 0..count {
            let link = link.clone();
            sim.at(i * every, move |s| link.send(s, i));
        }
    }

    /// Sends `count` packets, one every `every`, and waits for the last.
    fn run(config: NetConfig, count: u64, every: Ns) -> (Vec<(u64, Arrival)>, NetStats) {
        let mut sim = Sim::new();
        let (link, seen) = noting(config);
        feed(&mut sim, &link, count, every);
        sim.run_until(count * every + 10 * SECOND);
        (seen.take(), link.stats())
    }

    #[test]
    fn an_ideal_link_delivers_everything_at_once_and_in_order() {
        // Several packets at the same instant too.
        for every in [0, MS] {
            let (seen, stats) = run(NetConfig::ideal(), 1_000, every);
            assert_eq!(seen.len(), 1_000);
            for (i, (packet, a)) in seen.iter().enumerate() {
                assert_eq!((*packet, a.seq), (i as u64, i as u64));
                assert_eq!((a.sent, a.arrived), (i as u64 * every, a.sent));
                assert!(!a.duplicate);
            }
            assert_eq!((stats.sent, stats.arrived, stats.lost), (1_000, 1_000, 0));
            assert_eq!((stats.worst_delay_ns, stats.mean_delay_ns), (0, 0.0));
        }
    }

    #[test]
    fn a_fixed_delay_is_exact() {
        let config = NetConfig {
            delay_ns: 3_333_333,
            ..NetConfig::ideal()
        };
        let (seen, stats) = run(config, 100, MS);
        assert_eq!(seen.len(), 100);
        assert!(seen.iter().all(|(_, a)| a.arrived - a.sent == 3_333_333));
        assert_eq!(stats.worst_delay_ns, 3_333_333);
        assert_eq!(stats.mean_delay_ns, 3_333_333.0);
    }

    #[test]
    fn packets_are_lost_at_the_rate_asked_for() {
        let config = NetConfig {
            loss: 0.03,
            ..NetConfig::ideal()
        };
        let (seen, stats) = run(config, 100_000, MS);
        assert_eq!(stats.sent, 100_000);
        assert_eq!(stats.arrived + stats.lost, stats.sent);
        assert_eq!(seen.len() as u64, stats.arrived);
        let rate = stats.lost as f64 / stats.sent as f64;
        assert!((rate - 0.03).abs() < 0.003, "{rate}");
    }

    #[test]
    fn burst_loss_comes_in_runs_of_the_length_asked_for() {
        let config = NetConfig {
            burst_chance: 0.01,
            burst_mean_packets: 8.0,
            burst_loss: 1.0,
            ..NetConfig::ideal()
        };
        let (seen, _) = run(config, 200_000, MS);
        let runs: Vec<u64> = seen
            .windows(2)
            .map(|w| w[1].1.seq - w[0].1.seq - 1)
            .filter(|&lost| lost > 0)
            .collect();
        assert!(runs.len() > 1_000, "{}", runs.len());
        let mean = runs.iter().sum::<u64>() as f64 / runs.len() as f64;
        assert!((mean - 8.0).abs() < 1.0, "{mean}");
    }

    #[test]
    fn only_a_path_that_does_not_keep_order_reorders() {
        let kept = NetConfig {
            delay_ns: MS,
            jitter_mean_ns: 5 * MS,
            jitter_max_ns: 50 * MS,
            spike_chance: 0.01,
            spike_min_ns: 20 * MS,
            spike_max_ns: 60 * MS,
            ..NetConfig::ideal()
        };
        let (seen, stats) = run(kept, 10_000, MS);
        assert_eq!(seen.len(), 10_000);
        assert!(seen.windows(2).all(|w| w[0].1.seq < w[1].1.seq));
        assert_eq!(stats.out_of_order, 0);

        let free = NetConfig {
            keep_order: false,
            ..kept
        };
        let (seen, stats) = run(free, 10_000, MS);
        assert_eq!(seen.len(), 10_000);
        let mut highest = 0;
        let mut passed = 0;
        for (_, a) in &seen {
            let delay = a.arrived - a.sent;
            assert!((MS..=111 * MS).contains(&delay), "{delay}");
            passed += u64::from(a.seq < highest);
            highest = highest.max(a.seq);
        }
        assert!(passed > 1_000, "{passed}");
        assert_eq!(stats.out_of_order, passed);
    }

    #[test]
    fn duplicates_arrive_twice_and_are_marked() {
        for keep_order in [true, false] {
            let config = NetConfig {
                jitter_mean_ns: 2 * MS,
                jitter_max_ns: 20 * MS,
                duplicate: 1.0,
                keep_order,
                ..NetConfig::ideal()
            };
            let (seen, stats) = run(config, 500, MS);
            assert_eq!(seen.len(), 1_000);
            assert_eq!((stats.arrived, stats.duplicated), (500, 500));
            let mut copies = vec![0; 500];
            for (packet, a) in &seen {
                assert_eq!(*packet, a.seq);
                // The first to come is the packet, the second its copy.
                let n = &mut copies[a.seq as usize];
                assert_eq!(a.duplicate, *n == 1);
                *n += 1;
            }
            assert!(copies.iter().all(|&n| n == 2));
        }
    }

    #[test]
    fn an_outage_loses_exactly_the_packets_sent_inside_it() {
        let mut sim = Sim::new();
        let (link, seen) = noting(NetConfig {
            delay_ns: 5 * MS,
            ..NetConfig::ideal()
        });
        link.outage(60 * MS, 61 * MS);
        link.outage(20 * MS, 30 * MS);
        feed(&mut sim, &link, 100, MS);
        sim.run_until(SECOND);
        let got: Vec<u64> = seen.borrow().iter().map(|(packet, _)| *packet).collect();
        let want: Vec<u64> = (0..100)
            .filter(|i| !(20..30).contains(i) && *i != 60)
            .collect();
        assert_eq!(got, want);
        assert_eq!(link.stats().lost, 11);
    }

    #[test]
    fn a_seed_repeats_exactly_and_another_differs() {
        let config = NetConfig::bad_wifi();
        let a = run(config.with_seed(5), 20_000, MS);
        let b = run(config.with_seed(5), 20_000, MS);
        let c = run(config.with_seed(6), 20_000, MS);
        assert!(a == b);
        assert!(a != c);
    }

    #[test]
    fn every_packet_of_a_preset_arrives_or_is_counted_lost() {
        for config in [NetConfig::wired(), NetConfig::wifi(), NetConfig::bad_wifi()] {
            let (_, stats) = run(config, 20_000, MS);
            assert_eq!(stats.arrived + stats.lost, stats.sent);
            assert_eq!(stats.lost > 0, config.loss > 0.0);
            assert!(stats.mean_delay_ns >= config.delay_ns as f64);
        }
    }

    #[test]
    fn a_change_of_the_path_counts_from_then_on() {
        let mut sim = Sim::new();
        let (link, seen) = noting(NetConfig {
            delay_ns: MS,
            ..NetConfig::ideal()
        });
        feed(&mut sim, &link, 20, MS);
        let l2 = link.clone();
        sim.at(9 * MS + 1, move |_| {
            l2.set_config(NetConfig {
                delay_ns: 5 * MS,
                ..l2.config()
            });
        });
        sim.run_until(SECOND);
        assert_eq!(seen.borrow().len(), 20);
        for (packet, a) in seen.borrow().iter() {
            let want = if *packet < 10 { MS } else { 5 * MS };
            assert_eq!(a.arrived - a.sent, want);
        }
    }

    #[test]
    fn a_receiver_may_send_and_read_the_stats() {
        let handle: Rc<RefCell<Option<Link<u32>>>> = Rc::default();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (h2, s2) = (handle.clone(), seen.clone());
        let config = NetConfig {
            delay_ns: MS,
            ..NetConfig::ideal()
        };
        let link = Link::new(config, move |s, packet: u32, _| {
            let link = h2.borrow().clone().expect("the link is set");
            s2.borrow_mut()
                .push((s.now(), packet, link.stats().arrived));
            if packet < 3 {
                link.send(s, packet + 1);
            }
        });
        *handle.borrow_mut() = Some(link.clone());
        let mut sim = Sim::new();
        link.send(&mut sim, 1);
        sim.run_until(SECOND);
        assert_eq!(*seen.borrow(), [(MS, 1, 1), (2 * MS, 2, 2), (3 * MS, 3, 3)]);
        assert_eq!(link.stats().sent, 3);
    }
}
