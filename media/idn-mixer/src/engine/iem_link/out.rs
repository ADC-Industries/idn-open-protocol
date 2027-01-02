//! The flow's IDN output for the wired listeners: made and closed on a thread of its own,
//! and each block handed to it.

use super::*;
use std::sync::mpsc::{Sender, channel};

/// The IDN output wanted: for the channels `ids` (none: no output), under `labels`.
#[derive(Clone)]
pub(super) struct Wanted {
    pub(super) ids: Arc<Vec<usize>>,
    pub(super) labels: Vec<String>,
    pub(super) origin: idn_open_protocol::node::routing::AudioOrigin,
}

/// The flow's IDN output, made and closed on a thread of its own: closing one takes a tenth
/// of a second (its receivers told, its threads waited for), and the flow's thread, which
/// has the phones' sound too, lost blocks for it. Until one is made the flow goes on
/// without.
pub(super) struct OutMaker {
    out: Arc<Mutex<Option<Arc<Output>>>>,
    ask: Option<Sender<Wanted>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OutMaker {
    pub(super) fn start(sh: &Arc<Shared>) -> OutMaker {
        let out: Arc<Mutex<Option<Arc<Output>>>> = Arc::default();
        let (ask, asked) = channel::<Wanted>();
        let thread = {
            let (sh, out) = (sh.clone(), out.clone());
            std::thread::Builder::new()
                .name("idn-mixer-iem-out".into())
                .spawn(move || {
                    keep_output(&sh, &out, &asked);
                    // (With the flow, before the desk's publisher.)
                    let last = out.lock_ok().take();
                    drop(last);
                    *sh.iem.source.lock_ok() = None;
                })
        };
        let thread = thread
            .map_err(|e| {
                idn_open_protocol::log::log(&format!("mixer: IEM: no IDN output: {e}"));
            })
            .ok();
        OutMaker {
            out,
            ask: Some(ask),
            thread,
        }
    }

    pub(super) fn ask(&self, w: Wanted) {
        if let Some(a) = &self.ask {
            let _ = a.send(w);
        }
    }
}

impl Drop for OutMaker {
    fn drop(&mut self) {
        self.ask = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Keeps `out` as last asked for, until nobody asks any more: the same output for as long
/// as any channel is wanted, whichever they are. One that can't be made is
/// tried again, half a second later and then less often. One made while the desk waited for
/// its Node, which refused every receiver, is made again once the Node has answered.
fn keep_output(sh: &Shared, out: &Mutex<Option<Arc<Output>>>, asked: &Receiver<Wanted>) {
    let mut again =
        idn_common::backoff::Backoff::new(Duration::from_millis(500), Duration::from_secs(30));
    let mut missing: Option<Wanted> = None;
    // The output there is, made while the desk waited.
    let mut refusing: Option<Wanted> = None;
    loop {
        let next = match (&missing, again.current()) {
            (Some(_), Some(wait)) => match asked.recv_timeout(wait) {
                Ok(w) => Some(w),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => missing.take(),
                Err(_) => return,
            },
            _ if refusing.is_some() => match asked.recv_timeout(NODE_LOOK) {
                Ok(w) => Some(w),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if sh.late_node.waits() => {
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => refusing.clone(),
                Err(_) => return,
            },
            _ => asked.recv().ok(),
        };
        let Some(mut w) = next else { return };
        // (Only the last of several.)
        while let Ok(later) = asked.try_recv() {
            w = later;
        }
        missing = None;
        // Kept, with other channels too: each block says how many it has, and the labels
        // which they are. (Made again for another list, or a rename, its receivers lost
        // its sound until they had reconnected.)
        // (Looked at before the publisher is taken: that one is there first.)
        let waits = sh.late_node.waits();
        let good = !w.ids.is_empty() && (waits || refusing.is_none());
        let there = out.lock_ok().clone().filter(|_| good);
        if let Some(o) = there {
            if refusing.is_some() {
                refusing = Some(w.clone());
            }
            o.set_audio_labels(w.labels);
            o.set_audio_origin(&w.origin);
            continue;
        }
        refusing = None;
        let old = out.lock_ok().take();
        drop(old);
        *sh.iem.source.lock_ok() = None;
        if w.ids.is_empty() {
            again.reset();
            continue;
        }
        let name = extra_source_name(&sh.cfg.name, IEM_FLOW_NAME);
        let cfg = OutputConfig {
            audio_labels: w.labels.clone(),
            roles: vec![IEM_ROLE.into()],
            // One stream for every wired listener (`mcast/1`), for those that ask.
            multicast: Some(Default::default()),
            ..OutputConfig::new(&name)
        };
        let publisher = sh.iem.publisher.lock_ok().clone();
        match Output::new(&publisher, cfg) {
            Ok(o) => {
                again.reset();
                o.set_audio_origin(&w.origin);
                *sh.iem.source.lock_ok() = Some(publisher.full_name(&name));
                *out.lock_ok() = Some(Arc::new(o));
                refusing = waits.then_some(w);
            }
            Err(e) => {
                // (Said at the first try.)
                if again.current().is_none() {
                    idn_open_protocol::log::log(&format!(
                        "mixer: IEM: the IDN output {name:?}: {e}"
                    ));
                }
                again.next();
                missing = Some(w);
            }
        }
    }
}

/// How often the IEM flow's output of a waiting desk looks whether the Node has answered.
const NODE_LOOK: Duration = Duration::from_secs(1);

/// A block read: to the IDN output when there is one, its buffers shared with it (not
/// copied: shared sound buffers) and a buffer of the pool's handed to
/// the clock thread in their place; else its own buffers back to the clock thread.
pub(super) fn hand_on(
    sh: &Shared,
    out: &OutMaker,
    pool: &idn_open_protocol::api::SamplePool,
    spare: &SyncSender<Vec<Vec<f32>>>,
    audio: Vec<Vec<f32>>,
    goes: Goes,
    block: usize,
) {
    // (Never waited for: held only as another output takes its place.)
    let out = out.out.try_lock_ok();
    let Some(o) = out.as_deref().and_then(Option::as_ref) else {
        let _ = spare.try_send(audio);
        return;
    };
    let n = audio.len();
    let shared = audio.into_iter().map(|c| pool.share(c)).collect();
    let _ = o.send_audio(
        AudioBlock::shared(sh.rate, shared),
        goes.options(sh.paced_by_site.load(Ordering::Relaxed)),
    );
    // (Empty, with room for a block: the tap fills them.)
    let next = (0..n)
        .map(|_| {
            let mut v = pool.take(0);
            v.reserve(block);
            v
        })
        .collect();
    let _ = spare.try_send(next);
}

#[cfg(test)]
mod out_tests {
    use super::*;
    use idn_open_protocol::api::AudioOptions;

    /// A block for the wired listeners goes out with the times it was tapped with: its
    /// stamp, and its sample numbers.
    #[test]
    fn a_wired_block_keeps_its_times() {
        use idn_open_protocol::input::{Input, InputConfig, InputEvent};
        use idn_sound::time::{Account, Clock};
        let c = Console::start(ConsoleConfig {
            name: "IEM numbers test".into(),
            channels: 4,
            inputs: 4,
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let sh = &c.shared;
        let publisher = sh.iem.publisher.lock_ok().clone();
        let output = Output::new(&publisher, OutputConfig::new("IEM numbers")).unwrap();
        let input = Input::open(InputConfig::new(&format!("127.0.0.1:{}", output.port()))).unwrap();
        let out = OutMaker {
            out: Arc::new(Mutex::new(Some(Arc::new(output)))),
            ask: None,
            thread: None,
        };
        let pool = idn_open_protocol::api::SamplePool::new(8);
        let (spare, _back) = std::sync::mpsc::sync_channel(4);
        let goes = Goes {
            stamp: 17_000_000_000_000_000,
            account: Some(Account::taken(48_000, sh.rate, Clock::Site(7)).after(1_333_333)),
        };
        let mut came = None;
        idn_common::testing::wait_for("a block", Duration::from_secs(20), || {
            hand_on(sh, &out, &pool, &spare, vec![vec![0.1; 64]], goes, 64);
            if let Some(InputEvent::Audio(a)) = input.recv(Duration::from_millis(10)) {
                came = Some((a.header.timestamp, a.account));
            }
            came.is_some()
        });
        assert_eq!(came, Some((goes.stamp, goes.account)));
    }

    /// Another list of channels, or other names: the IDN output stays, and a receiver of
    /// it gets the new list's sound over the connection it has. No channel: it goes.
    #[test]
    fn the_wired_output_stays_with_another_list_of_channels() {
        use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
        let c = Console::start(ConsoleConfig {
            name: "IEM output test".into(),
            channels: 4,
            inputs: 4,
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let sh = &c.shared;
        let out: Mutex<Option<Arc<Output>>> = Mutex::default();
        let (ask, asked) = channel::<Wanted>();
        let wanted = |ids: &[usize]| {
            let labels: Vec<String> = ids.iter().map(|i| format!("ch {}", i + 1)).collect();
            Wanted {
                ids: Arc::new(ids.to_vec()),
                origin: idn_open_protocol::node::routing::AudioOrigin {
                    kind: "desk".into(),
                    device: "IEM output test".into(),
                    channels: labels.clone(),
                },
                labels,
            }
        };
        std::thread::scope(|s| {
            // (Moved in: dropped with a failed check too, so the thread ends.)
            let ask = ask;
            let out = &out;
            s.spawn(move || keep_output(sh, out, &asked));
            ask.send(wanted(&[0])).unwrap();
            let within = Duration::from_secs(20);
            idn_common::testing::wait_for("the output", within, || out.lock_ok().is_some());
            let first = out.lock_ok().clone().unwrap();
            let addr = format!("127.0.0.1:{}", first.port());
            let input = Input::open(InputConfig::new(&addr)).unwrap();
            // Blocks of `n` channels sent until one of them comes; whether the receiver
            // lost its connection before that.
            let hears = |n: usize| {
                let mut lost = false;
                let heard = idn_common::testing::wait_until(within, || {
                    let block = AudioBlock::shared(
                        48_000,
                        (0..n).map(|_| vec![0.1f32; 480].into()).collect(),
                    );
                    let _ = first.send_audio(block, AudioOptions::default());
                    match input.recv(Duration::from_millis(10)) {
                        Some(InputEvent::Audio(a)) => a.channels.len() == n,
                        Some(InputEvent::State(at)) => {
                            lost |= !matches!(at, ConnectionState::Connected(_));
                            false
                        }
                        _ => false,
                    }
                });
                (heard, lost)
            };
            assert!(hears(1).0);
            ask.send(wanted(&[0, 2, 3])).unwrap();
            ask.send(wanted(&[1, 2])).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let now = out.lock_ok().clone().expect("still there");
            assert!(Arc::ptr_eq(&first, &now));
            assert_eq!(hears(2), (true, false));
            ask.send(wanted(&[])).unwrap();
            idn_common::testing::wait_for("none", within, || out.lock_ok().is_none());
            assert!(sh.iem.source.lock_ok().is_none());
        });
    }
}
