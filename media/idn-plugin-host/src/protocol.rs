//! The pipe between the desk and `idn-plugin-host`: frames of a 4-byte little-endian
//! length, a kind byte and a payload. Kind 1: a JSON object (control requests, with an
//! `id`, and their answers). Kind 2: audio, the inputs of a block or its results.
//!
//! Requests (`cmd`; scanning for plugins is a run of its own, `--scan`):
//! - `chain` `{"chain", "channels", "rate", "block", "plugins": [{"key", "state"}]}` →
//!   `{"latency", "plugins": [{"name", "params": […]}]}`: creates (or replaces) a chain of
//!   plugins run in series; `state` is a plugin's saved state (base64), optional. One that
//!   can't be loaded: `{"error", "index"}`, its place in the chain.
//! - `remove` `{"chain"}`.
//! - `params` `{"chain", "index"}` → `{"params": [{"id", "name", "min", "max", "default",
//!   "value", "text"}]}`.
//! - `set` `{"chain", "index", "param", "value"}`.
//! - `state` `{"chain", "index"}` → `{"state": base64}` (empty: it keeps none); one the
//!   plugin couldn't save is `{"error"}`.
//! - `load` `{"chain", "index", "state"}`, `bypass` `{"chain", "index", "on"}`, `latency`
//!   `{"chain"}` → `{"latency"}`; `levels` `{"chain"}` → `{"levels"}`.
//! - `editor` `{"chain", "index", "parent"?, "title"?}` → `{"open", "platform", "window"}`:
//!   shows the plugin's own interface in a window of the host's, inside the application's
//!   window `parent` (`x11:ID`, `hwnd:ID`) or as a window of its own (titled `title`).
//! - `editor_close` `{"chain", "index"}`.
//! - `patient` `{"wait_ms"}` (no chain): from the next block on every chain is waited for up
//!   to that long, as an export has no clock to keep; 0: as the live desk needs it again.
//!
//! Events from the host (no `id`): `{"event": "editor_closed", "chain", "index"}` (the
//! user closed the window), `{"event": "param", "chain", "index", "param", "value"}` (a
//! parameter moved in the plugin's own window), `{"event": "stuck", "chain"}` (it missed a
//! block: left out until it answers) and `{"event": "running", "chain"}` (it answers
//! again), `{"event": "failed", "chain", "error"}` (its audio thread ended: left out),
//! `{"event": "plugin_failed", "chain", "index", "error"}` (that plugin asked to be
//! restarted and couldn't be started again: the chain plays on without it, its latency not
//! counted; the host tries it again after 5 s, then twice as long each time up to a
//! minute) and `{"event": "plugin_running", "chain", "index"}` (a later restart of it
//! worked: it plays again).
//!
//! A plugin that asks to be restarted (its latency or ports changed) is stopped and
//! started by the host, its chain playing on without it meanwhile; `latency` then answers
//! the new one. What it asks while it is being started is met by that start.
//!
//! Audio: a block number, then per chain its number, channel count, frame count and the
//! samples, planar f32. Kind 2 carries it on the pipe; kind 3 says where it is in the
//! shared memory the desk made (`shm` `{"name", "slots", "slot_bytes", "busy_chains"}`,
//! answered once the host has it mapped): block *k* in slot *k* mod [`SHM_SLOTS`], its inputs at
//! [`shm_inputs`], its results at [`shm_results`], each behind a stamp ([`shm_put`]: odd
//! while being written) and carrying its block number. A block whose stamp doesn't match
//! before and after it is copied (the other side came round to the slot again meanwhile)
//! is dropped, never another block's sound played. A block that doesn't fit, or no shared
//! memory, goes on the pipe as before.
//!
//! After the slots, each chain's threads note the plugin they are in ([`shm_busy`],
//! `busy_chains` in the `shm` request): read by the desk when the host crashes, to tell
//! which plugin did it.

use serde_json::Value;
use std::io::{self, Read, Write};

/// One chain's audio in a block: planar, `channels` × `frames` samples.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainAudio {
    pub chain: u32,
    pub channels: u16,
    pub frames: u32,
    pub data: Vec<f32>,
}

