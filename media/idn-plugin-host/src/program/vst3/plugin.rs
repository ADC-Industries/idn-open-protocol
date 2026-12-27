//! A VST3 plugin: the main-thread side (component, controller, the plugin's own window)
//! and the audio side (its processor, on the chain's audio thread).

use super::host_objects::{
    Changes, Edits, Frame, Handler, HostApp, NoEvents, process_context, stream_with,
};
use super::{Module, cstr, load, unhex, utf16};
use crate::program::runloop::RunLoop;
use crate::program::window::HostWindow;
use crate::program::{Param, Plugin, Processor, ToAudio, Ui};
use idn_common::sync::LockOk as _;
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vst3::Steinberg::IBStream_::IStreamSeekMode_;
use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{ComPtr, ComWrapper, Interface};

/// The main-thread side: the component and controller, and the plugin's own window.
pub struct Vst3 {
    component: ComPtr<IComponent>,
    processor: ComPtr<IAudioProcessor>,
    controller: Option<ComPtr<IEditController>>,
    /// The controller is an object of its own (initialised and terminated apart).
    separate: bool,
    connection: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    name: String,
    /// The audio side until the chain takes it.
    audio: Option<Vst3Processor>,
    setup: Setup,
    to_audio: ToAudio,
    edits: Edits,
    /// It asked to be stopped and started ([`Handler`]).
    restart: Arc<AtomicBool>,
    view: Option<(ComPtr<IPlugView>, ComWrapper<Frame>)>,
    resize: Rc<Cell<Option<(u32, u32)>>>,
    runloop: Rc<RunLoop>,
    owner: u64,
    _host: ComWrapper<HostApp>,
    _handler: ComWrapper<Handler>,
    // Last: the module outlives its plugin's objects.
    _module: Arc<Module>,
}

/// The audio side, on the chain's audio thread.
pub struct Vst3Processor {
    processor: ComPtr<IAudioProcessor>,
    chans: usize,
    ins: Buses,
    outs: Buses,
    changes: ComWrapper<Changes>,
    changes_ptr: ComPtr<IParameterChanges>,
    from_main: ToAudio,
    pending: Vec<(u32, f64)>,
    /// The block's place and the rate, handed to the plugin each block (many read it
    /// without asking whether there is one: tempo-synced delays, meters).
    context: ProcessContext,
    /// No events (notes): an empty list rather than none, for the same plugins.
    _events: ComWrapper<NoEvents>,
    events_ptr: ComPtr<IEventList>,
    _module: Arc<Module>,
}

/// The buffers of a plugin's audio buses in one direction, the main bus first, and what is
/// handed over of them: made once (the buffers never grow), so nothing is allocated per
/// block on the audio thread.
struct Buses {
    bufs: Vec<Vec<Vec<f32>>>,
    /// The channels' pointers by bus, which `raw` points at.
    _ptrs: Vec<Vec<*mut f32>>,
    raw: Vec<AudioBusBuffers>,
}

impl Buses {
    fn new(sizes: &[usize], block: usize) -> Buses {
        let mut bufs = crate::program::port_buffers(sizes, block);
        let mut ptrs: Vec<Vec<*mut f32>> = bufs
            .iter_mut()
            .map(|bus| bus.iter_mut().map(|b| b.as_mut_ptr()).collect())
            .collect();
        let raw = ptrs
            .iter_mut()
            .map(|p| AudioBusBuffers {
                numChannels: p.len() as int32,
                silenceFlags: 0,
                __field0: AudioBusBuffers__type0 {
                    channelBuffers32: p.as_mut_ptr(),
                },
            })
            .collect();
        Buses {
            bufs,
            _ptrs: ptrs,
            raw,
        }
    }

    /// The buses as handed over for a block: how many, and the first (null: none).
    fn hand_over(&mut self) -> (int32, *mut AudioBusBuffers) {
        for b in &mut self.raw {
            b.silenceFlags = 0;
        }
        match self.raw.len() {
            0 => (0, std::ptr::null_mut()),
            n => (n as int32, self.raw.as_mut_ptr()),
        }
    }
}

