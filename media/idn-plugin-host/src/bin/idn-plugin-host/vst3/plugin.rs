//! A VST3 plugin: the main-thread side (component, controller, the plugin's own window)
//! and the audio side (its processor, on the chain's audio thread).

use super::host_objects::{
    Changes, Edits, Frame, Handler, HostApp, NoEvents, process_context, stream_with,
};
use super::{Module, cstr, load, unhex, utf16};
use crate::runloop::RunLoop;
use crate::window::HostWindow;
use crate::{Param, Plugin, Processor, ToAudio, Ui};
use idn_common::sync::LockOk as _;
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void};
use std::rc::Rc;
use std::sync::Arc;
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
    to_audio: ToAudio,
    edits: Edits,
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
    ins: usize,
    outs: usize,
    chans: usize,
    inbuf: Vec<Vec<f32>>,
    outbuf: Vec<Vec<f32>>,
    /// The buffers' pointers, made once (the buffers never grow): no allocation per
    /// block on the audio thread.
    in_ptrs: Vec<*mut f32>,
    out_ptrs: Vec<*mut f32>,
    changes: ComWrapper<Changes>,
    changes_ptr: ComPtr<IParameterChanges>,
    from_main: ToAudio,
    pending: Vec<(u32, f64)>,
    /// The block's place and the rate, handed to the plugin each block (many read it
    /// without asking whether there is one: tempo-synced delays, meters; code review).
    context: ProcessContext,
    /// No events (notes): an empty list rather than none, for the same plugins.
    _events: ComWrapper<NoEvents>,
    events_ptr: ComPtr<IEventList>,
    _module: Arc<Module>,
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
    // go (its objects kept each other alive, then ran code unloaded; bug round E, E2-6).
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
    let handler = ComWrapper::new(Handler {
        to_audio: to_audio.clone(),
        edits: edits.clone(),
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
    // The main buses: stereo where the chain is, else mono.
    let main = |dir: BusDirection| -> usize {
        // SAFETY: the initialised component, on the main thread; a zeroed BusInfo is plain C data
        // for it to fill.
        if unsafe { component.getBusCount(MediaTypes_::kAudio as MediaType, dir) } == 0 {
            return 0;
        }
        let mut bi: BusInfo = unsafe { std::mem::zeroed() };
        unsafe { component.getBusInfo(MediaTypes_::kAudio as MediaType, dir, 0, &mut bi) };
        unsafe { component.activateBus(MediaTypes_::kAudio as MediaType, dir, 0, 1) };
        bi.channelCount.max(0) as usize
    };
    let (mut ins, mut outs) = (
        main(BusDirections_::kInput as BusDirection),
        main(BusDirections_::kOutput as BusDirection),
    );
    let want = if channels >= 2 {
        SpeakerArr::kStereo
    } else {
        SpeakerArr::kMono
    };
    let (mut a_in, mut a_out) = (want, want);
    // SAFETY: two speaker arrangements on the stack, their counts (0 or 1) matching.
    if unsafe {
        processor.setBusArrangements(
            &mut a_in,
            (ins > 0) as int32,
            &mut a_out,
            (outs > 0) as int32,
        )
    } == kResultOk
    {
        let n = if channels >= 2 { 2 } else { 1 };
        if ins > 0 {
            ins = n;
        }
        if outs > 0 {
            outs = n;
        }
    }
    if outs == 0 {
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
    guard.active = Some(processor.clone());
    // (Room for 16 parameters changed in one block made here, not on the audio thread.)
    let changes = ComWrapper::new(Changes::with_queues(16));
    let changes_ptr = changes.to_com_ptr::<IParameterChanges>().ok_or("changes")?;
    let events = ComWrapper::new(NoEvents);
    let events_ptr = events.to_com_ptr::<IEventList>().ok_or("events")?;
    let mut inbuf = vec![vec![0.0; block]; ins.max(1)];
    let mut outbuf = vec![vec![0.0; block]; outs];
    let audio = Vst3Processor {
        processor: processor.clone(),
        ins,
        outs,
        chans: channels,
        in_ptrs: inbuf.iter_mut().map(|b| b.as_mut_ptr()).collect(),
        out_ptrs: outbuf.iter_mut().map(|b| b.as_mut_ptr()).collect(),
        inbuf,
        outbuf,
        changes,
        changes_ptr,
        from_main: to_audio.clone(),
        // (Room made here: the audio thread's first change made it there.)
        pending: Vec::with_capacity(16),
        context: process_context(rate),
        _events: events,
        events_ptr,
        _module: module.clone(),
    };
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
        to_audio,
        edits,
        view: None,
        resize: Rc::default(),
        runloop: ui.runloop,
        owner: ui.owner,
        _host: host,
        _handler: handler,
        _module: module,
    }))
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

    fn save(&mut self) -> Vec<u8> {
        // The component's state, with its length, then the controller's; either empty
        // when it keeps none (not what it may have half written; code review).
        let mut out = Vec::new();
        let (s, sp) = stream_with(&[]);
        // SAFETY: our stream, alive past the call; the plugin's live objects, on the main thread.
        let comp = if unsafe { self.component.getState(sp.as_ptr()) } == kResultOk {
            s.data.borrow().clone()
        } else {
            Vec::new()
        };
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&comp);
        if let Some(c) = &self.controller {
            let (s, sp) = stream_with(&[]);
            // SAFETY: as above.
            if unsafe { c.getState(sp.as_ptr()) } == kResultOk {
                out.extend_from_slice(&s.data.borrow());
            }
        }
        out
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
        // answer (code review: the chain failed at every start).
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
                crate::window::PLATFORM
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
        let frames = frames.min(self.outbuf.first().map_or(0, Vec::len));
        crate::copy_in(io, self.chans, &mut self.inbuf, frames);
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
        let mut input = AudioBusBuffers {
            numChannels: self.ins as int32,
            silenceFlags: 0,
            __field0: AudioBusBuffers__type0 {
                channelBuffers32: self.in_ptrs.as_mut_ptr(),
            },
        };
        let mut output = AudioBusBuffers {
            numChannels: self.outs as int32,
            silenceFlags: 0,
            __field0: AudioBusBuffers__type0 {
                channelBuffers32: self.out_ptrs.as_mut_ptr(),
            },
        };
        let mut data = ProcessData {
            processMode: ProcessModes_::kRealtime as int32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
            numSamples: frames as int32,
            numInputs: (self.ins > 0) as int32,
            numOutputs: 1,
            inputs: if self.ins > 0 {
                &mut input
            } else {
                std::ptr::null_mut()
            },
            outputs: &mut output,
            inputParameterChanges: self.changes_ptr.as_ptr(),
            outputParameterChanges: std::ptr::null_mut(),
            inputEvents: self.events_ptr.as_ptr(),
            outputEvents: std::ptr::null_mut(),
            processContext: &mut self.context,
        };
        // SAFETY: `data` and what it points at live through the call: `in_ptrs`/`out_ptrs` hold
        // `ins`/`outs` pointers into `inbuf`/`outbuf`, each `block` long, and `frames` <= block
        // (above); the context and the event list are in `self`; this is the chain's audio
        // thread, the only one that calls process.
        let r = unsafe { self.processor.process(&mut data) };
        self.advance(frames);
        if r != kResultOk {
            return; // passed on unchanged
        }
        crate::copy_out(&self.outbuf, io, self.chans, frames);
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
