//! A block of the desk's sound: handed to every chain's audio thread at once, the results
//! gathered in time; chains that miss it left out, and the desk told.

use super::{AudioJob, Job, RATE};
use crate::protocol::{ChainAudio, Msg};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// How long a block may take before its slow chains are left out of the answer: the desk
/// has long since gone on without them (it takes block k − 1's results with block k).
/// A chain that misses it is stuck: sent nothing until its late result comes, so that one
/// plugin hung in its processing doesn't hold up every block (a
/// 1 s limit made every block take 1 s and every insert on the desk play dry).
const BLOCK_LIMIT: Duration = Duration::from_millis(50);

// What the desk was told of each chain: "stuck" at most once a second, "running" only
// after a "stuck" (one just too slow for the block said both every block).
thread_local! {
    static TOLD: std::cell::RefCell<BTreeMap<u32, Instant>> = Default::default();
}
// (Told "stuck" since it last ran: the desk is to hear it runs again.)
thread_local! {
    static SAID_STUCK: std::cell::RefCell<std::collections::BTreeSet<u32>> = Default::default();
}

/// Chain `chain` removed, or made again under its number: what the desk was told of it
/// forgotten, so the next chain of that number that hangs is told "stuck" (it was never
/// told while the old one's "stuck" was remembered).
pub(super) fn forget_told(chain: u32) {
    TOLD.with(|t| t.borrow_mut().remove(&chain));
    SAID_STUCK.with(|s| s.borrow_mut().remove(&chain));
}