// SAFETY: used by one thread at a time (made on the main thread, then only on the chain's
// audio thread); VST3 processors are called on an audio thread of the host's choosing.
unsafe impl Send for Vst3Processor {}

pub fn open(
    path: &str,
    id: &str,
    channels: usize,
    rate: f64,
    block: usize,
    ui: Ui,
) -> Result<Box<dyn Plugin>, String> {
    let module = load(path)?;
    let cid = unhex(id).ok_or("a VST3 class id is 32 hex digits")?;
    let host = ComWrapper::new(HostApp);
    let host_ptr = host.to_com_ptr::<FUnknown>().ok_or("host")?;
    let f = module.factory.as_ref().expect("loaded");
    let name = {
        let mut name = String::new();
        // SAFETY: the live factory (`module` holds it); a zeroed PClassInfo is plain C data for it
        // to fill.
        for i in 0..unsafe { f.countClasses() } {
            let mut ci: PClassInfo = unsafe { std::mem::zeroed() };
            if unsafe { f.getClassInfo(i, &mut ci) } == kResultOk && ci.cid == cid {
                name = cstr(&ci.name);
            }
        }
        name
    };
    let mut obj: *mut c_void = std::ptr::null_mut();
    // SAFETY: a class id and an IID of 16 bytes each, alive for the call; `obj` receives a counted
    // reference.
    if unsafe {
        f.createInstance(
            cid.as_ptr(),
            IComponent::IID.as_ptr() as *const c_char,
            &mut obj,
        )
    } != kResultOk
    {
        return Err("it couldn't be created".into());
    }
    // SAFETY: createInstance succeeded, so `obj` is a counted IComponent reference (or null);
    // `host_ptr`'s object lives in the Vst3 (`_host`) as long as the plugin does.
    let component = unsafe { ComPtr::from_raw(obj as *mut IComponent) }.ok_or("no component")?;
    if unsafe { component.initialize(host_ptr.as_ptr()) } != kResultOk {
        return Err("it didn't initialise".into());
    }
    // From here an error tears down what was made, in VST3's order, before the module can
    // go (its objects kept each other alive, then ran code unloaded).
    let mut guard = Teardown {
        component: component.clone(),
        controller: None,
        connection: None,
        handler: None,
        active: None,
        armed: true,
    };
    let processor = component
        .cast::<IAudioProcessor>()
        .ok_or("no audio processor")?;
    // The controller: the same object, or another class to create and connect.
    let (controller, separate) = match component.cast::<IEditController>() {
        Some(c) => (Some(c), false),
        None => {
            let mut ccid: TUID = [0; 16];
            let mut obj: *mut c_void = std::ptr::null_mut();
            // SAFETY: a TUID for the component to fill, then the class created as the component
            // was.
            let made = unsafe { component.getControllerClassId(&mut ccid) } == kResultOk
                && unsafe {
                    f.createInstance(
                        ccid.as_ptr(),
                        IEditController::IID.as_ptr() as *const c_char,
                        &mut obj,
                    )
                } == kResultOk;
            // SAFETY: `obj` is a counted IEditController reference when `made`; initialised with
            // the same host object.
            match made
                .then(|| unsafe { ComPtr::from_raw(obj as *mut IEditController) })
                .flatten()
            {
                Some(c) if unsafe { c.initialize(host_ptr.as_ptr()) } == kResultOk => {
                    (Some(c), true)
                }
                _ => (None, false),
            }
        }
    };
    let connection = if separate {
        match (
            component.cast::<IConnectionPoint>(),
            controller
                .as_ref()
                .and_then(|c| c.cast::<IConnectionPoint>()),
        ) {
            (Some(a), Some(b)) => {
                // SAFETY: both connection points are the plugin's, kept in `connection` until
                // disconnected in the Vst3's drop.
                unsafe {
                    a.connect(b.as_ptr());
                    b.connect(a.as_ptr());
                }
                Some((a, b))
            }
            _ => None,
        }
    } else {
        None
    };
    guard.controller = controller.as_ref().map(|c| (c.clone(), separate));
    guard.connection = connection.clone();
    let (to_audio, edits): (ToAudio, Edits) = (ToAudio::default(), Arc::default());
    let restart = Arc::new(AtomicBool::new(false));
    let handler = ComWrapper::new(Handler {
        to_audio: to_audio.clone(),
        edits: edits.clone(),
        restart: restart.clone(),
    });
    if let Some(c) = &controller {
        // The controller learns the component's state, and gets the handler.
        let (_s, sp) = stream_with(&[]);
        // SAFETY: the stream (`_s` and `sp`) is ours and outlives these calls; component and
        // controller are initialised, on the main thread.
        if unsafe { component.getState(sp.as_ptr()) } == kResultOk {
            unsafe {
                sp.seek(
                    0,
                    IStreamSeekMode_::kIBSeekSet as int32,
                    std::ptr::null_mut(),
                )
            };
            unsafe { c.setComponentState(sp.as_ptr()) };
        }
        if let Some(h) = handler.to_com_ptr::<IComponentHandler>() {
            // SAFETY: `h` points at the handler kept in the Vst3 (`_handler`) until it is unset in
            // its drop.
            unsafe { c.setComponentHandler(h.as_ptr()) };
            guard.handler = Some(h);
        }
    }
    let setup = Setup {
        channels,
        rate,
        block,
    };
    let buses = start(&component, &processor, setup, &restart)?;
    guard.active = Some(processor.clone());
    let audio = audio_side(&processor, buses, setup, &to_audio, &module)?;
    // Made whole: the Vst3's own drop tears it down from here.
    guard.armed = false;
    Ok(Box::new(Vst3 {
        component,
        processor,
        controller,
        separate,
        connection,
        name,
        audio: Some(audio),
        setup,
        to_audio,
        edits,
        restart,
        view: None,
        resize: Rc::default(),
        runloop: ui.runloop,
        owner: ui.owner,
        _host: host,
        _handler: handler,
        _module: module,
    }))
}

