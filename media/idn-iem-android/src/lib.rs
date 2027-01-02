//! IDN in-ear monitoring on Android (spec/extensions/idn-iem.md §I.8): the phone mixing
//! library ([`idn_iem::receiver`]) and talkback through IDN Voice
//! ([`idn_iem::talkback`]) behind a Kotlin API (`org.idn.iem.IdnIem`,
//! `org.idn.iem.IdnIemTalkback`), with the sound played and the microphone taken by
//! AAudio in its low-latency mode ([`sound`]). Built as `libidn_iem_android.so` into an
//! AAR by `scripts/build-android.sh`; the C ABI (`idn_iem.h`) stays the way for iOS.
//!
//! The Kotlin objects hold a [`Phone`] or a [`Talk`] as a `long` (a pointer made by its
//! `connect` and freed by its `close`); events are read by a Kotlin thread
//! ([`Phone::next_event`], [`Talk::next_event`]), so no native thread calls into the JVM.

pub mod sound;

use idn_iem::receiver::{Config, Error, Event, Receiver, Trust};
use idn_iem::talkback::{Talkback, TalkbackConfig, TalkbackEvent};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// This library's version (the workspace's).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Talkback events kept for the app to read: the oldest go when it doesn't.
const TALK_EVENTS_KEPT: usize = 256;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A musician's mix on this phone: the receiver, and the sound output while playing.
pub struct Phone {
    rx: Arc<Receiver>,
    out: Mutex<Option<sound::Output>>,
}

impl Phone {
    /// Connects (blocking up to the configuration's `connect_timeout_ms`): `config_json`
    /// as the C ABI's (`{"desk", "token", "mix", "transport", "ca_sha256", "buffer_ms",
    /// …}`, [`Config::from_json`]), `ca_der` a certificate to pin (the desk's or the site
    /// CA's, DER).
    pub fn connect(config_json: &str, ca_der: Option<Vec<u8>>) -> Result<Phone, Error> {
        let v: Value =
            serde_json::from_str(config_json).map_err(|e| Error::Config(format!("config: {e}")))?;
        let mut cfg = Config::from_json(&v)?;
        if let Some(der) = ca_der.filter(|d| !d.is_empty()) {
            cfg.trust = Some(Trust::Certificate(der));
        }
        Ok(Phone {
            rx: Arc::new(Receiver::connect(cfg)?),
            out: Mutex::new(None),
        })
    }

    pub fn receiver(&self) -> &Receiver {
        &self.rx
    }

    /// Plays the mix on the device's output (AAudio, low latency) until
    /// [`stop_playing`](Self::stop_playing). Already playing: nothing more.
    pub fn play(&self) -> Result<(), Error> {
        let mut out = lock(&self.out);
        if out.is_none() {
            *out = Some(sound::Output::start(self.rx.clone()).map_err(Error::Output)?);
        }
        Ok(())
    }

    pub fn stop_playing(&self) {
        // (Taken under the lock, dropped after it, at the end: dropping waits for its
        // thread.)
        let out = lock(&self.out).take();
        if out.is_some() {
            // (Off Android the output is a stand-in with nothing to wait for.)
            #[allow(clippy::drop_non_drop)]
            drop(out);
            // (An output that was lost: not asked for any more, so no fault now.)
            self.rx.set_output_error(None);
        }
    }

    /// The mix is played on the device's output: from [`play`](Self::play) to
    /// [`stop_playing`](Self::stop_playing), while a lost output is being opened again too
    /// (the status' `error` says why it can't be).
    pub fn playing(&self) -> bool {
        lock(&self.out).as_ref().is_some_and(sound::Output::playing)
    }

    /// What the device gave for the sound output, which may be less than was asked for
    /// (the status' `output`); `None` while there is none.
    pub fn output_given(&self) -> Option<sound::Given> {
        lock(&self.out).as_ref().and_then(sound::Output::given)
    }