impl ChainAudio {
    /// Channel `c`'s samples.
    pub fn channel(&self, c: usize) -> &[f32] {
        let f = self.frames as usize;
        &self.data[c * f..(c + 1) * f]
    }
}

/// A message on the pipe.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Json(Value),
    Audio {
        seq: u64,
        chains: Vec<ChainAudio>,
    },
    /// Block `seq` is in slot `slot` of the shared memory, `len` bytes. `within_us`: how
    /// long the desk waits for its results from now, µs (0: not said; and in an answer).
    AudioShm {
        seq: u64,
        slot: u32,
        len: u32,
        within_us: u32,
    },
}

/// Slots in the shared memory: a block in flight and the one before it, with room.
pub const SHM_SLOTS: usize = 4;
/// Each slot's inputs or results, at most: 64 stereo chains of 8192 frames.
pub const SHM_SLOT_BYTES: usize = 4 << 20;
/// Chains that can note which plugin they are in ([`shm_busy`]); a chain past these
/// notes nothing (a crash in it is then not tied to a plugin).
pub const SHM_BUSY_CHAINS: usize = 256;
/// Where the notes start: after the slots.
pub const SHM_BUSY_AT: usize = SHM_SLOTS * 2 * SHM_SLOT_BYTES;
/// The shared memory's whole size.
pub const SHM_BYTES: usize = SHM_BUSY_AT + SHM_BUSY_CHAINS * 2 * 8;

/// Where chain place `lane`'s note is (a u64, [`busy_mark`]): its audio thread's, or its
/// main thread's (`main`). Each thread writes the plugin it is about to call before the
/// call and clears it after, so that when the host crashes the desk can read which
/// plugins were running. One store a plugin a block: nothing locked or
/// allocated.
pub fn shm_busy(lane: usize, main: bool) -> usize {
    SHM_BUSY_AT + (lane * 2 + usize::from(main)) * 8
}

/// A note's "in use" bit (a note of 0: the thread is in no plugin).
const BUSY_ON: u64 = 1 << 63;
/// A note's "main thread" bit (a plugin's window, timers, loading, its state).
const BUSY_MAIN: u64 = 1 << 62;
/// The chain number's bits (above the plugin's).
const BUSY_CHAIN: u64 = (1 << 30) - 1;

/// What a chain's thread was in, read from its note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Running {
    /// The chain's number.
    pub chain: u32,
    /// The plugin's place in the chain (from 0); `None`: the chain's plugins, not one of
    /// them (building or dropping the chain, its windows' events).
    pub plugin: Option<usize>,
    /// On the chain's main thread (not its sound).
    pub main: bool,
}

/// The note for a thread of chain `chain` in its plugin `plugin` (or its plugins, `None`).
pub fn busy_mark(chain: u32, plugin: Option<usize>, main: bool) -> u64 {
    let p = plugin.map_or(0, |i| (i as u64).saturating_add(1).min(u64::from(u32::MAX)));
    let thread = if main { BUSY_MAIN } else { 0 };
    BUSY_ON | thread | ((u64::from(chain) & BUSY_CHAIN) << 32) | p
}

/// What a note says (`None`: the thread was in no plugin).
pub fn busy_read(v: u64) -> Option<Running> {
    if v & BUSY_ON == 0 {
        return None;
    }
    let p = v & u64::from(u32::MAX);
    Some(Running {
        chain: ((v >> 32) & BUSY_CHAIN) as u32,
        plugin: (p > 0).then(|| (p - 1) as usize),
        main: v & BUSY_MAIN != 0,
    })
}

/// Where slot `slot`'s inputs start.
pub fn shm_inputs(slot: usize) -> usize {
    slot * 2 * SHM_SLOT_BYTES
}

/// Where slot `slot`'s results start.
pub fn shm_results(slot: usize) -> usize {
    shm_inputs(slot) + SHM_SLOT_BYTES
}

/// The most a block takes in a slot (after its stamp).
pub const SHM_ITEM_BYTES: usize = SHM_SLOT_BYTES - 8;