/// What a plugin is started with.
#[derive(Clone, Copy)]
struct Setup {
    channels: usize,
    rate: f64,
    block: usize,
}

/// A plugin not active made so, with its buses as they are now: each one's channels, the main
/// bus first, in and out. A restart it asks for meanwhile (`asked`) is met by this start:
/// its latency is read after it. (Kept, a plugin that asks each time it is started was
/// stopped and started every second for ever.)
fn start(
    component: &ComPtr<IComponent>,
    processor: &ComPtr<IAudioProcessor>,
    setup: Setup,
    asked: &AtomicBool,
) -> Result<(Vec<usize>, Vec<usize>), String> {
    let Setup {
        channels,
        rate,
        block,
    } = setup;
    // Every audio bus, the main ones first and active; the others (a sidechain) stay
    // inactive and silent, but are named to the plugin here and handed over at each block:
    // given only its main bus, a plugin may refuse the layout, or read one that isn't there.
    let count = |dir: BusDirection| -> int32 {
        // SAFETY: the initialised component, on the main thread.
        unsafe { component.getBusCount(MediaTypes_::kAudio as MediaType, dir) }.max(0)
    };
    let channels_of = |dir: BusDirection, i: int32| -> usize {
        // SAFETY: as above; a zeroed BusInfo is plain C data for it to fill.
        let mut bi: BusInfo = unsafe { std::mem::zeroed() };
        unsafe { component.getBusInfo(MediaTypes_::kAudio as MediaType, dir, i, &mut bi) };
        bi.channelCount.max(0) as usize
    };
    // The main bus: stereo where the chain is, else mono; the others as they are.
    let want = if channels >= 2 {
        SpeakerArr::kStereo
    } else {
        SpeakerArr::kMono
    };
    let arrangements = |dir: BusDirection| -> Vec<SpeakerArrangement> {
        (0..count(dir))
            .map(|i| {
                if i == 0 {
                    return want;
                }
                let mut a: SpeakerArrangement = 0;
                // SAFETY: the live processor, on the main thread; `a` is a local.
                if unsafe { processor.getBusArrangement(dir, i, &mut a) } == kResultOk {
                    return a;
                }
                match channels_of(dir, i) {
                    0 => 0,
                    1 => SpeakerArr::kMono,
                    _ => SpeakerArr::kStereo,
                }
            })
            .collect()
    };
    let (dir_in, dir_out) = (
        BusDirections_::kInput as BusDirection,
        BusDirections_::kOutput as BusDirection,
    );
    for dir in [dir_in, dir_out] {
        if count(dir) > 0 {
            // SAFETY: the initialised component, on the main thread.
            unsafe { component.activateBus(MediaTypes_::kAudio as MediaType, dir, 0, 1) };
        }
    }
    let (mut a_in, mut a_out) = (arrangements(dir_in), arrangements(dir_out));
    // SAFETY: as many speaker arrangements in each list as its count says.
    let taken = unsafe {
        processor.setBusArrangements(
            a_in.as_mut_ptr(),
            a_in.len() as int32,
            a_out.as_mut_ptr(),
            a_out.len() as int32,
        )
    } == kResultOk;
    let sizes = |dir: BusDirection| -> Vec<usize> {
        (0..count(dir))
            .map(|i| match channels_of(dir, i) {
                n if n > 0 && i == 0 && taken => channels.clamp(1, 2),
                n => n,
            })
            .collect()
    };
    let (ins, outs) = (sizes(dir_in), sizes(dir_out));
    if outs.first().is_none_or(|&n| n == 0) {
        return Err("it has no audio output".into());
    }
    let mut setup = ProcessSetup {
        processMode: ProcessModes_::kRealtime as int32,
        symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
        maxSamplesPerBlock: block as int32,
        sampleRate: rate,
    };
    // SAFETY: a ProcessSetup on the stack.
    if unsafe { processor.setupProcessing(&mut setup) } != kResultOk {
        return Err("it refused the processing setup".into());
    }
    // SAFETY: set up above; activated in VST3's order (setActive, then setProcessing).
    unsafe {
        component.setActive(1);
        processor.setProcessing(1);
    }
    asked.store(false, Ordering::Relaxed);
    Ok((ins, outs))
}

