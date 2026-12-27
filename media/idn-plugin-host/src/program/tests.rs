//! The plugin host's tests: a chain's restarts and commands with a plugin made here.

use super::commands::command;
use super::main_thread::{TRY_AGAIN, restarts};
use super::*;

/// Changes for a plugin that isn't processed (bypassed) keep one value a parameter,
/// the newest, not every change.
#[test]
fn a_waiting_parameter_keeps_its_newest_value_only() {
    let q = ToAudio::default();
    for k in 0..10_000 {
        q.set(3, f64::from(k) / 10_000.0);
        q.set(7, 0.5);
    }
    let mut pending = Vec::new();
    q.take_into(&mut pending);
    assert_eq!(pending, vec![(3, 0.9999), (7, 0.5)]);
    q.take_into(&mut pending);
    assert_eq!(pending.len(), 2, "taken once");
}

/// What it does to the sound, and that it is alive.
struct Gain {
    by: f32,
    _alive: Arc<()>,
}

impl Processor for Gain {
    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        for x in io.iter_mut().flat_map(|c| &mut c[..frames]) {
            *x *= self.by;
        }
    }
}

/// A plugin that asks to be restarted, always or `only_once`; its first `refuses`
/// restarts fail.
#[derive(Default)]
struct Asks {
    alive: Arc<()>,
    starts: u32,
    refuses: u32,
    only_once: bool,
}

impl Asks {
    fn gain(&self, by: f32) -> Gain {
        Gain {
            by,
            _alive: self.alive.clone(),
        }
    }
}

impl Plugin for Asks {
    fn name(&self) -> String {
        "Asks".into()
    }
    fn latency(&mut self) -> u32 {
        self.starts * 64
    }
    fn tail(&mut self) -> Option<u32> {
        Some(1000 + self.starts)
    }
    fn params(&mut self) -> Vec<Param> {
        Vec::new()
    }
    fn set_param(&mut self, _: u32, _: f64) {}
    fn save(&mut self) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
    fn load(&mut self, _: &[u8]) -> Result<(), String> {
        Ok(())
    }
    fn processor(&mut self) -> Box<dyn Processor> {
        Box::new(self.gain(2.0))
    }
    fn edits(&mut self) -> Vec<(u32, f64)> {
        Vec::new()
    }
    fn has_editor(&mut self) -> bool {
        false
    }
    fn open_editor(&mut self, _: &HostWindow) -> Result<(u32, u32), String> {
        Err("none".into())
    }
    fn close_editor(&mut self) {}
    fn take_restart(&mut self) -> bool {
        !self.only_once || self.starts == 0
    }
    fn restart(&mut self) -> Result<Box<dyn Processor>, String> {
        assert_eq!(Arc::strong_count(&self.alive), 1, "the old one is gone");
        self.starts += 1;
        if self.starts <= self.refuses {
            return Err("not now".into());
        }
        Ok(Box::new(self.gain(3.0)))
    }
}

/// `plugin` alone in chain 5 (mono), its processor on `audio`.
fn chain_of(mut plugin: Asks, audio: &Sender<AudioJob>) -> Chain {
    let (ack, installed) = channel();
    let first = vec![Place::new(plugin.processor(), false)];
    audio.send(AudioJob::Install(1, first, ack)).unwrap();
    installed.recv_timeout(Duration::from_secs(5)).unwrap();
    let slot = Slot::new(Some(Box::new(plugin)), 1, false);
    Chain::new(vec![slot], 1, 48_000.0, 4)
}

/// Block 1 of 0.5 through chain 5.
fn half_through(audio: &Sender<AudioJob>, results: &Receiver<(u64, ChainAudio)>) -> Vec<f32> {
    let block = ChainAudio {
        chain: 5,
        channels: 1,
        frames: 4,
        data: vec![0.5; 4],
    };
    audio.send(AudioJob::Block(1, block)).unwrap();
    results.recv_timeout(Duration::from_secs(5)).unwrap().1.data
}

/// What 0.5 comes out of chain 5 as once a plugin put in it is heard alone (48 kHz, at
/// most 128 samples of latency).
fn half_settled(audio: &Sender<AudioJob>, results: &Receiver<(u64, ChainAudio)>) -> Vec<f32> {
    for _ in 0..(128 + 96 + 960) / 4 {
        half_through(audio, results);
    }
    half_through(audio, results)
}