/// Writes block `seq`'s bytes at `at` (a slot's inputs or results) behind its stamp:
/// `2 (seq + 1) + 1` while being written, `2 (seq + 1)` once whole. False if it doesn't fit.
pub fn shm_put(r: &idn_common::shm::Region, at: usize, seq: u64, b: &[u8]) -> bool {
    use std::sync::atomic::{Ordering, fence};
    let Some(stamp) = r.atomic_u64(at).filter(|_| b.len() <= SHM_ITEM_BYTES) else {
        return false;
    };
    let whole = (seq + 1) * 2;
    stamp.store(whole + 1, Ordering::Relaxed);
    fence(Ordering::Release);
    let ok = r.write(at + 8, b);
    stamp.store(whole, Ordering::Release);
    ok
}

/// Block `seq`'s bytes from `at` into `b` (its length as told); false if the slot doesn't
/// hold that block whole for the whole copy.
pub fn shm_get(r: &idn_common::shm::Region, at: usize, seq: u64, b: &mut [u8]) -> bool {
    use std::sync::atomic::{Ordering, fence};
    let Some(stamp) = r.atomic_u64(at).filter(|_| b.len() <= SHM_ITEM_BYTES) else {
        return false;
    };
    let whole = (seq + 1) * 2;
    if stamp.load(Ordering::Acquire) != whole || !r.read(at + 8, b) {
        return false;
    }
    fence(Ordering::Acquire);
    stamp.load(Ordering::Relaxed) == whole
}

/// A block as bytes: its number, the chain count, and each chain (number, channels,
/// frames, samples as f32 little-endian), the samples copied whole.
pub fn put_chains(p: &mut Vec<u8>, seq: u64, chains: &[ChainAudio]) {
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&(chains.len() as u32).to_le_bytes());
    for c in chains {
        p.extend_from_slice(&c.chain.to_le_bytes());
        p.extend_from_slice(&c.channels.to_le_bytes());
        p.extend_from_slice(&c.frames.to_le_bytes());
        #[cfg(target_endian = "little")]
        {
            // SAFETY: f32s as their bytes (little-endian already).
            let bytes = unsafe {
                std::slice::from_raw_parts(c.data.as_ptr() as *const u8, c.data.len() * 4)
            };
            p.extend_from_slice(bytes);
        }
        #[cfg(not(target_endian = "little"))]
        for s in &c.data {
            p.extend_from_slice(&s.to_le_bytes());
        }
    }
}

/// A block from its bytes ([`put_chains`]).
pub fn parse_chains(p: &[u8]) -> io::Result<(u64, Vec<ChainAudio>)> {
    let mut chains = Vec::new();
    let seq = parse_chains_into(p, &mut chains)?;
    Ok((seq, chains))
}

/// [`parse_chains`] into `chains`, a block's the desk handed back: its buffers filled
/// again, nothing allocated while the block's shape stays (each block's were made new
/// and freed on the desk's clock thread). The block's number; on an
/// error, `chains` holds nothing of use.
pub fn parse_chains_into(p: &[u8], chains: &mut Vec<ChainAudio>) -> io::Result<u64> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "short audio frame");
    let u32_at = |i: usize| {
        p.get(i..i + 4)
            .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
    };
    let seq = u64::from_le_bytes(p.get(0..8).ok_or_else(bad)?.try_into().unwrap());
    let n = u32_at(8).ok_or_else(bad)? as usize;
    let mut at = 12;
    chains.truncate(n);
    chains.reserve(n.min(256).saturating_sub(chains.len()));
    for k in 0..n {
        let chain = u32_at(at).ok_or_else(bad)?;
        let channels =
            u16::from_le_bytes(p.get(at + 4..at + 6).ok_or_else(bad)?.try_into().unwrap());
        let frames = u32_at(at + 6).ok_or_else(bad)?;
        at += 10;
        let count = channels as usize * frames as usize;
        let bytes = p.get(at..at + count * 4).ok_or_else(bad)?;
        if k == chains.len() {
            chains.push(ChainAudio {
                chain,
                channels,
                frames,
                data: Vec::new(),
            });
        }
        let c = &mut chains[k];
        (c.chain, c.channels, c.frames) = (chain, channels, frames);
        let data = &mut c.data;
        data.clear();
        data.resize(count, 0.0);
        #[cfg(target_endian = "little")]
        // SAFETY: `count` f32s' room, filled from as many bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data.as_mut_ptr() as *mut u8, count * 4)
        };
        #[cfg(not(target_endian = "little"))]
        for (d, s) in data.iter_mut().zip(bytes.chunks_exact(4)) {
            *d = f32::from_le_bytes(s.try_into().unwrap());
        }
        at += count * 4;
    }
    Ok(seq)
}