/// The audio side of a plugin started with buses of `ins` and `outs` channels.
fn audio_side(
    processor: &ComPtr<IAudioProcessor>,
    (ins, outs): (Vec<usize>, Vec<usize>),
    setup: Setup,
    to_audio: &ToAudio,
    module: &Arc<Module>,
) -> Result<Vst3Processor, String> {
    let Setup {
        channels,
        rate,
        block,
    } = setup;
    // (Room for 16 parameters changed in one block made here, not on the audio thread.)
    let changes = ComWrapper::new(Changes::with_queues(16));
    let changes_ptr = changes.to_com_ptr::<IParameterChanges>().ok_or("changes")?;
    let events = ComWrapper::new(NoEvents);
    let events_ptr = events.to_com_ptr::<IEventList>().ok_or("events")?;
    Ok(Vst3Processor {
        processor: processor.clone(),
        chans: channels,
        ins: Buses::new(&ins, block),
        outs: Buses::new(&outs, block),
        changes,
        changes_ptr,
        from_main: to_audio.clone(),
        // (Room made here: the audio thread's first change made it there.)
        pending: Vec::with_capacity(16),
        context: process_context(rate),
        _events: events,
        events_ptr,
        _module: module.clone(),
    })
}

/// What a VST3 plugin being opened has made so far, torn down if the opening fails.
struct Teardown {
    component: ComPtr<IComponent>,
    controller: Option<(ComPtr<IEditController>, bool)>,
    connection: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    handler: Option<ComPtr<IComponentHandler>>,
    active: Option<ComPtr<IAudioProcessor>>,
    armed: bool,
}

impl Drop for Teardown {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // SAFETY: the plugin's objects, held here; torn down in VST3's order (as the
        // Vst3's own drop) on the main thread, before the module they come from is let go.
        unsafe {
            if let Some(p) = self.active.take() {
                p.setProcessing(0);
                self.component.setActive(0);
            }
            if let Some((a, b)) = self.connection.take() {
                a.disconnect(b.as_ptr());
                b.disconnect(a.as_ptr());
            }
            if let Some((c, separate)) = self.controller.take() {
                c.setComponentHandler(std::ptr::null_mut());
                if separate {
                    c.terminate();
                }
            }
            self.handler.take();
            self.component.terminate();
        }
    }
}