/// A plugin that asks to be restarted is stopped (its processor dropped first), started
/// again and played with its new latency; asking again at once, it waits its turn.
#[test]
fn a_plugin_that_asks_is_restarted() {
    let (done, results) = channel();
    let audio = audio_worker(5, done, Levels::default(), None);
    let mut c = chain_of(Asks::default(), &audio);
    let (events, heard) = channel();
    // (Its audio side is let go within a try's wait; on a busy machine, a later one's.)
    let until = Instant::now() + Duration::from_secs(5);
    while c.latency() == 0 && Instant::now() < until {
        restarts(5, &mut c, &audio, &events, None);
    }
    assert_eq!(c.latency(), 64);
    restarts(5, &mut c, &audio, &events, None);
    assert!(c.plugins[0].restart.asked, "kept for its turn");
    assert_eq!(c.latency(), 64, "not again at once");
    assert_eq!(
        half_settled(&audio, &results),
        [1.5; 4],
        "the new one plays"
    );
    assert!(heard.try_recv().is_err(), "nothing failed");
}

/// A plugin that can't be started again is told by its place, not as its chain's end;
/// the sound passes without it and its latency isn't counted, until a later restart of
/// it works, which is told too.
#[test]
fn a_plugin_that_cant_start_again_is_left_out_until_it_can() {
    let (done, results) = channel();
    let audio = audio_worker(5, done, Levels::default(), None);
    let plugin = Asks {
        refuses: 1,
        ..Default::default()
    };
    let mut c = chain_of(plugin, &audio);
    let (events, heard) = channel();
    let next = |c: &mut Chain| -> Value {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            restarts(5, c, &audio, &events, None);
            if let Ok(Msg::Json(v)) = heard.try_recv() {
                return v;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("nothing told");
    };
    let e = next(&mut c);
    assert_eq!(e["event"], "plugin_failed");
    assert_eq!((&e["chain"], &e["index"]), (&json!(5), &json!(0)));
    assert!(e["error"].as_str().unwrap().contains("not now"), "{e}");
    assert_eq!(c.latency(), 0, "not counted while it doesn't play");
    assert_eq!(half_through(&audio, &results), [0.5; 4], "without it");
    let e = next(&mut c);
    assert_eq!(
        e,
        json!({"event": "plugin_running", "chain": 5, "index": 0})
    );
    assert_eq!(c.latency(), 128);
    assert_eq!(half_settled(&audio, &results), [1.5; 4], "it plays again");
}

/// A plugin that couldn't be started again and doesn't ask any more is tried again once
/// its wait is over (it stayed out for good), and then no more.
#[test]
fn a_plugin_that_cant_start_again_is_tried_by_itself() {
    let (done, results) = channel();
    let audio = audio_worker(5, done, Levels::default(), None);
    let plugin = Asks {
        refuses: 1,
        only_once: true,
        ..Default::default()
    };
    let mut c = chain_of(plugin, &audio);
    let (events, heard) = channel();
    let until = Instant::now() + Duration::from_secs(10);
    while c.plugins[0].restart.failed.is_none() && Instant::now() < until {
        restarts(5, &mut c, &audio, &events, None);
    }
    let r = &mut c.plugins[0].restart;
    assert!(r.failed.is_some());
    let (waits, at) = r.again.as_mut().expect("to be tried again");
    assert_eq!(waits.current(), Some(TRY_AGAIN.0));
    // Its wait over, and the least time between two restarts.
    *at = Instant::now();
    r.last = None;
    while c.plugins[0].restart.failed.is_some() && Instant::now() < until {
        restarts(5, &mut c, &audio, &events, None);
    }
    assert!(c.plugins[0].restart.failed.is_none());
    assert!(c.plugins[0].restart.again.is_none(), "nothing more to try");
    assert_eq!(half_settled(&audio, &results), [1.5; 4], "it plays again");
    let told: Vec<String> = heard
        .try_iter()
        .filter_map(|m| match m {
            Msg::Json(v) => v["event"].as_str().map(str::to_owned),
            _ => None,
        })
        .collect();
    assert_eq!(told, ["plugin_failed", "plugin_running"]);
}

/// The latency's answer has each plugin's tail by its place: null where none is
/// reported (an empty place).
#[test]
fn a_chain_tells_its_plugins_tails() {
    let (done, _results) = channel();
    let audio = audio_worker(5, done, Levels::default(), None);
    let mut c = chain_of(Asks::default(), &audio);
    c.plugins.push(Slot::new(None, 2, false));
    let rl = Rc::new(RunLoop::default());
    let r = command(
        &json!({"cmd": "latency", "chain": 5}),
        &mut Some(c),
        &rl,
        &mut 3,
        &audio,
        5,
        &Levels::default(),
        None,
    )
    .unwrap();
    assert_eq!(r, json!({"latency": 0, "tails": [1000, null]}));
}

/// A chain command says which plugin couldn't be loaded.
#[test]
fn a_chain_that_cant_load_says_which_plugin() {
    let (audio, _jobs) = channel::<AudioJob>();
    let rl = Rc::new(RunLoop::default());
    let v = json!({"cmd": "chain", "chain": 5, "channels": 1,
        "plugins": [{"key": "other:/a#x"}]});
    let r = command(
        &v,
        &mut None,
        &rl,
        &mut 1,
        &audio,
        5,
        &Levels::default(),
        None,
    )
    .unwrap();
    assert_eq!(r["index"], 0);
    assert!(r["error"].as_str().unwrap().contains("other:/a#x"), "{r}");
}

/// With `leave_out` a plugin that can't be loaded keeps its place, empty, and is told
/// with its place; the chain is there. Nothing can be asked of the empty place, its
/// bypass is kept, and a plugin that can't be loaded isn't fitted in it.
#[test]
fn a_chain_leaves_out_what_it_cant_load() {
    let (done, results) = channel();
    let audio = audio_worker(5, done, Levels::default(), None);
    let rl = Rc::new(RunLoop::default());
    let (mut chain, mut owner, levels) = (None, 1, Levels::default());
    let mut ask = |v: Value| command(&v, &mut chain, &rl, &mut owner, &audio, 5, &levels, None);
    let r = ask(
        json!({"cmd": "chain", "chain": 5, "channels": 1, "leave_out": true,
        "plugins": [{"empty": true}, {"key": "other:/a#x"}]}),
    )
    .unwrap();
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(r["plugins"].as_array().unwrap().len(), 2);
    let failed = r["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1, "the one meant to be empty isn't told: {r}");
    assert_eq!(failed[0]["index"], 1);
    assert!(failed[0]["error"].as_str().unwrap().contains("other:/a#x"));
    assert_eq!(half_through(&audio, &results), [0.5; 4], "the sound passes");
    for cmd in ["state", "params", "editor"] {
        let e = ask(json!({"cmd": cmd, "chain": 5, "index": 1})).unwrap_err();
        assert_eq!(e, ABSENT, "{cmd}");
    }
    let r = ask(json!({"cmd": "bypass", "chain": 5, "index": 1, "on": true})).unwrap();
    assert_eq!(r["latency"], 0);
    let e = ask(json!({"cmd": "fit", "chain": 5, "index": 1, "key": "other:/a#x"}));
    assert!(e.unwrap_err().contains("other:/a#x"));
    assert!(ask(json!({"cmd": "fit", "chain": 5, "index": 2, "key": "other:/a#x"})).is_err());
    assert_eq!(half_through(&audio, &results), [0.5; 4]);
}

/// A mono chain feeds both inputs of a stereo plugin; a mono plugin's output goes on
/// both channels of a stereo chain.
#[test]
fn channels_wrap_between_chain_and_plugin() {
    let io = vec![vec![1.0f32; 4]];
    let mut inbuf = vec![vec![0.0f32; 4]; 2];
    copy_in(&io, 1, &mut inbuf, 4);
    assert!(inbuf.iter().all(|b| b == &[1.0; 4]));
    let mut io = vec![vec![0.0f32; 4]; 2];
    copy_out(&[vec![2.0f32; 4]], &mut io, 2, 3);
    assert!(io.iter().all(|b| b == &[2.0, 2.0, 2.0, 0.0]));
}