/// The largest frame accepted (a block of 64 chains of 2 channels at 4096 frames is far
/// below it).
const MAX_FRAME: usize = 64 << 20;

/// The kinds of frame.
const JSON: u8 = 1;
const AUDIO: u8 = 2;
const AUDIO_SHM: u8 = 3;

/// A JSON message's bytes, for [`write_json`]. Over what the other side reads, an error in
/// its place (the same request's): it was written anyway, the reader took it for a broken
/// pipe, and the host was restarted over and over.
pub fn json_bytes(v: &Value) -> io::Result<Vec<u8>> {
    let p = serde_json::to_vec(v).map_err(io::Error::other)?;
    if p.len() < MAX_FRAME {
        return Ok(p);
    }
    let mut e = serde_json::json!({
        "error": format!("{} MB: too large to pass (a plugin's state over 48 MB?)", p.len() >> 20)
    });
    if let Some(id) = v.get("id") {
        e["id"] = id.clone();
    }
    serde_json::to_vec(&e).map_err(io::Error::other)
}

/// Writes a JSON message made into bytes already ([`json_bytes`]).
pub fn write_json(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    write_frame(w, JSON, bytes)
}

fn write_frame(w: &mut impl Write, kind: u8, p: &[u8]) -> io::Result<()> {
    if p.len() + 1 > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a frame too large",
        ));
    }
    w.write_all(&((p.len() + 1) as u32).to_le_bytes())?;
    w.write_all(&[kind])?;
    w.write_all(p)
}

pub fn write_msg(w: &mut impl Write, m: &Msg) -> io::Result<()> {
    let mut p = Vec::new();
    match m {
        Msg::Json(v) => write_json(w, &json_bytes(v)?),
        Msg::Audio { seq, chains } => {
            put_chains(&mut p, *seq, chains);
            write_frame(w, AUDIO, &p)
        }
        Msg::AudioShm {
            seq,
            slot,
            len,
            within_us,
        } => {
            p.extend_from_slice(&seq.to_le_bytes());
            p.extend_from_slice(&slot.to_le_bytes());
            p.extend_from_slice(&len.to_le_bytes());
            p.extend_from_slice(&within_us.to_le_bytes());
            write_frame(w, AUDIO_SHM, &p)
        }
    }
}

/// A frame as read, not looked into yet: its kind's byte, then what it holds.
pub struct RawFrame(Vec<u8>);

impl RawFrame {
    /// A JSON message: it can be megabytes (a plugin's state), which takes a while to parse.
    pub fn is_json(&self) -> bool {
        self.0.first() == Some(&JSON)
    }

    /// The message in it.
    pub fn parse(&self) -> io::Result<Msg> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "short audio frame");
        let (&kind, p) = self.0.split_first().ok_or_else(bad)?;
        match kind {
            JSON => Ok(Msg::Json(
                serde_json::from_slice(p).map_err(io::Error::other)?,
            )),
            AUDIO => {
                let (seq, chains) = parse_chains(p)?;
                Ok(Msg::Audio { seq, chains })
            }
            AUDIO_SHM => {
                let p = p.get(..20).ok_or_else(bad)?;
                Ok(Msg::AudioShm {
                    seq: u64::from_le_bytes(p[0..8].try_into().unwrap()),
                    slot: u32::from_le_bytes(p[8..12].try_into().unwrap()),
                    len: u32::from_le_bytes(p[12..16].try_into().unwrap()),
                    within_us: u32::from_le_bytes(p[16..20].try_into().unwrap()),
                })
            }
            k => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("kind {k}"),
            )),
        }
    }
}