impl Drop for Vst3 {
    fn drop(&mut self) {
        self.close_editor();
        // The audio side is gone (or never handed over) before processing stops.
        drop(self.audio.take());
        // SAFETY: the plugin's objects, still held here; its audio side is gone first (above, or by
        // the chain's audio thread, which main.rs waits for before dropping a plugin); torn down in
        // VST3's order on the main thread.
        unsafe {
            self.processor.setProcessing(0);
            self.component.setActive(0);
            if let Some((a, b)) = self.connection.take() {
                a.disconnect(b.as_ptr());
                b.disconnect(a.as_ptr());
            }
            if let Some(c) = &self.controller {
                c.setComponentHandler(std::ptr::null_mut());
                if self.separate {
                    c.terminate();
                }
            }
            self.component.terminate();
        }
    }
}

impl Plugin for Vst3 {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn latency(&mut self) -> u32 {
        // SAFETY: the live processor, on the main thread, where VST3 asks for the latency.
        unsafe { self.processor.getLatencySamples() }
    }

    fn tail(&mut self) -> Option<u32> {
        // SAFETY: as the latency.
        let samples = unsafe { self.processor.getTailSamples() };
        // (0 is VST3's "no tail", which is also what a plugin that never thought of it
        // says.)
        (samples > 0).then_some(samples)
    }

    fn params(&mut self) -> Vec<Param> {
        let Some(c) = &self.controller else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // SAFETY: the live controller, on the main thread; a zeroed ParameterInfo is plain C data
        // to fill, `text` the String128 getParamStringByValue fills.
        for i in 0..unsafe { c.getParameterCount() } {
            let mut pi: ParameterInfo = unsafe { std::mem::zeroed() };
            if unsafe { c.getParameterInfo(i, &mut pi) } != kResultOk {
                continue;
            }
            let value = unsafe { c.getParamNormalized(pi.id) };
            let mut text: String128 = [0; 128];
            unsafe { c.getParamStringByValue(pi.id, value, &mut text) };
            let units = utf16(&pi.units);
            let mut t = utf16(&text);
            if !units.is_empty() {
                t = format!("{t} {units}");
            }
            out.push(Param {
                id: pi.id,
                name: utf16(&pi.title),
                min: 0.0,
                max: 1.0,
                default: pi.defaultNormalizedValue,
                value,
                text: t,
            });
        }
        out
    }

    fn set_param(&mut self, id: u32, value: f64) {
        let v = value.clamp(0.0, 1.0);
        if let Some(c) = &self.controller {
            // SAFETY: the live controller, on the main thread.
            unsafe { c.setParamNormalized(id, v) };
        }
        self.to_audio.set(id, v);
    }

