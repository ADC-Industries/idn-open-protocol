//! `org.idn.android.IdnDisplay`'s native methods. A display is a pointer held by the
//! Kotlin object as a `long`, made by `nativeStart` and freed by `nativeStop`. Each
//! runs in [`guard`]: a panic can't cross into the JVM (it would end the whole app).

use super::{Config, Display, VERSION};
use jni::objects::{JByteArray, JClass, JObject, JString};
use jni::sys::{jint, jlong, jstring};
use jni::{Env, EnvUnowned};
use std::time::Duration;

fn throw(env: &mut Env, msg: &str) {
    let _ = env.throw_new(
        jni::jni_str!("java/lang/IllegalStateException"),
        jni::strings::JNIString::new(msg),
    );
}

/// `f` with a panic caught: logged, thrown to the app as an `IllegalStateException`,
/// and `default` returned, so one failed call doesn't end the signage app mid-service.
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
                idn_open_protocol::log::log(&format!("idn-android: a call failed: {why}"));
                throw(env, &format!("IDN display: an internal error ({why})"));
                Ok(None)
            }
        }
    });
    match done.into_outcome() {
        jni::Outcome::Ok(Some(t)) => t,
        _ => default,
    }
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

/// The display behind a handle.
///
/// SAFETY: `h` is a handle from `nativeStart` not yet given to `nativeStop` (the
/// Kotlin object keeps that so).
unsafe fn display<'a>(h: jlong) -> Option<&'a Display> {
    if h == 0 {
        return None;
    }
    // SAFETY: as the function's contract says.
    Some(unsafe { &*(h as *const Display) })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeVersion<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        out(env, Some(VERSION.to_owned()))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeStart<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    config: JString<'l>,
) -> jlong {
    guard(&mut env, 0, |env| {
        let Some(json) = string(env, &config) else {
            throw(env, "no config");
            return 0;
        };
        let started = serde_json::from_str::<Config>(&json)
            .map_err(|e| e.to_string())
            .and_then(|c| Display::start(c).map_err(|e| e.to_string()));
        match started {
            Ok(d) => Box::into_raw(Box::new(d)) as jlong,
            Err(e) => {
                throw(env, &format!("IDN display: {e}"));
                0
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeStop<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
) {
    guard(&mut env, (), |_| {
        if h != 0 {
            // SAFETY: a handle from `nativeStart`, given back once (the Kotlin object
            // clears its copy first).
            drop(unsafe { Box::from_raw(h as *mut Display) });
        }
    })
}

/// `command(name, bodyJson)`: a display service command; its answer as JSON (throws
/// with why not).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeCommand<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    name: JString<'l>,
    body: JString<'l>,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return std::ptr::null_mut();
        };
        let (Some(name), body) = (string(env, &name), string(env, &body)) else {
            throw(env, "no command");
            return std::ptr::null_mut();
        };
        match d.command(&name, body.as_deref().unwrap_or("")) {
            Ok(v) => out(env, Some(v.to_string())),
            Err(e) => {
                throw(env, &e);
                std::ptr::null_mut()
            }
        }
    })
}

/// `join(how, value)`: `code`, `token` or `approval`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeJoin<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    how: JString<'l>,
    value: JString<'l>,
) {
    guard(&mut env, (), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return;
        };
        let how = string(env, &how).unwrap_or_default();
        let value = string(env, &value).unwrap_or_default();
        if let Err(e) = d.join(&how, &value) {
            throw(env, &e.to_string());
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeLeave<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
) {
    guard(&mut env, (), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return;
        };
        if let Err(e) = d.leave() {
            throw(env, &e.to_string());
        }
    })
}

/// `state()`: `{site, service, status}` as JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeState<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return std::ptr::null_mut();
        };
        let j = serde_json::json!({
            "site": d.site_state(),
            "service": d.service_state(),
            "status": d.status(),
        });
        out(env, Some(j.to_string()))
    })
}

/// `queueMessage(type, payload)`: the item's id (throws with why not).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeQueueMessage<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    kind: JString<'l>,
    payload: JByteArray<'l>,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return std::ptr::null_mut();
        };
        let kind = string(env, &kind).unwrap_or_default();
        let bytes = if payload.is_null() {
            Ok(Vec::new())
        } else {
            env.convert_byte_array(&payload)
        };
        let r = match bytes {
            Ok(b) => d.queue_message(&kind, b),
            Err(e) => Err(std::io::Error::other(e.to_string())),
        };
        queued(env, r)
    })
}

/// `queueValues(values)`: the values as JSON; the item's id (throws with why not).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeQueueValues<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    values: JString<'l>,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return std::ptr::null_mut();
        };
        let json = string(env, &values).unwrap_or_default();
        let r = d.queue_values(&json);
        queued(env, r)
    })
}

/// `queueFile(name, path)`: the item's id (throws with why not).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeQueueFile<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    name: JString<'l>,
    path: JString<'l>,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return std::ptr::null_mut();
        };
        let name = string(env, &name).unwrap_or_default();
        let path = string(env, &path).unwrap_or_default();
        let r = d.queue_file(&name, &path);
        queued(env, r)
    })
}

/// A queued item's id for the app, or why not thrown.
fn queued(env: &mut Env, r: std::io::Result<String>) -> jstring {
    match r {
        Ok(id) => out(env, Some(id)),
        Err(e) => {
            throw(env, &format!("IDN outbox: {e}"));
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeNextEvent<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    timeout_ms: jint,
) -> jstring {
    guard(&mut env, std::ptr::null_mut(), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return std::ptr::null_mut();
        };
        let ev = d.next_event(Duration::from_millis(timeout_ms.clamp(0, 10_000) as u64));
        out(env, ev)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeThumbnail<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    id: jlong,
    width: jint,
    jpeg: JByteArray<'l>,
    error: JString<'l>,
) {
    guard(&mut env, (), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return;
        };
        let bytes = if jpeg.is_null() {
            None
        } else {
            env.convert_byte_array(&jpeg).ok()
        };
        let error = string(env, &error);
        d.thumbnail(id as u64, width.max(1) as u32, bytes.as_deref(), error);
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeSetSurface<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    surface: JObject<'l>,
    width: jint,
    height: jint,
) {
    guard(&mut env, (), |env| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return;
        };
        #[cfg(target_os = "android")]
        {
            let window = if surface.is_null() {
                None
            } else {
                // SAFETY: a live android.view.Surface from the app, on this thread's env.
                unsafe {
                    ndk::native_window::NativeWindow::from_surface(
                        env.get_raw().cast(),
                        surface.as_raw().cast(),
                    )
                }
            };
            d.video.set_window(window);
        }
        #[cfg(not(target_os = "android"))]
        let _ = (env, &surface, d);
        // (The view's size is not the screen's: the app lays the view out as `place`
        // says, larger than the screen for a wall's tile. The screen's size comes from
        // the display mode, `nativeScreenSize`.)
        let _ = (width, height);
    })
}

/// `resetDecodeLimit()`: the steps down the decoder took forgotten.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeResetDecodeLimit<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
) {
    guard(&mut env, (), |_| {
        // SAFETY: the Kotlin object's live handle.
        if let Some(d) = unsafe { display(h) } {
            d.reset_decode_limit();
        }
    })
}

/// `screenSize(width, height)`: the display's mode changed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeScreenSize<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    h: jlong,
    width: jint,
    height: jint,
) {
    guard(&mut env, (), |_| {
        // SAFETY: the Kotlin object's live handle.
        let Some(d) = (unsafe { display(h) }) else {
            return;
        };
        d.surface_size(width.max(0) as u32, height.max(0) as u32);
    })
}