/// The next frame, whole.
pub fn read_frame(r: &mut impl Read) -> io::Result<RawFrame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes"),
        ));
    }
    Ok(RawFrame(idn_common::body::read(r, len)?))
}

pub fn read_msg(r: &mut impl Read) -> io::Result<Msg> {
    read_frame(r)?.parse()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_gives_only_its_own_block_and_only_whole() {
        let r = idn_common::shm::Region::create("idn-plugins-t", SHM_SLOT_BYTES).unwrap();
        assert!(shm_put(&r, 0, 5, b"block five"));
        let mut b = [0u8; 10];
        assert!(shm_get(&r, 0, 5, &mut b));
        assert_eq!(&b, b"block five");
        assert!(!shm_get(&r, 0, 1, &mut b), "another block's number");
        // Being written (the stamp odd): not taken.
        r.atomic_u64(0)
            .unwrap()
            .store(6 * 2 + 1, std::sync::atomic::Ordering::Relaxed);
        assert!(!shm_get(&r, 0, 5, &mut b) && !shm_get(&r, 0, 6, &mut b));
        // A slot never written isn't block 0.
        let mut z = [0u8; 4];
        assert!(!shm_get(&r, 4096, 0, &mut z));
        assert!(
            !shm_put(&r, 0, 1, &vec![0u8; SHM_ITEM_BYTES + 1]),
            "too large"
        );
    }

    /// A block parsed into one handed back fills its buffers again, as `parse_chains`
    /// would make them: nothing made while the block's shape stays.
    #[test]
    fn a_block_parses_into_buffers_handed_back() {
        let block = |seq: u64, v: f32| {
            let mut p = Vec::new();
            let chains = [
                ChainAudio {
                    chain: 1,
                    channels: 2,
                    frames: 4,
                    data: vec![v; 8],
                },
                ChainAudio {
                    chain: 7,
                    channels: 1,
                    frames: 4,
                    data: vec![-v; 4],
                },
            ];
            put_chains(&mut p, seq, &chains);
            p
        };
        let (seq, mut chains) = parse_chains(&block(1, 0.5)).unwrap();
        assert_eq!(seq, 1);
        let at: Vec<*const f32> = chains.iter().map(|c| c.data.as_ptr()).collect();
        assert_eq!(parse_chains_into(&block(2, 0.25), &mut chains).unwrap(), 2);
        assert_eq!(chains, parse_chains(&block(2, 0.25)).unwrap().1);
        let now: Vec<*const f32> = chains.iter().map(|c| c.data.as_ptr()).collect();
        assert_eq!(now, at, "the same buffers");
        // Fewer chains: those past them let go; a damaged block an error.
        let mut one = Vec::new();
        put_chains(&mut one, 3, &chains[..1]);
        assert_eq!(parse_chains_into(&one, &mut chains).unwrap(), 3);
        assert_eq!(chains.len(), 1);
        assert!(parse_chains_into(&one[..one.len() - 1], &mut chains).is_err());
    }

    /// A note says back the chain, the plugin and the thread it was written with; 0 is
    /// no plugin; the notes sit after the slots, each its own u64.
    #[test]
    fn busy_notes_round_trip() {
        assert_eq!(busy_read(0), None);
        for (chain, plugin, main) in [
            (1, Some(0), false),
            (1000, Some(7), true),
            (1263, None, false),
            (5, None, true),
        ] {
            assert_eq!(
                busy_read(busy_mark(chain, plugin, main)),
                Some(Running {
                    chain,
                    plugin,
                    main
                })
            );
            assert_ne!(busy_mark(chain, plugin, main), 0);
        }
        assert_eq!(shm_busy(0, false), SHM_BUSY_AT);
        assert_eq!(shm_busy(0, true), SHM_BUSY_AT + 8);
        assert_eq!(shm_busy(SHM_BUSY_CHAINS - 1, true) + 8, SHM_BYTES);
        assert!(SHM_BUSY_AT.is_multiple_of(8));
    }

    #[test]
    fn messages_round_trip() {
        let msgs = [
            Msg::Json(serde_json::json!({"id": 3, "cmd": "scan"})),
            Msg::Audio {
                seq: 77,
                chains: vec![
                    ChainAudio {
                        chain: 2,
                        channels: 2,
                        frames: 3,
                        data: vec![0.5, -1.0, 0.25, 1.0, 2.0, 3.0],
                    },
                    ChainAudio {
                        chain: 9,
                        channels: 1,
                        frames: 0,
                        data: vec![],
                    },
                ],
            },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_msg(&mut buf, m).unwrap();
        }
        let mut r = &buf[..];
        for m in &msgs {
            assert_eq!(&read_msg(&mut r).unwrap(), m);
        }
        assert!(read_msg(&mut r).is_err(), "end");
    }

    /// JSON written from bytes made beforehand is the same message, told apart from sound
    /// before it is parsed; one too large to pass goes as an error of the same request.
    #[test]
    fn json_goes_as_bytes_made_beforehand() {
        let v = serde_json::json!({"id": 4, "cmd": "state"});
        let mut buf = Vec::new();
        write_json(&mut buf, &json_bytes(&v).unwrap()).unwrap();
        write_msg(
            &mut buf,
            &Msg::AudioShm {
                seq: 4,
                slot: 1,
                len: 64,
                within_us: 0,
            },
        )
        .unwrap();
        let mut r = &buf[..];
        let first = read_frame(&mut r).unwrap();
        assert!(first.is_json());
        assert_eq!(first.parse().unwrap(), Msg::Json(v));
        assert!(!read_frame(&mut r).unwrap().is_json());
        let large = serde_json::json!({"id": 5, "state": "x".repeat(MAX_FRAME)});
        let e: Value = serde_json::from_slice(&json_bytes(&large).unwrap()).unwrap();
        assert_eq!(e["id"], 5);
        assert!(e["error"].is_string());
    }

    /// What comes over the pipe is never trusted: random bytes, every truncation of real
    /// messages and single bytes changed in them give an error or a message, never a
    /// panic (a frame is never taken past `MAX_FRAME`; a block's samples only as far as
    /// its bytes go).
    #[test]
    fn a_damaged_pipe_gives_errors_not_panics() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut real = Vec::new();
        for m in [
            Msg::Json(serde_json::json!({"cmd": "chain", "chain": 3})),
            Msg::Audio {
                seq: 9,
                chains: vec![ChainAudio {
                    chain: 1,
                    channels: 2,
                    frames: 4,
                    data: vec![0.25; 8],
                }],
            },
            Msg::AudioShm {
                seq: 4,
                slot: 1,
                len: 64,
                within_us: 900,
            },
        ] {
            let mut b = Vec::new();
            write_msg(&mut b, &m).unwrap();
            real.push(b);
        }
        let mut tries: Vec<Vec<u8>> = Vec::new();
        for b in &real {
            for n in 0..b.len() {
                tries.push(b[..n].to_vec());
                let mut c = b.clone();
                c[n] ^= (next() as u8) | 1;
                tries.push(c);
            }
        }
        for _ in 0..2000 {
            let n = (next() % 300) as usize;
            tries.push((0..n).map(|_| next() as u8).collect());
        }
        for t in &tries {
            let _ = read_msg(&mut &t[..]);
            if t.len() > 1 {
                let _ = parse_chains(&t[1..]);
            }
        }
        // A block claiming far more samples than it carries.
        let mut big = Vec::new();
        big.extend_from_slice(&1u64.to_le_bytes());
        big.extend_from_slice(&1u32.to_le_bytes());
        big.extend_from_slice(&1u32.to_le_bytes());
        big.extend_from_slice(&u16::MAX.to_le_bytes());
        big.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_chains(&big).is_err());
    }
}