    fn save(&mut self) -> Result<Vec<u8>, String> {
        // The component's state, with its length, then the controller's; either empty
        // when it keeps none (not implemented).
        let refused = |r: tresult| format!("it couldn't save its settings (result {r})");
        let mut out = Vec::new();
        let (s, sp) = stream_with(&[]);
        // SAFETY: our stream, alive past the call; the plugin's live objects, on the main thread.
        let comp = match unsafe { self.component.getState(sp.as_ptr()) } {
            r if r == kResultOk => s.data.borrow().clone(),
            r if r == kNotImplemented => Vec::new(),
            r => return Err(refused(r)),
        };
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&comp);
        if let Some(c) = &self.controller {
            let (s, sp) = stream_with(&[]);
            // SAFETY: as above.
            match unsafe { c.getState(sp.as_ptr()) } {
                r if r == kResultOk => out.extend_from_slice(&s.data.borrow()),
                // (Some that keep none say so with a plain "no".)
                r if r == kNotImplemented || r == kResultFalse => {}
                r => return Err(refused(r)),
            }
        }
        Ok(out)
    }

    fn load(&mut self, state: &[u8]) -> Result<(), String> {
        let n = state
            .get(..4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
            .ok_or("short state")?;
        let comp = state.get(4..4 + n).ok_or("short state")?;
        let ctrl = &state[4 + n..];
        // No component state (a plugin that keeps none): nothing to give it. One it gives
        // back as not implemented is taken as loaded, as VST3 has plugins without state
        // answer (the chain failed at every start).
        if !comp.is_empty() {
            let (_s, sp) = stream_with(comp);
            // SAFETY: our streams, alive past each call; the plugin's live objects, on the
            // main thread.
            let r = unsafe { self.component.setState(sp.as_ptr()) };
            if r != kResultOk && r != kNotImplemented {
                return Err("it refused its state".into());
            }
        }
        if let Some(c) = &self.controller {
            if !comp.is_empty() {
                let (_s, sp) = stream_with(comp);
                // SAFETY: as above.
                unsafe { c.setComponentState(sp.as_ptr()) };
            }
            if !ctrl.is_empty() {
                let (_s, sp) = stream_with(ctrl);
                unsafe { c.setState(sp.as_ptr()) };
            }
        }
        Ok(())
    }

    fn processor(&mut self) -> Box<dyn Processor> {
        Box::new(self.audio.take().expect("the audio side is taken once"))
    }

    fn edits(&mut self) -> Vec<(u32, f64)> {
        std::mem::take(&mut *self.edits.lock_ok())
    }

    fn take_restart(&mut self) -> bool {
        self.restart.swap(false, Ordering::Relaxed)
    }

    fn restart(&mut self) -> Result<Box<dyn Processor>, String> {
        drop(self.audio.take());
        // SAFETY: the plugin's live objects, on the main thread; its audio side is gone
        // (above, or dropped by the chain's audio thread before this is called).
        unsafe {
            self.processor.setProcessing(0);
            self.component.setActive(0);
        }
        let buses = start(&self.component, &self.processor, self.setup, &self.restart)?;
        let audio = audio_side(
            &self.processor,
            buses,
            self.setup,
            &self.to_audio,
            &self._module,
        )?;
        Ok(Box::new(audio))
    }

    fn has_editor(&mut self) -> bool {
        // Whether it makes a view is known only by asking it for one.
        self.controller.is_some()
    }

    fn open_editor(&mut self, win: &HostWindow) -> Result<(u32, u32), String> {
        let c = self
            .controller
            .as_ref()
            .ok_or("this plugin has no window of its own")?;
        // SAFETY: createView hands over a counted reference (or null), which the ComPtr now owns.
        let view = unsafe { ComPtr::from_raw(c.createView(ViewType::kEditor)) }
            .ok_or("this plugin has no window of its own")?;
        let platform = if cfg!(windows) {
            kPlatformTypeHWND
        } else {
            kPlatformTypeX11EmbedWindowID
        };
        // SAFETY: the live view, on the main thread.
        if unsafe { view.isPlatformTypeSupported(platform) } != kResultOk {
            return Err(format!(
                "this plugin can't show its window in a {} window",
                crate::program::window::PLATFORM
            ));
        }
        let frame = ComWrapper::new(Frame {
            resize: self.resize.clone(),
            runloop: self.runloop.clone(),
            owner: self.owner,
            fds: RefCell::default(),
            timers: RefCell::default(),
        });
        let fp = frame.to_com_ptr::<IPlugFrame>().ok_or("frame")?;
        // SAFETY: the frame stays with the view (`self.view`) until setFrame(null) in close_editor;
        // `win` is our window, which outlives the editor (the chain closes the editor before
        // dropping the window).
        unsafe { view.setFrame(fp.as_ptr()) };
        if unsafe { view.attached(win.handle() as usize as *mut c_void, platform) } != kResultOk {
            unsafe { view.setFrame(std::ptr::null_mut()) };
            frame.clear();
            return Err("it didn't attach its window".into());
        }
        // SAFETY: a zeroed ViewRect is plain data for the attached view to fill.
        let mut r: ViewRect = unsafe { std::mem::zeroed() };
        let size = if unsafe { view.getSize(&mut r) } == kResultOk {
            (
                (r.right - r.left).max(1) as u32,
                (r.bottom - r.top).max(1) as u32,
            )
        } else {
            (640, 480)
        };
        self.view = Some((view, frame));
        Ok(size)
    }

    fn close_editor(&mut self) {
        if let Some((view, frame)) = self.view.take() {
            // SAFETY: the view held in `self.view`, removed then unframed in VST3's order; its
            // frame lives until after.
            unsafe {
                view.removed();
                view.setFrame(std::ptr::null_mut());
            }
            frame.clear();
        }
    }

    fn take_resize(&mut self) -> Option<(u32, u32)> {
        self.resize.take()
    }
}