/// Every chain's block to its audio thread at once, then the results gathered (within
/// [`BLOCK_LIMIT`]; a chain late past it is left out, and plays dry). Chains in `stuck`
/// get nothing until their late result arrives; both changes are told to the desk
/// (`{"event": "stuck"|"running", "chain"}`). `patient`: no clock is kept, and every chain
/// is waited for up to that long, one still at an earlier block first. `within`: how long
/// the desk said it waits for this block.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_block(
    seq: u64,
    blocks: Vec<ChainAudio>,
    workers: &BTreeMap<u32, (Sender<Job>, Sender<AudioJob>)>,
    done_rx: &std::sync::mpsc::Receiver<(u64, ChainAudio)>,
    stuck: &mut BTreeMap<u32, u64>,
    events: &Sender<Msg>,
    patient: Option<Duration>,
    within: Option<Duration>,
) -> Vec<ChainAudio> {
    let tell_stuck = |chain: u32| {
        TOLD.with(|t| {
            let mut t = t.borrow_mut();
            let due = t
                .get(&chain)
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
            if due {
                t.insert(chain, Instant::now());
            }
            due
        })
    };
    let back = |chain: u32, stuck: &mut BTreeMap<u32, u64>| {
        if stuck.remove(&chain).is_some() && SAID_STUCK.with(|s| s.borrow_mut().remove(&chain)) {
            eprintln!("idn-plugin-host: chain {chain} answers again");
            let _ = events.send(Msg::Json(json!({"event": "running", "chain": chain})));
        }
    };
    // Late results since the last block: their chains run again.
    while let Ok((_, c)) = done_rx.try_recv() {
        back(c.chain, stuck);
    }
    // The answer goes while the desk still waits for it (as it said; else a block's time, and
    // a little more): a chain
    // not done by then is left out of this block alone (dry on its own strip), not every
    // chain held up to the 50 ms limit and the whole desk dry.
    let frames = blocks.iter().map(|b| b.frames).max().unwrap_or(0);
    // In the desk's own rate (in 48 kHz frames, at 96 kHz it waited past the
    // desk's own wait and the whole desk played dry).
    let rate = f64::from(RATE.load(std::sync::atomic::Ordering::Relaxed).max(8_000));
    let mut deadline = BLOCK_LIMIT.min(within.unwrap_or_else(|| {
        Duration::from_secs_f64(f64::from(frames) / rate) + Duration::from_micros(500)
    }));
    if let Some(wait) = patient {
        let end = Instant::now() + wait;
        while blocks.iter().any(|b| stuck.contains_key(&b.chain)) {
            let left = end.saturating_duration_since(Instant::now());
            match done_rx.recv_timeout(left) {
                Ok((_, c)) => back(c.chain, stuck),
                Err(_) => break,
            }
        }
        deadline = end.saturating_duration_since(Instant::now());
    }
    let mut waiting = Vec::new();
    for b in blocks {
        let chain = b.chain;
        if stuck.contains_key(&chain) {
            continue;
        }
        let Some((_, a)) = workers.get(&chain) else {
            continue;
        };
        if a.send(AudioJob::Block(seq, b)).is_ok() {
            waiting.push(chain);
            continue;
        }
        // Its audio thread ended (a plugin panicked in it): left out from now on, and
        // the desk told once, as for a chain that stopped answering (left
        // out of every block with no word, the panel showing it running).
        stuck.insert(chain, seq);
        if SAID_STUCK.with(|s| s.borrow_mut().insert(chain)) {
            eprintln!("idn-plugin-host: chain {chain}'s audio thread ended: left out");
            let _ = events.send(Msg::Json(json!({
                "event": "failed",
                "chain": chain,
                "error": "a plugin crashed this strip's audio: it plays without its plugins",
            })));
        }
    }
    let mut done = Vec::with_capacity(waiting.len());
    let end = Instant::now() + deadline;
    while done.len() < waiting.len() {
        let Some(left) = end.checked_duration_since(Instant::now()) else {
            break;
        };
        match done_rx.recv_timeout(left) {
            Ok((s, c)) if s == seq => done.push(c),
            // (A result for an earlier block, late past the limit: dropped.)
            Ok((_, c)) => back(c.chain, stuck),
            Err(_) => break,
        }
    }
    for chain in waiting {
        if !done.iter().any(|c| c.chain == chain) {
            stuck.insert(chain, seq);
        }
    }
    // Every chain left out and not told of yet: told now, or once the last "stuck" told
    // of it is a second old (only a chain just left out was looked at: one that answered
    // and hung again within the second was left out for good with no word).
    for (&chain, &since) in stuck.iter() {
        if !SAID_STUCK.with(|s| s.borrow().contains(&chain)) && tell_stuck(chain) {
            SAID_STUCK.with(|s| s.borrow_mut().insert(chain));
            eprintln!(
                "idn-plugin-host: chain {chain} missed block {since}: left out until it answers"
            );
            let _ = events.send(Msg::Json(json!({"event": "stuck", "chain": chain})));
        }
    }
    done.sort_by_key(|c| c.chain);
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    /// A chain that answers once and hangs again within the second is told "stuck" once
    /// the second is up; one removed while told "stuck" and made again under its number
    /// is told "stuck" when it hangs (both left out for good, no word).
    #[test]
    fn a_hung_chain_is_always_told_stuck() {
        let (done_tx, done_rx) = channel::<(u64, ChainAudio)>();
        let (events, heard) = channel::<Msg>();
        // Chain 3's threads: nothing ever answers (its jobs are kept, never read).
        let (main, _jobs) = channel::<Job>();
        let (audio, _blocks) = channel::<AudioJob>();
        let workers = BTreeMap::from([(3u32, (main, audio))]);
        let block = || {
            vec![ChainAudio {
                chain: 3,
                channels: 1,
                frames: 32,
                data: vec![0.0; 32],
            }]
        };
        let told = || -> Vec<String> {
            heard
                .try_iter()
                .filter_map(|m| match m {
                    Msg::Json(v) => v["event"].as_str().map(str::to_owned),
                    _ => None,
                })
                .collect()
        };
        let mut stuck = BTreeMap::new();
        let run_block = |seq: u64, stuck: &mut BTreeMap<u32, u64>| {
            run_block(seq, block(), &workers, &done_rx, stuck, &events, None, None)
        };
        run_block(1, &mut stuck);
        assert_eq!(told(), ["stuck"]);
        // Its late result comes: it runs again, and misses the next block, within the
        // second (told then only if the second was up already).
        done_tx.send((1, block().remove(0))).unwrap();
        run_block(2, &mut stuck);
        std::thread::sleep(Duration::from_millis(1100));
        // Left out of every block since: told once the second is up.
        run_block(3, &mut stuck);
        assert_eq!(told(), ["running", "stuck"]);
        // Removed while stuck, made again under its number, and it hangs: told.
        stuck.remove(&3);
        forget_told(3);
        run_block(4, &mut stuck);
        assert_eq!(told(), ["stuck"]);
    }

    /// While the desk has no clock to keep, a chain slower than a live block is waited for,
    /// block after block, and one still at the block before first; live, it is left out.
    #[test]
    fn a_patient_desk_gets_every_block_of_a_slow_chain() {
        let (done_tx, done_rx) = channel::<(u64, ChainAudio)>();
        let (events, _heard) = channel::<Msg>();
        let (main, _jobs) = channel::<Job>();
        let (audio, blocks) = channel::<AudioJob>();
        let workers = BTreeMap::from([(4u32, (main, audio))]);
        let slow = std::thread::spawn(move || {
            while let Ok(AudioJob::Block(seq, b)) = blocks.recv() {
                std::thread::sleep(BLOCK_LIMIT * 3);
                if done_tx.send((seq, b)).is_err() {
                    break;
                }
            }
        });
        let mut stuck = BTreeMap::new();
        let mut run = |seq: u64, patient: Option<Duration>| {
            let block = vec![ChainAudio {
                chain: 4,
                channels: 1,
                frames: 32,
                data: vec![seq as f32; 32],
            }];
            let done = run_block(
                seq, block, &workers, &done_rx, &mut stuck, &events, patient, None,
            );
            done.iter().map(|c| c.data[0]).collect::<Vec<_>>()
        };
        assert!(run(1, None).is_empty(), "left out of a live block");
        let wait = Some(Duration::from_secs(20));
        assert_eq!(run(2, wait), [2.0]);
        assert_eq!(run(3, wait), [3.0]);
        drop(workers);
        slow.join().unwrap();
    }
}