    /// The next event as JSON (`{"type": …}`), waiting up to `timeout`.
    pub fn next_event(&self, timeout: Duration) -> Option<String> {
        self.rx
            .next_event(timeout)
            .map(|e: Event| e.to_json().to_string())
    }

    /// The mixes it may play as JSON, `[{"id", "name"}]`.
    pub fn mixes_json(&self) -> String {
        Value::Array(
            self.rx
                .mixes()
                .into_iter()
                .map(|(id, name)| serde_json::json!({"id": id, "name": name}))
                .collect(),
        )
        .to_string()
    }

    /// Stops the sound and ends the session (BYE).
    pub fn close(&self) {
        self.stop_playing();
        self.rx.close();
    }
}

/// A queue of events as JSON for a reader that waits.
#[derive(Default)]
struct Events {
    q: Mutex<VecDeque<String>>,
    cv: Condvar,
}

impl Events {
    fn push(&self, e: String) {
        let mut q = lock(&self.q);
        if q.len() >= TALK_EVENTS_KEPT {
            q.pop_front();
        }
        q.push_back(e);
        drop(q);
        self.cv.notify_all();
    }

    fn next(&self, timeout: Duration) -> Option<String> {
        let end = Instant::now() + timeout;
        let mut q = lock(&self.q);
        loop {
            if let Some(e) = q.pop_front() {
                return Some(e);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            q = self
                .cv
                .wait_timeout(q, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// The event that says the microphone is lost (and `why`), or back.
fn mic_event(why: Option<&str>) -> String {
    serde_json::json!({"type": "mic", "on": why.is_none(), "why": why}).to_string()
}

/// Talkback through IDN Voice from this phone, with the microphone taken while talking.
pub struct Talk {
    tb: Arc<Talkback>,
    events: Arc<Events>,
    mic: Mutex<Option<sound::Mic>>,
}

impl Talk {
    /// Signs in to the site's Voice server (in the background): `config_json` as the C
    /// ABI's (`{"voice": …, "token", "channel", "password", "app", "version"}`,
    /// [`TalkbackConfig::from_json`]).
    pub fn connect(config_json: &str) -> Result<Talk, Error> {
        let v: Value =
            serde_json::from_str(config_json).map_err(|e| Error::Config(format!("config: {e}")))?;
        let cfg = TalkbackConfig::from_json(&v)?;
        let events = Arc::new(Events::default());
        let ev = events.clone();
        let tb = Talkback::connect(cfg, move |e: TalkbackEvent| {
            ev.push(e.to_json().to_string());
        })?;
        Ok(Talk {
            tb: Arc::new(tb),
            events,
            mic: Mutex::new(None),
        })
    }

    pub fn talkback(&self) -> &Talkback {
        &self.tb
    }

    /// Push-to-talk pressed: the microphone opened (AAudio) and the talk started.
    pub fn press(&self) -> Result<(), Error> {
        self.mic_start()?;
        self.tb.talk_start().inspect_err(|_| self.mic_stop())
    }

    /// Push-to-talk released: the talk ended and the microphone let go.
    pub fn release(&self) -> Result<(), Error> {
        let r = self.tb.talk_stop();
        self.mic_stop();
        r
    }

    /// The microphone into the talk (sent while talking), until [`mic_stop`](Self::mic_stop).
    pub fn mic_start(&self) -> Result<(), Error> {
        let mut mic = lock(&self.mic);
        if mic.is_none() {
            let ev = self.events.clone();
            let say = move |why: Option<String>| ev.push(mic_event(why.as_deref()));
            *mic = Some(sound::Mic::start(self.tb.clone(), say).map_err(Error::Microphone)?);
        }
        Ok(())
    }

    pub fn mic_stop(&self) {
        // (As `Phone::stop_playing`.)
        let _mic = lock(&self.mic).take();
    }

    pub fn next_event(&self, timeout: Duration) -> Option<String> {
        self.events.next(timeout)
    }

    pub fn close(&self) {
        self.mic_stop();
        self.tb.close();
    }
}

mod jni_api {
    //! The Kotlin classes' native methods. Each runs in [`guard`]: a panic can't cross
    //! into the JVM (it would end the app); errors are thrown as `IdnIemException(code,
    //! kind, message)` with the C ABI's codes.

    use super::{Phone, Talk, VERSION};
    use idn_iem::ffi::code;
    use idn_iem::receiver::{Error, Transport};
    use jni::objects::{JByteArray, JClass, JFloatArray, JString, JValue};
    use jni::sys::{jboolean, jfloat, jint, jlong, jstring};
    use jni::{Env, EnvUnowned};
    use std::time::Duration;

    const EXCEPTION: &jni::strings::JNIStr = jni::jni_str!("org/idn/iem/IdnIemException");

    fn throw(env: &mut Env, code: i32, kind: &str, msg: &str) {
        let made = (|| -> jni::errors::Result<jni::objects::JThrowable> {
            let kind = env.new_string(kind)?;
            let msg = env.new_string(msg)?;
            let e = env.new_object(
                EXCEPTION,
                jni::jni_sig!("(ILjava/lang/String;Ljava/lang/String;)V"),
                &[
                    JValue::Int(code),
                    JValue::Object(&kind),
                    JValue::Object(&msg),
                ],
            )?;
            env.cast_local::<jni::objects::JThrowable>(e)
        })();
        match made {
            Ok(e) => {
                let _ = env.throw(e);
            }
            Err(_) => {
                let _ = env.throw_new(
                    jni::jni_str!("java/lang/IllegalStateException"),
                    jni::strings::JNIString::new(msg),
                );
            }
        }
    }

    fn fail(env: &mut Env, e: &Error) {
        throw(env, code(e), e.kind(), &e.to_string());
    }

    /// `f` with a panic caught: thrown to the app, and `default` returned.
    fn guard<'l, T>(env: &mut EnvUnowned<'l>, default: T, f: impl FnOnce(&mut Env<'l>) -> T) -> T {
        let done = env.with_env_no_catch(|env| -> jni::errors::Result<Option<T>> {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut *env))) {
                Ok(t) => Ok(Some(t)),
                Err(p) => {
                    let why = p
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_owned())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    throw(
                        env,
                        idn_iem::ffi::IDN_IEM_PANIC,
                        "panic",
                        &format!("IDN IEM: an internal error ({why})"),
                    );
                    Ok(None)
                }
            }
        });
        match done.into_outcome() {
            jni::Outcome::Ok(Some(t)) => t,
            _ => default,
        }
    }

    /// A call's result: `Ok` as it is; an error thrown and `default` returned.
    fn done<T>(env: &mut Env, r: Result<T, Error>, default: T) -> T {
        r.unwrap_or_else(|e| {
            fail(env, &e);
            default
        })
    }

    fn string(env: &mut Env, s: &JString) -> Option<String> {
        if s.is_null() {
            return None;
        }
        s.try_to_string(env).ok()
    }

    fn out(env: &mut Env, s: Option<String>) -> jstring {
        match s.and_then(|s| env.new_string(s).ok()) {
            Some(j) => j.into_raw(),
            None => std::ptr::null_mut(),
        }
    }

    fn closed(env: &mut Env) {
        fail(env, &Error::Closed);
    }

    /// The phone behind a handle.
    ///
    /// SAFETY: `h` is a handle from `nativeConnect` not yet given to `nativeFree` (the
    /// Kotlin object keeps that so, with its lock).
    unsafe fn phone<'a>(h: jlong) -> Option<&'a Phone> {
        // SAFETY: as the function's contract says.
        (h != 0).then(|| unsafe { &*(h as *const Phone) })
    }

    /// The talkback behind a handle (as [`phone`]).
    unsafe fn talk<'a>(h: jlong) -> Option<&'a Talk> {
        // SAFETY: as the function's contract says.
        (h != 0).then(|| unsafe { &*(h as *const Talk) })
    }

    /// `f` on the phone behind `h`; a closed one thrown.
    fn with_phone<'l, T: Copy>(
        env: &mut EnvUnowned<'l>,
        h: jlong,
        default: T,
        f: impl FnOnce(&mut Env<'l>, &Phone) -> T,
    ) -> T {
        guard(env, default, |env| {
            // SAFETY: the handle's contract (above).
            match unsafe { phone(h) } {
                Some(p) => f(env, p),
                None => {
                    closed(env);
                    default
                }
            }
        })
    }

    fn with_talk<'l, T: Copy>(
        env: &mut EnvUnowned<'l>,
        h: jlong,
        default: T,
        f: impl FnOnce(&mut Env<'l>, &Talk) -> T,
    ) -> T {
        guard(env, default, |env| {
            // SAFETY: the handle's contract (above).
            match unsafe { talk(h) } {
                Some(t) => f(env, t),
                None => {
                    closed(env);
                    default
                }
            }
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeVersion<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            out(env, Some(VERSION.to_owned()))
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeConnect<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        config: JString<'l>,
        ca: JByteArray<'l>,
    ) -> jlong {
        guard(&mut env, 0, |env| {
            let Some(json) = string(env, &config) else {
                fail(env, &Error::Config("config: none".into()));
                return 0;
            };
            let der = if ca.is_null() {
                None
            } else {
                env.convert_byte_array(&ca).ok()
            };
            match Phone::connect(&json, der) {
                Ok(p) => Box::into_raw(Box::new(p)) as jlong,
                Err(e) => {
                    fail(env, &e);
                    0
                }
            }
        })
    }

    /// Ends the session, stops the sound and frees the handle (the Kotlin object makes
    /// sure no other call on it is under way or comes after).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeFree<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) {
        guard(&mut env, (), |_| {
            if h != 0 {
                // SAFETY: from nativeConnect, freed once (the Kotlin object's contract).
                let p = unsafe { Box::from_raw(h as *mut Phone) };
                p.close();
            }
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativePlay<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) {
        with_phone(&mut env, h, (), |env, p| done(env, p.play(), ()))
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeStopPlaying<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) {
        with_phone(&mut env, h, (), |_, p| p.stop_playing())
    }

    /// The mix into `buf` (stereo interleaved, 48 kHz, `frames` frames) for an app with
    /// its own audio output; the frames written.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeRender<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        buf: JFloatArray<'l>,
        frames: jint,
    ) -> jint {
        with_phone(&mut env, h, 0, |env, p| {
            let len = buf.len(env).unwrap_or(0);
            let n = (frames.max(0) as usize).min(len / 2);
            let mut v = vec![0f32; n * 2];
            p.receiver().render(&mut v);
            match buf.set_region(env, 0, &v) {
                Ok(()) => n as jint,
                Err(_) => 0,
            }
        })
    }

    macro_rules! json_getter {
        ($name:ident, $get:expr) => {
            #[unsafe(no_mangle)]
            pub extern "system" fn $name<'l>(
                mut env: EnvUnowned<'l>,
                _class: JClass<'l>,
                h: jlong,
            ) -> jstring {
                with_phone(&mut env, h, std::ptr::null_mut(), |env, p| {
                    let s: Option<String> = ($get)(p);
                    out(env, s)
                })
            }
        };
    }

    json_getter!(Java_org_idn_iem_IdnIem_nativeMix, |p: &Phone| p
        .receiver()
        .mix()
        .map(|m| m.to_json().to_string()));
    json_getter!(Java_org_idn_iem_IdnIem_nativeMixes, |p: &Phone| Some(
        p.mixes_json()
    ));
    json_getter!(Java_org_idn_iem_IdnIem_nativeChannels, |p: &Phone| Some(
        serde_json::Value::Array(
            p.receiver()
                .channels()
                .iter()
                .map(|c| c.to_json())
                .collect()
        )
        .to_string()
    ));
    json_getter!(Java_org_idn_iem_IdnIem_nativeStatus, |p: &Phone| {
        let mut v = p.receiver().status().to_json();
        v["playing"] = p.playing().into();
        v["output"] = p.output_given().map(|g| g.to_json()).into();
        Some(v.to_string())
    });
    json_getter!(Java_org_idn_iem_IdnIem_nativeMeters, |p: &Phone| Some(
        p.receiver().meters().to_json().to_string()
    ));

    macro_rules! channel_setter {
        ($name:ident, $t:ty, $set:ident, $conv:expr) => {
            #[unsafe(no_mangle)]
            pub extern "system" fn $name<'l>(
                mut env: EnvUnowned<'l>,
                _class: JClass<'l>,
                h: jlong,
                ch: jint,
                v: $t,
            ) {
                with_phone(&mut env, h, (), |env, p| {
                    let r = match u16::try_from(ch) {
                        Ok(ch) => p.receiver().$set(ch, ($conv)(v)),
                        Err(_) => Err(Error::UnknownChannel(ch.max(0) as u16)),
                    };
                    done(env, r, ())
                })
            }
        };
    }

    channel_setter!(
        Java_org_idn_iem_IdnIem_nativeSetLevel,
        jfloat,
        set_level,
        |v| v
    );
    channel_setter!(Java_org_idn_iem_IdnIem_nativeSetPan, jfloat, set_pan, |v| v);
    channel_setter!(
        Java_org_idn_iem_IdnIem_nativeSetMute,
        jboolean,
        set_mute,
        |v| v
    );
    channel_setter!(
        Java_org_idn_iem_IdnIem_nativeSetSolo,
        jboolean,
        set_solo,
        |v| v
    );
    channel_setter!(
        Java_org_idn_iem_IdnIem_nativeSetInMix,
        jboolean,
        set_in_mix,
        |v| v
    );

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeSetMaster<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        db: jfloat,
    ) {
        with_phone(&mut env, h, (), |env, p| {
            done(env, p.receiver().set_master(db), ())
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeSetMix<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        id: JString<'l>,
    ) {
        with_phone(&mut env, h, (), |env, p| {
            let id = string(env, &id).unwrap_or_default();
            done(env, p.receiver().set_mix(&id), ())
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeSetMeters<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        on: jboolean,
    ) {
        with_phone(&mut env, h, (), |_, p| p.receiver().set_meters(on))
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeSetToken<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        token: JString<'l>,
    ) {
        with_phone(&mut env, h, (), |env, p| {
            let t = string(env, &token).unwrap_or_default();
            p.receiver().set_token(&t);
        })
    }

    /// 0 auto, 1 unicast, 2 multicast.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeSetTransport<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        transport: jint,
    ) {
        with_phone(&mut env, h, (), |env, p| {
            let t = match transport {
                0 => Ok(Transport::Auto),
                1 => Ok(Transport::Unicast),
                2 => Ok(Transport::Multicast),
                _ => Err(Error::Config(format!("transport: {transport}"))),
            };
            let r = t.and_then(|t| p.receiver().set_transport(t));
            done(env, r, ())
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeSetOutputLatencyMs<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        ms: jfloat,
    ) {
        with_phone(&mut env, h, (), |_, p| {
            p.receiver().set_output_latency_ms(ms)
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIem_nativeNextEvent<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        timeout_ms: jint,
    ) -> jstring {
        with_phone(&mut env, h, std::ptr::null_mut(), |env, p| {
            let e = p.next_event(Duration::from_millis(timeout_ms.max(0) as u64));
            out(env, e)
        })
    }

    // ---- Talkback.

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIemTalkback_nativeConnect<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        config: JString<'l>,
    ) -> jlong {
        guard(&mut env, 0, |env| {
            let Some(json) = string(env, &config) else {
                fail(env, &Error::Config("config: none".into()));
                return 0;
            };
            match Talk::connect(&json) {
                Ok(t) => Box::into_raw(Box::new(t)) as jlong,
                Err(e) => {
                    fail(env, &e);
                    0
                }
            }
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIemTalkback_nativeFree<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) {
        guard(&mut env, (), |_| {
            if h != 0 {
                // SAFETY: from nativeConnect, freed once (the Kotlin object's contract).
                let t = unsafe { Box::from_raw(h as *mut Talk) };
                t.close();
            }
        })
    }

    macro_rules! talk_call {
        ($name:ident, $call:expr) => {
            #[unsafe(no_mangle)]
            pub extern "system" fn $name<'l>(
                mut env: EnvUnowned<'l>,
                _class: JClass<'l>,
                h: jlong,
            ) {
                with_talk(&mut env, h, (), |env, t| {
                    let r: Result<(), Error> = ($call)(t);
                    done(env, r, ())
                })
            }
        };
    }

    talk_call!(Java_org_idn_iem_IdnIemTalkback_nativePress, |t: &Talk| t
        .press());
    talk_call!(Java_org_idn_iem_IdnIemTalkback_nativeRelease, |t: &Talk| t
        .release());
    talk_call!(
        Java_org_idn_iem_IdnIemTalkback_nativeTalkStart,
        |t: &Talk| t.talkback().talk_start()
    );
    talk_call!(
        Java_org_idn_iem_IdnIemTalkback_nativeTalkStop,
        |t: &Talk| t.talkback().talk_stop()
    );
    talk_call!(
        Java_org_idn_iem_IdnIemTalkback_nativeMicStart,
        |t: &Talk| t.mic_start()
    );
    talk_call!(Java_org_idn_iem_IdnIemTalkback_nativeMicStop, |t: &Talk| {
        t.mic_stop();
        Ok(())
    });

    /// The app's own microphone samples (`frames` frames of `channels` interleaved at
    /// `rate`): sent while talking.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIemTalkback_nativeFeed<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        pcm: JFloatArray<'l>,
        frames: jint,
        rate: jint,
        channels: jint,
    ) {
        with_talk(&mut env, h, (), |env, t| {
            let (Ok(rate), Ok(ch)) = (u32::try_from(rate), u16::try_from(channels)) else {
                fail(env, &Error::Config("rate and channels: positive".into()));
                return;
            };
            if rate == 0 || ch == 0 {
                fail(env, &Error::Config("rate and channels: positive".into()));
                return;
            }
            let len = pcm.len(env).unwrap_or(0);
            let n = (frames.max(0) as usize * usize::from(ch)).min(len);
            let mut v = vec![0f32; n];
            if pcm.get_region(env, 0, &mut v).is_err() {
                return;
            }
            done(env, t.talkback().talk_feed(&v, rate, ch), ())
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIemTalkback_nativeStatus<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) -> jstring {
        with_talk(&mut env, h, std::ptr::null_mut(), |env, t| {
            out(env, Some(t.talkback().status().to_json().to_string()))
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_iem_IdnIemTalkback_nativeNextEvent<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        timeout_ms: jint,
    ) -> jstring {
        with_talk(&mut env, h, std::ptr::null_mut(), |env, t| {
            let e = t.next_event(Duration::from_millis(timeout_ms.max(0) as u64));
            out(env, e)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Kotlin configuration's keys are the receiver's: each one it writes, given alone,
    /// changes what the receiver is set to.
    #[test]
    fn the_kotlin_config_keys_are_the_receivers() {
        let kt = include_str!("../android/src/org/idn/iem/IdnIem.kt");
        let mut keys = Vec::new();
        for part in kt.split(".put(\"").skip(1) {
            if let Some(k) = part.split('"').next() {
                keys.push(k.to_owned());
            }
        }
        assert!(keys.contains(&"desk".to_owned()), "{keys:?}");
        // (The token isn't in the settings' `Debug`.)
        let read = |v: &serde_json::Map<String, Value>| {
            let c = Config::from_json(&Value::Object(v.clone())).unwrap();
            format!("{c:?} {}", c.token)
        };
        // The desk is needed: in each.
        let mut plain = serde_json::Map::new();
        plain.insert("desk".into(), "127.0.0.1:1".into());
        let default = read(&plain);
        for k in &keys {
            // A value of its kind, not the default.
            let value: Value = match k.as_str() {
                "desk" => "127.0.0.1:2".into(),
                "transport" => "unicast".into(),
                "net_wait" => "auto".into(),
                "net_safety_pct" => 7.into(),
                "ca_sha256" => "ab".repeat(32).into(),
                "machine" => "cd".repeat(32).into(),
                "plain" => true.into(),
                "multicast_interface" => "192.0.2.7".into(),
                "token" | "mix" => "other".into(),
                _ => 77.into(),
            };
            let mut one = plain.clone();
            one.insert(k.clone(), value);
            assert_ne!(read(&one), default, "the receiver doesn't read {k:?}");
            // Null (not set by the app): the default.
            if k != "desk" {
                one.insert(k.clone(), Value::Null);
                assert_eq!(read(&one), default, "{k:?}");
            }
        }
    }

    /// The numbers the Kotlin class gives for the ways to receive are the ones read here.
    #[test]
    fn the_kotlin_transports_are_the_receivers() {
        let kt = include_str!("../android/src/org/idn/iem/IdnIem.kt");
        let codes = kt
            .split("enum class IdnIemTransport(")
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .expect("IdnIemTransport in IdnIem.kt");
        let rust = include_str!("lib.rs").split("mod tests {").next().unwrap();
        for (kotlin, name) in [
            ("AUTO", "Auto"),
            ("UNICAST", "Unicast"),
            ("MULTICAST", "Multicast"),
        ] {
            let code = codes
                .lines()
                .filter_map(|l| l.trim().strip_prefix(kotlin)?.strip_prefix('('))
                .filter_map(|l| l.split(')').next())
                .next()
                .unwrap_or_else(|| panic!("no {kotlin}"));
            let arm = format!("{code} => Ok(Transport::{name}),");
            assert!(rust.contains(&arm), "{kotlin}({code})");
        }
        assert_eq!(codes.matches("),").count(), 3, "a transport not compared");
    }

    #[test]
    fn a_bad_configuration_is_a_config_error() {
        let e = Phone::connect("{}", None).err().unwrap();
        assert!(matches!(e, Error::Config(_)), "{e:?}");
        let e = Phone::connect("not json", None).err().unwrap();
        assert!(matches!(e, Error::Config(_)), "{e:?}");
        let e = Talk::connect("{}").err().unwrap();
        assert!(matches!(e, Error::Config(_)), "{e:?}");
    }

    #[test]
    fn talkback_events_wait_and_the_oldest_go_when_unread() {
        let ev = Arc::new(Events::default());
        assert_eq!(ev.next(Duration::ZERO), None);
        let e2 = ev.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            e2.push("late".into());
        });
        assert_eq!(ev.next(Duration::from_secs(5)).as_deref(), Some("late"));
        t.join().unwrap();
        for i in 0..TALK_EVENTS_KEPT + 3 {
            ev.push(i.to_string());
        }
        assert_eq!(ev.next(Duration::ZERO).as_deref(), Some("3"));
    }

    /// A microphone that can't be opened is an error of its own kind, not a bad
    /// configuration, and nothing is left open.
    #[cfg(not(target_os = "android"))]
    #[test]
    fn a_microphone_not_opened_is_said_as_one() {
        let voice = serde_json::json!({"urls": ["https://127.0.0.1:1/voice"],
            "talkback": ["Band"]});
        let cfg = serde_json::json!({"voice": voice, "token": "idn1.a.b"});
        let t = Talk::connect(&cfg.to_string()).unwrap();
        let e = t.press().unwrap_err();
        assert_eq!(e.kind(), "microphone", "{e:?}");
        assert!(lock(&t.mic).is_none());
        t.close();
    }

    /// Off Android there is no sound here: said, not a crash.
    #[cfg(not(target_os = "android"))]
    #[test]
    fn no_sound_off_android() {
        assert!(sound::Output::unsupported().contains("Android"));
    }

    /// A native method as (its name, its parameters' JNI types, its result's); the types
    /// `None` where a macro writes them.
    type Native = (String, Option<(Vec<String>, String)>);

    /// The methods a Kotlin class declares `external`, sorted.
    fn declared(kotlin: &str) -> Vec<Native> {
        let jni = |t: &str| match t.trim().trim_end_matches('?') {
            "Long" => "jlong".to_owned(),
            "Int" => "jint".to_owned(),
            "Float" => "jfloat".to_owned(),
            "Boolean" => "jboolean".to_owned(),
            "String" => "JString".to_owned(),
            "ByteArray" => "JByteArray".to_owned(),
            "FloatArray" => "JFloatArray".to_owned(),
            t => panic!("a type this test doesn't know: {t:?}"),
        };
        let mut all: Vec<Native> = kotlin
            .split("external fun ")
            .skip(1)
            .map(|d| {
                let line = d.lines().next().unwrap();
                let (name, rest) = line.split_once('(').unwrap();
                let (params, result) = rest.split_once(')').unwrap();
                let params = params
                    .split(',')
                    .filter_map(|p| p.split_once(':'))
                    .map(|(_, t)| jni(t))
                    .collect();
                let result = match result.trim().strip_prefix(':') {
                    // (A string given back is a raw reference.)
                    Some(t) if t.trim().starts_with("String") => "jstring".to_owned(),
                    Some(t) => jni(t),
                    None => String::new(),
                };
                (name.to_owned(), Some((params, result)))
            })
            .collect();
        all.sort();
        all
    }

    /// The methods this library exports for `class`, sorted.
    fn exported(class: &str) -> Vec<Native> {
        // (Without the tests: their own words aren't exports.)
        let rust = include_str!("lib.rs").split("mod tests {").next().unwrap();
        let prefix = format!("Java_org_idn_iem_{class}_");
        let mut all: Vec<Native> = rust
            .split(prefix.as_str())
            .skip(1)
            .map(|d| {
                let end = d.find(|c: char| !c.is_ascii_alphanumeric()).unwrap();
                let (name, rest) = d.split_at(end);
                // Written out: `<'l>(` its parameters `)`, and its result before `{`.
                let types = rest.strip_prefix("<'l>(").map(|r| {
                    let (params, after) = r.split_once(')').unwrap();
                    let params = params
                        .split(',')
                        .filter_map(|p| p.split_once(':'))
                        .map(|(_, t)| t.trim().trim_end_matches("<'l>").to_owned())
                        .skip(2)
                        .collect();
                    let result = after.split('{').next().unwrap();
                    let result = result.trim().trim_start_matches("->").trim();
                    (params, result.to_owned())
                });
                (name.to_owned(), types)
            })
            .collect();
        all.sort();
        all
    }

    /// Each native method the Kotlin classes declare is exported under its name with its
    /// types, and none more. (A name that isn't found ends the app at its first call, and
    /// other types read the wrong values.)
    #[test]
    fn the_kotlin_native_methods_are_the_exports() {
        for (class, kotlin) in [
            (
                "IdnIem",
                include_str!("../android/src/org/idn/iem/IdnIem.kt"),
            ),
            (
                "IdnIemTalkback",
                include_str!("../android/src/org/idn/iem/IdnIemTalkback.kt"),
            ),
        ] {
            let (declared, exported) = (declared(kotlin), exported(class));
            let names = |l: &[Native]| l.iter().map(|n| n.0.clone()).collect::<Vec<_>>();
            assert!(!declared.is_empty());
            assert_eq!(names(&declared), names(&exported), "{class}");
            let mut compared = 0;
            for (d, e) in declared.iter().zip(&exported) {
                if e.1.is_some() {
                    assert_eq!(d, e, "{class}");
                    compared += 1;
                }
            }
            assert!(compared > 0, "{class}: no types compared");
        }
    }
}
