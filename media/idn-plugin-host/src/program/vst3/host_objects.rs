//! What a VST3 host provides itself (spec: Steinberg's SDK interfaces, through the `vst3`
//! bindings): the host application (with messages and attribute lists for plugins whose
//! two halves talk), the component handler, the frame a plugin's view sits in (and on
//! Linux its run loop), a memory stream for state, parameter-change queues, an empty
//! event list and the process context.

use crate::program::ToAudio;
#[cfg(target_os = "linux")]
use crate::program::runloop::Call;
use crate::program::runloop::RunLoop;
use idn_common::sync::LockOk as _;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vst3::Steinberg::IBStream_::IStreamSeekMode_;
#[cfg(target_os = "linux")]
use vst3::Steinberg::Linux::{IEventHandlerTrait, ITimerHandlerTrait};
use vst3::Steinberg::Vst::IAttributeList_::AttrID;
use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComPtr, ComWrapper, Interface};

pub(super) struct HostApp;

impl Class for HostApp {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApp {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        let n: Vec<u16> = "IDN Mixer".encode_utf16().collect();
        // SAFETY: the plugin passes a String128 to fill (the IHostApplication contract); the name
        // is 9 of its 128 units.
        let dst = unsafe { &mut *name };
        dst.fill(0);
        dst[..n.len()].copy_from_slice(&n);
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        cid: *mut TUID,
        iid: *mut TUID,
        obj: *mut *mut c_void,
    ) -> tresult {
        // Messages and attribute lists, for plugins whose processor and controller talk.
        // SAFETY: the plugin's class and interface ids, 16-byte TUIDs valid for the call.
        let guid = |t: *mut TUID| unsafe { (*t).map(|c| c as u8) };
        let (cid, iid) = (guid(cid), guid(iid));
        if cid == IMessage::IID && iid == IMessage::IID {
            let m = ComWrapper::new(Message::default());
            if let Some(p) = m.to_com_ptr::<IMessage>() {
                // SAFETY: `obj` is the plugin's out pointer, valid for the call; it takes the
                // reference `into_raw` gave up.
                unsafe { *obj = p.into_raw() as *mut c_void };
                return kResultOk;
            }
        }
        if cid == IAttributeList::IID && iid == IAttributeList::IID {
            let a = ComWrapper::new(Attributes::default());
            if let Some(p) = a.to_com_ptr::<IAttributeList>() {
                // SAFETY: as above.
                unsafe { *obj = p.into_raw() as *mut c_void };
                return kResultOk;
            }
        }
        // SAFETY: as above.
        unsafe { *obj = std::ptr::null_mut() };
        kResultFalse
    }
}

struct Message {
    /// NUL-terminated, empty to start with: a plugin may read it before setting it, and
    /// an empty Vec's pointer dangles.
    id: RefCell<Vec<u8>>,
    attrs: RefCell<Option<ComPtr<IAttributeList>>>,
}

impl Default for Message {
    fn default() -> Self {
        Message {
            id: RefCell::new(vec![0]),
            attrs: RefCell::new(None),
        }
    }
}

impl Class for Message {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for Message {
    unsafe fn getMessageID(&self) -> FIDString {
        self.id.borrow().as_ptr() as FIDString
    }

    unsafe fn setMessageID(&self, id: FIDString) {
        let mut v = if id.is_null() {
            Vec::new()
        } else {
            // SAFETY: a non-null FIDString is a NUL-ended C string (VST3), copied before the call
            // returns.
            unsafe { CStr::from_ptr(id) }.to_bytes().to_vec()
        };
        v.push(0);
        *self.id.borrow_mut() = v;
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        let mut a = self.attrs.borrow_mut();
        if a.is_none() {
            *a = ComWrapper::new(Attributes::default()).to_com_ptr::<IAttributeList>();
        }
        a.as_ref().map_or(std::ptr::null_mut(), |p| p.as_ptr())
    }
}

#[derive(Clone)]
enum Attr {
    Int(i64),
    Float(f64),
    Str(Vec<u16>),
    Bin(Vec<u8>),
}

#[derive(Default)]
struct Attributes {
    map: RefCell<HashMap<Vec<u8>, Attr>>,
}

impl Class for Attributes {
    type Interfaces = (IAttributeList,);
}

fn key(id: AttrID) -> Vec<u8> {
    if id.is_null() {
        Vec::new()
    } else {
        // SAFETY: as in `setMessageID`: a non-null id is a NUL-ended C string.
        unsafe { CStr::from_ptr(id) }.to_bytes().to_vec()
    }
}

impl IAttributeListTrait for Attributes {
    unsafe fn setInt(&self, id: AttrID, value: int64) -> tresult {
        self.map.borrow_mut().insert(key(id), Attr::Int(value));
        kResultOk
    }