impl Processor for Vst3Processor {
    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let frames = frames.min(self.outs.bufs[0].first().map_or(0, Vec::len));
        if let Some(main) = self.ins.bufs.first_mut() {
            crate::program::copy_in(io, self.chans, main, frames);
        }
        crate::program::silence_others(&mut self.ins.bufs, frames);
        // Changes from the desk and from the plugin's window; never waits for them.
        self.from_main.take_into(&mut self.pending);
        {
            self.changes.clear();
            for (id, v) in self.pending.drain(..) {
                let mut idx = 0;
                // SAFETY: `changes_ptr` is our Changes, alive in `self`; `id` and `idx` are locals;
                // the queue it returns stays in Changes until the next block.
                let q = unsafe { self.changes_ptr.addParameterData(&id, &mut idx) };
                if let Some(q) = unsafe { vst3::ComRef::from_raw(q) } {
                    unsafe { q.addPoint(0, v, &mut idx) };
                }
            }
        }
        let (num_inputs, inputs) = self.ins.hand_over();
        let (num_outputs, outputs) = self.outs.hand_over();
        let mut data = ProcessData {
            processMode: ProcessModes_::kRealtime as int32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
            numSamples: frames as int32,
            numInputs: num_inputs,
            numOutputs: num_outputs,
            inputs,
            outputs,
            inputParameterChanges: self.changes_ptr.as_ptr(),
            outputParameterChanges: std::ptr::null_mut(),
            inputEvents: self.events_ptr.as_ptr(),
            outputEvents: std::ptr::null_mut(),
            processContext: &mut self.context,
        };
        // SAFETY: `data` and what it points at live through the call: `ins` and `outs` hold
        // each bus's pointers into its buffers, each `block` long, and `frames` <= block
        // (above); the context and the event list are in `self`; this is the chain's audio
        // thread, the only one that calls process.
        let r = unsafe { self.processor.process(&mut data) };
        self.advance(frames);
        if r != kResultOk {
            return; // passed on unchanged
        }
        crate::program::copy_out(&self.outs.bufs[0], io, self.chans, frames);
    }
}

impl Vst3Processor {
    /// The context's time moved on by a block of `frames`.
    fn advance(&mut self, frames: usize) {
        let c = &mut self.context;
        c.projectTimeSamples += frames as i64;
        c.continousTimeSamples = c.projectTimeSamples;
        c.projectTimeMusic = c.projectTimeSamples as f64 / c.sampleRate.max(1.0) * c.tempo / 60.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every bus is handed over with its own channels (a stereo main and a mono
    /// sidechain), the main one filled, the other silent at each block.
    #[test]
    fn every_bus_is_handed_over() {
        let mut ins = Buses::new(&[2, 1], 8);
        crate::program::copy_in(&[vec![1.0; 8], vec![2.0; 8]], 2, &mut ins.bufs[0], 8);
        ins.bufs[1][0].fill(9.0);
        crate::program::silence_others(&mut ins.bufs, 8);
        let (n, first) = ins.hand_over();
        assert_eq!(n, 2);
        // SAFETY: `n` buses from `first`, each with `numChannels` pointers to 8 samples,
        // all alive in `ins`.
        let heard: Vec<Vec<f32>> = unsafe { std::slice::from_raw_parts(first, n as usize) }
            .iter()
            .map(|b| {
                (0..b.numChannels as usize)
                    .map(|c| unsafe { **b.__field0.channelBuffers32.add(c) })
                    .collect()
            })
            .collect();
        assert_eq!(heard, [vec![1.0, 2.0], vec![0.0]]);
        // None at all (an instrument has no input).
        let (n, first) = Buses::new(&[], 8).hand_over();
        assert!(n == 0 && first.is_null());
    }
}