    unsafe fn getInt(&self, id: AttrID, value: *mut int64) -> tresult {
        match self.map.borrow().get(&key(id)) {
            Some(Attr::Int(v)) => {
                // SAFETY: `value` is the plugin's out pointer, valid for the call.
                unsafe { *value = *v };
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn setFloat(&self, id: AttrID, value: f64) -> tresult {
        self.map.borrow_mut().insert(key(id), Attr::Float(value));
        kResultOk
    }

    unsafe fn getFloat(&self, id: AttrID, value: *mut f64) -> tresult {
        match self.map.borrow().get(&key(id)) {
            Some(Attr::Float(v)) => {
                // SAFETY: as above.
                unsafe { *value = *v };
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn setString(&self, id: AttrID, string: *const TChar) -> tresult {
        let mut v = Vec::new();
        if !string.is_null() {
            let mut p = string;
            // SAFETY: a non-null TChar string is NUL-ended (VST3); read up to its end.
            unsafe {
                while *p != 0 {
                    v.push(*p);
                    p = p.add(1);
                }
            }
        }
        self.map.borrow_mut().insert(key(id), Attr::Str(v));
        kResultOk
    }

    unsafe fn getString(&self, id: AttrID, string: *mut TChar, size: uint32) -> tresult {
        match self.map.borrow().get(&key(id)) {
            // No room even for the terminator (a size under one TChar): nothing written.
            Some(Attr::Str(_)) if string.is_null() || (size as usize) < 2 => kResultFalse,
            Some(Attr::Str(s)) => {
                let room = (size as usize / 2).saturating_sub(1);
                let n = s.len().min(room);
                // SAFETY: `string` is non-null with `size` bytes (checked above); `n` units and the
                // NUL fit in `size / 2`.
                unsafe {
                    std::ptr::copy_nonoverlapping(s.as_ptr(), string, n);
                    *string.add(n) = 0;
                }
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn setBinary(&self, id: AttrID, data: *const c_void, size: uint32) -> tresult {
        let v = if data.is_null() {
            Vec::new()
        } else {
            // SAFETY: non-null `data` holds `size` bytes (the IAttributeList contract), copied
            // before the call returns.
            unsafe { std::slice::from_raw_parts(data as *const u8, size as usize) }.to_vec()
        };
        self.map.borrow_mut().insert(key(id), Attr::Bin(v));
        kResultOk
    }

    unsafe fn getBinary(&self, id: AttrID, data: *mut *const c_void, size: *mut uint32) -> tresult {
        match self.map.borrow().get(&key(id)) {
            // The pointer stays valid while the list does (the VST3 rule).
            Some(Attr::Bin(b)) => {
                // SAFETY: the plugin's out pointers, valid for the call; `b` stays in the map, so
                // the data lives while the list holds that attribute (the VST3 rule).
                unsafe {
                    *data = b.as_ptr() as *const c_void;
                    *size = b.len() as uint32;
                }
                kResultOk
            }
            _ => kResultFalse,
        }
    }
}

pub(super) type Edits = Arc<Mutex<Vec<(u32, f64)>>>;

/// The controller's calls back: knobs moved in the plugin's own window, passed to its
/// processor at the next block and to the desk.
pub(super) struct Handler {
    pub(super) to_audio: ToAudio,
    pub(super) edits: Edits,
    /// The plugin asked to be stopped and started.
    pub(super) restart: Arc<AtomicBool>,
}

impl Class for Handler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for Handler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
        self.to_audio.set(id, value);
        self.edits.lock_ok().push((id, value));
        kResultOk
    }
    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        // (A changed latency or bus holds from the plugin's next start on.)
        let stops = (RestartFlags_::kReloadComponent
            | RestartFlags_::kIoChanged
            | RestartFlags_::kLatencyChanged) as int32;
        if flags & stops != 0 {
            self.restart.store(true, Ordering::Relaxed);
        }
        kResultOk
    }
}

/// The frame a plugin's view sits in: its size requests, and on Linux the run loop its
/// interface needs (descriptors and timers on the chain's main thread).
pub(super) struct Frame {
    pub(super) resize: Rc<Cell<Option<(u32, u32)>>>,
    pub(super) runloop: Rc<RunLoop>,
    pub(super) owner: u64,
    /// What it registered: (handler, fd) and (handler, timer id), to unregister.
    pub(super) fds: RefCell<Vec<(usize, i32)>>,
    pub(super) timers: RefCell<Vec<(usize, u32)>>,
}

impl Frame {
    /// Removes everything it registered (its view is going).
    pub(super) fn clear(&self) {
        for (_, fd) in self.fds.borrow_mut().drain(..) {
            self.runloop.remove_fd(self.owner, fd);
        }
        for (_, t) in self.timers.borrow_mut().drain(..) {
            self.runloop.remove_timer(t);
        }
    }
}

#[cfg(target_os = "linux")]
impl Class for Frame {
    type Interfaces = (IPlugFrame, vst3::Steinberg::Linux::IRunLoop);
}

#[cfg(not(target_os = "linux"))]
impl Class for Frame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for Frame {
    unsafe fn resizeView(&self, view: *mut IPlugView, size: *mut ViewRect) -> tresult {
        if size.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: `size` is non-null (checked) and the plugin's ViewRect for the call.
        let r = unsafe { *size };
        self.resize.set(Some((
            (r.right - r.left).max(1) as u32,
            (r.bottom - r.top).max(1) as u32,
        )));
        // SAFETY: `view` is the plugin's own view, alive for the call (null skipped); onSize gets
        // the rect it asked for, on the main thread, where views are called.
        if let Some(v) = unsafe { vst3::ComRef::from_raw(view) } {
            unsafe { v.onSize(size) };
        }
        kResultOk
    }
}

#[cfg(target_os = "linux")]
impl vst3::Steinberg::Linux::IRunLoopTrait for Frame {
    unsafe fn registerEventHandler(
        &self,
        handler: *mut vst3::Steinberg::Linux::IEventHandler,
        fd: vst3::Steinberg::Linux::FileDescriptor,
    ) -> tresult {
        // SAFETY: `handler` is the plugin's, alive for the call; the ComPtr keeps a reference of
        // its own, so the callback (run on the main thread by the run loop) never outlives it.
        let Some(h) = (unsafe { vst3::ComRef::from_raw(handler) }).map(|r| r.to_com_ptr()) else {
            return kInvalidArgument;
        };
        let call: Rc<dyn Fn()> = Rc::new(move || unsafe { h.onFDIsSet(fd) });
        self.runloop.add_fd(self.owner, fd, 1, Call::Func(call));
        self.fds.borrow_mut().push((handler as usize, fd));
        kResultOk
    }

    unsafe fn unregisterEventHandler(
        &self,
        handler: *mut vst3::Steinberg::Linux::IEventHandler,
    ) -> tresult {
        let mut fds = self.fds.borrow_mut();
        fds.retain(|(h, fd)| {
            let mine = *h == handler as usize;
            if mine {
                self.runloop.remove_fd(self.owner, *fd);
            }
            !mine
        });
        kResultOk
    }

    unsafe fn registerTimer(
        &self,
        handler: *mut vst3::Steinberg::Linux::ITimerHandler,
        ms: vst3::Steinberg::Linux::TimerInterval,
    ) -> tresult {
        // SAFETY: as in `registerEventHandler`.
        let Some(h) = (unsafe { vst3::ComRef::from_raw(handler) }).map(|r| r.to_com_ptr()) else {
            return kInvalidArgument;
        };
        let call: Rc<dyn Fn()> = Rc::new(move || unsafe { h.onTimer() });
        let id =
            self.runloop
                .add_timer(self.owner, ms.min(u32::MAX as u64) as u32, Call::Func(call));
        self.timers.borrow_mut().push((handler as usize, id));
        kResultOk
    }

    unsafe fn unregisterTimer(
        &self,
        handler: *mut vst3::Steinberg::Linux::ITimerHandler,
    ) -> tresult {
        let mut ts = self.timers.borrow_mut();
        ts.retain(|(h, id)| {
            let mine = *h == handler as usize;
            if mine {
                self.runloop.remove_timer(*id);
            }
            !mine
        });
        kResultOk
    }
}

/// The most a state stream holds: a plugin seeking far out and writing there would
/// otherwise grow it without bound (an allocation failure aborts the host). A state
/// larger than the host protocol's largest frame couldn't be sent on anyway.
const MAX_STREAM_BYTES: usize = 64 << 20;

/// A stream in memory, for saving and loading state.
#[derive(Default)]
pub(super) struct Stream {
    pub(super) data: RefCell<Vec<u8>>,
    pos: Cell<usize>,
}

impl Class for Stream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for Stream {
    unsafe fn read(&self, buffer: *mut c_void, n: int32, read: *mut int32) -> tresult {
        let d = self.data.borrow();
        let pos = self.pos.get().min(d.len());
        let k = (n.max(0) as usize).min(d.len() - pos);
        // (A null buffer: nothing read, nothing written through it.)
        let k = if buffer.is_null() { 0 } else { k };
        if k > 0 {
            // SAFETY: `d[pos..]` has at least `k` bytes and the plugin's (non-null) `buffer`
            // room for `n` >= `k` (the IBStream contract); they cannot overlap (`d` is ours).
            unsafe { std::ptr::copy_nonoverlapping(d[pos..].as_ptr(), buffer as *mut u8, k) };
        }
        self.pos.set(pos + k);
        if !read.is_null() {
            // SAFETY: a non-null (checked) out pointer of the plugin's, valid for the call.
            unsafe { *read = k as int32 };
        }
        kResultOk
    }

    unsafe fn write(&self, buffer: *mut c_void, n: int32, written: *mut int32) -> tresult {
        // (A null buffer: nothing written.)
        let n = if buffer.is_null() {
            0
        } else {
            n.max(0) as usize
        };
        let mut d = self.data.borrow_mut();
        let pos = self.pos.get();
        let Some(end) = pos.checked_add(n).filter(|&e| e <= MAX_STREAM_BYTES) else {
            if !written.is_null() {
                // SAFETY: as in `read`: a non-null out pointer of the plugin's.
                unsafe { *written = 0 };
            }
            return kResultFalse;
        };
        if d.len() < end {
            d.resize(end, 0);
        }
        if n > 0 {
            // SAFETY: `d` was grown to `pos + n` bytes above; the plugin's (non-null) `buffer`
            // holds `n` (the IBStream contract).
            unsafe { std::ptr::copy_nonoverlapping(buffer as *const u8, d[pos..].as_mut_ptr(), n) };
        }
        self.pos.set(end);
        if !written.is_null() {
            // SAFETY: as in `read`: a non-null out pointer of the plugin's.
            unsafe { *written = n as int32 };
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        // (The constants' type differs between platforms.)
        let base = match mode as i64 {
            m if m == IStreamSeekMode_::kIBSeekCur as i64 => self.pos.get() as i64,
            m if m == IStreamSeekMode_::kIBSeekEnd as i64 => self.data.borrow().len() as i64,
            _ => 0,
        };
        // Past the cap (or overflowing): refused, the position left as it was.
        let Some(p) = base
            .checked_add(pos)
            .map(|p| p.max(0) as u64)
            .filter(|&p| p <= MAX_STREAM_BYTES as u64)
        else {
            return kResultFalse;
        };
        let p = p as usize;
        self.pos.set(p);
        if !result.is_null() {
            // SAFETY: as in `read`.
            unsafe { *result = p as int64 };
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        if !pos.is_null() {
            // SAFETY: as in `read`.
            unsafe { *pos = self.pos.get() as int64 };
        }
        kResultOk
    }
}

/// A stream holding `bytes`, at its start: the object and its interface.
pub(super) fn stream_with(bytes: &[u8]) -> (ComWrapper<Stream>, ComPtr<IBStream>) {
    let s = ComWrapper::new(Stream {
        data: RefCell::new(bytes.to_vec()),
        pos: Cell::new(0),
    });
    let p = s.to_com_ptr::<IBStream>().expect("a stream");
    (s, p)
}

/// One parameter's changes in a block (kept for another parameter in a later block).
struct Queue {
    id: Cell<ParamID>,
    points: RefCell<Vec<(i32, f64)>>,
}

impl Class for Queue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for Queue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id.get()
    }
    unsafe fn getPointCount(&self) -> int32 {
        self.points.borrow().len() as int32
    }
    unsafe fn getPoint(&self, index: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
        match self.points.borrow().get(index as usize) {
            Some(&(o, v)) => {
                // SAFETY: the plugin's out pointers, valid for the call (the IParamValueQueue
                // contract).
                unsafe {
                    *offset = o;
                    *value = v;
                }
                kResultOk
            }
            None => kResultFalse,
        }
    }
    unsafe fn addPoint(&self, offset: int32, value: ParamValue, index: *mut int32) -> tresult {
        let mut p = self.points.borrow_mut();
        p.push((offset, value));
        if !index.is_null() {
            // SAFETY: a non-null (checked) out pointer of the plugin's.
            unsafe { *index = p.len() as int32 - 1 };
        }
        kResultOk
    }
}

/// The parameter changes for the next block: the first `used` of `queues`. The queues
/// are kept from block to block, so a change makes no new object on the audio thread
/// once as many parameters have changed in one block before.
#[derive(Default)]
pub(super) struct Changes {
    queues: RefCell<Vec<(ComWrapper<Queue>, ComPtr<IParamValueQueue>)>>,
    used: Cell<usize>,
}

/// A parameter's queue, empty, as a COM object.
fn new_queue(id: ParamID) -> (ComWrapper<Queue>, ComPtr<IParamValueQueue>) {
    let w = ComWrapper::new(Queue {
        id: Cell::new(id),
        points: RefCell::new(Vec::with_capacity(4)),
    });
    let p = w.to_com_ptr::<IParamValueQueue>().expect("a queue");
    (w, p)
}

impl Changes {
    /// With `n` queues made now, as the plugin is set up: changes to up to `n` parameters
    /// in a block make nothing on the audio thread, the first time too.
    pub(super) fn with_queues(n: usize) -> Changes {
        Changes {
            queues: RefCell::new((0..n).map(|_| new_queue(0)).collect()),
            used: Cell::new(0),
        }
    }

    /// None for the next block (the queues kept).
    pub(super) fn clear(&self) {
        for q in self.queues.borrow().iter().take(self.used.get()) {
            q.0.points.borrow_mut().clear();
        }
        self.used.set(0);
    }
}

impl Class for Changes {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for Changes {
    unsafe fn getParameterCount(&self) -> int32 {
        self.used.get() as int32
    }
    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        self.queues
            .borrow()
            .get(index as usize)
            .filter(|_| (index as usize) < self.used.get())
            .map_or(std::ptr::null_mut(), |q| q.1.as_ptr())
    }
    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut int32,
    ) -> *mut IParamValueQueue {
        // SAFETY: the plugin's id pointer, valid for the call.
        let id = unsafe { *id };
        let mut qs = self.queues.borrow_mut();
        let used = self.used.get();
        let i = match qs[..used].iter().position(|q| q.0.id.get() == id) {
            Some(i) => i,
            None => {
                if used < qs.len() {
                    // A queue kept from an earlier block (cleared), for this parameter.
                    qs[used].0.id.set(id);
                } else {
                    // (More than ever before in one block: made here, kept after.)
                    qs.push(new_queue(id));
                }
                self.used.set(used + 1);
                used
            }
        };
        if !index.is_null() {
            // SAFETY: a non-null (checked) out pointer of the plugin's.
            unsafe { *index = i as int32 };
        }
        qs[i].1.as_ptr()
    }
}

/// An empty event list: effects get no notes, but some read the list without asking
/// whether there is one.
pub(super) struct NoEvents;

impl Class for NoEvents {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for NoEvents {
    unsafe fn getEventCount(&self) -> int32 {
        0
    }
    unsafe fn getEvent(&self, _index: int32, _e: *mut Event) -> tresult {
        kResultFalse
    }
    unsafe fn addEvent(&self, _e: *mut Event) -> tresult {
        kResultFalse
    }
}

/// The tempo and time signature a plugin is told (the desk keeps none: tempo-synced
/// effects run at 120 BPM in 4/4 unless set in the plugin).
const TEMPO_BPM: f64 = 120.0;
const TIME_SIG: (int32, int32) = (4, 4);

/// `ProcessContext` state flags (VST3's `StatesAndFlags`): playing, the continuous time,
/// the project time in quarter notes, the tempo and the time signature valid.
const CONTEXT_STATE: u32 = (1 << 1) | (1 << 17) | (1 << 9) | (1 << 10) | (1 << 13);

/// The context of a block at `rate`, before its place in time is set.
pub(super) fn process_context(rate: f64) -> ProcessContext {
    // SAFETY: a plain C struct, all zeros a valid value; the fields used are set below.
    let mut c: ProcessContext = unsafe { std::mem::zeroed() };
    c.state = CONTEXT_STATE as _;
    c.sampleRate = rate;
    c.tempo = TEMPO_BPM;
    c.timeSigNumerator = TIME_SIG.0;
    c.timeSigDenominator = TIME_SIG.1;
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin's word that its latency or buses changed asks for a restart; that its
    /// parameters' values did doesn't.
    #[test]
    fn a_changed_latency_asks_for_a_restart() {
        let h = Handler {
            to_audio: ToAudio::default(),
            edits: Edits::default(),
            restart: Arc::default(),
        };
        let asked = |flags: int32| {
            // SAFETY: our own handler, called with a number.
            assert_eq!(unsafe { h.restartComponent(flags) }, kResultOk);
            h.restart.swap(false, Ordering::Relaxed)
        };
        assert!(!asked(RestartFlags_::kParamValuesChanged as int32));
        assert!(asked(RestartFlags_::kLatencyChanged as int32));
        assert!(asked(RestartFlags_::kIoChanged as int32));
    }

    /// A plugin seeking far past the cap and writing there is refused, not grown to.
    #[test]
    fn the_state_stream_is_capped() {
        let s = Stream::default();
        let mut buf = [7u8; 4];
        let b = buf.as_mut_ptr() as *mut c_void;
        let (mut written, mut at) = (-1i32, -1i64);
        // SAFETY: `buf` holds the 4 bytes asked for; the out pointers are ours.
        unsafe {
            assert_eq!(s.write(b, 4, &mut written), kResultOk);
            assert_eq!(written, 4);
            let set = IStreamSeekMode_::kIBSeekSet as int32;
            assert_eq!(s.seek(1 << 40, set, &mut at), kResultFalse);
            let cur = IStreamSeekMode_::kIBSeekCur as int32;
            assert_eq!(s.seek(i64::MAX, cur, &mut at), kResultFalse);
            assert_eq!(s.pos.get(), 4, "the position kept");
            assert_eq!(s.seek(MAX_STREAM_BYTES as i64 - 2, set, &mut at), kResultOk);
            assert_eq!(s.write(b, 4, &mut written), kResultFalse);
            assert_eq!(written, 0);
        }
        assert_eq!(s.data.borrow().len(), 4, "nothing grown");
    }
}
