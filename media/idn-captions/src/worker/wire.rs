//! The frames and messages between the engine and its worker (see [`super`]'s
//! documentation): their encoding and decoding, the same on both sides.

use super::*;

/// A frame read: its JSON header and its payload.
pub(super) type Frame = (Value, Vec<u8>);

/// The program's name: `idn`, `idn.exe` on Windows.
pub(super) fn idn_name() -> String {
    idn_common::paths::exe_name("idn")
}

/// One frame: the header's JSON on a line, then `payload`.
pub(crate) fn encode(header: &Value, payload: &[u8]) -> Vec<u8> {
    let mut h = serde_json::to_vec(header).unwrap_or_else(|_| b"{}".to_vec());
    h.push(b'\n');
    let len = (h.len() + payload.len()) as u32;
    let mut out = Vec::with_capacity(4 + h.len() + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(payload);
    out
}

/// The next frame from `r`: its header and payload; `None` when the input has ended.
/// One longer than `max`, or without a JSON object for its header, is an error.
pub(crate) fn read_frame(r: &mut impl Read, max: usize) -> io::Result<Option<Frame>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    let bad = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    if len > max {
        return Err(bad(format!("a frame of {len} bytes (at most {max})")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let nl = body
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| bad("a frame without its header's line end".into()))?;
    let payload = body.split_off(nl + 1);
    let header: Value =
        serde_json::from_slice(&body[..nl]).map_err(|e| bad(format!("a frame's header: {e}")))?;
    if !header.is_object() {
        return Err(bad("a frame's header isn't a JSON object".into()));
    }
    Ok(Some((header, payload)))
}

/// Sound as a frame's payload (`f32` little-endian).
pub(crate) fn audio_bytes(audio: &[f32]) -> Vec<u8> {
    audio.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// A frame's payload as sound.
pub(crate) fn audio_from(bytes: &[u8]) -> Result<Vec<f32>, String> {
    if !bytes.len().is_multiple_of(4) {
        return Err(format!("sound of {} bytes (not whole f32s)", bytes.len()));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect())
}

/// A number of a JSON answer as `f32` (JSON has no NaN: serde_json writes it as `null`,
/// read back as NaN so the engine judges it as before).
pub(super) fn f32_of(v: &Value) -> f32 {
    v.as_f64().map_or(f32::NAN, |x| x as f32)
}

pub(super) fn segment_json(s: &Segment) -> Value {
    let mut v = json!({"text": s.text, "no_speech": s.no_speech, "probs": s.probs});
    if s.start_ms != 0 || s.end_ms != 0 {
        v["t0"] = json!(s.start_ms);
        v["t1"] = json!(s.end_ms);
    }
    if !s.lang.is_empty() {
        v["lang"] = json!(s.lang);
    }
    v
}

pub(super) fn segment_of(v: &Value) -> Result<Segment, String> {
    Ok(Segment {
        text: v["text"]
            .as_str()
            .ok_or("a segment without its text")?
            .to_owned(),
        no_speech: f32_of(&v["no_speech"]),
        probs: v["probs"]
            .as_array()
            .map(|a| a.iter().map(f32_of).collect())
            .unwrap_or_default(),
        start_ms: v["t0"].as_i64().unwrap_or(0),
        end_ms: v["t1"].as_i64().unwrap_or(0),
        lang: v["lang"].as_str().unwrap_or_default().to_owned(),
    })
}

pub(super) fn gpu_json(g: Option<&Gpu>) -> Value {
    g.map_or(Value::Null, |g| {
        json!({"index": g.index, "name": g.name, "discrete": g.discrete, "memory_mb": g.memory_mb})
    })
}

pub(super) fn gpu_of(v: &Value) -> Option<Gpu> {
    Some(Gpu {
        index: v["index"].as_i64()? as i32,
        name: v["name"].as_str()?.to_owned(),
        discrete: v["discrete"].as_bool()?,
        memory_mb: v["memory_mb"].as_u64()?,
    })
}

/// The GPU choice in a request: `"auto"`, `"integrated"`, an index, or `{"name":S}` (a
/// name in an object of its own, so that no name reads as a keyword or an index).
pub(crate) fn gpu_device_json(d: &GpuDevice) -> Value {
    match d {
        GpuDevice::Auto => json!("auto"),
        GpuDevice::Integrated => json!("integrated"),
        GpuDevice::Index(n) => json!(n),
        GpuDevice::Name(s) => json!({"name": s}),
    }
}

/// A request's GPU choice (`"integrated"` or `"any"`, any case); missing or not
/// understood: [`GpuDevice::Auto`].
pub(crate) fn gpu_device_of(v: &Value) -> GpuDevice {
    match v {
        Value::String(s)
            if s.trim().eq_ignore_ascii_case("integrated")
                || s.trim().eq_ignore_ascii_case("any") =>
        {
            GpuDevice::Integrated
        }
        Value::Number(n) => n
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map_or(GpuDevice::Auto, GpuDevice::Index),
        Value::Object(o) => match o.get("name").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => GpuDevice::Name(s.to_owned()),
            _ => GpuDevice::Auto,
        },
        _ => GpuDevice::Auto,
    }
}

/// A pass's request (its `id` set when sent).
pub(super) fn pass_header(p: &PassParams) -> Value {
    let mut h = json!({
        "op": "pass",
        "threads": p.threads,
        "lang": p.lang,
        "prompt": p.prompt,
    });
    if let Some(n) = p.max_tokens {
        h["max_tokens"] = json!(n);
    }
    if let Some(t) = p.temperature_inc {
        h["temperature_inc"] = json!(t);
    }
    if p.timestamps {
        h["timestamps"] = json!(true);
    }
    h
}

pub(super) fn pass_params_of(h: &Value) -> PassParams {
    PassParams {
        threads: h["threads"].as_u64().unwrap_or(0) as usize,
        lang: h["lang"].as_str().unwrap_or("en").to_owned(),
        prompt: h["prompt"].as_str().unwrap_or_default().to_owned(),
        max_tokens: h["max_tokens"].as_i64().map(|n| n as i32),
        temperature_inc: h["temperature_inc"].as_f64().map(|x| x as f32),
        timestamps: h["timestamps"].as_bool().unwrap_or(false),
    }
}

/// The worker's first frame.
pub(super) fn hello() -> Value {
    json!({
        "op": "hello",
        "program": "idn-captions",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL,
    })
}

/// Whether `h` is a captions worker's hello in this protocol.
pub(super) fn check_hello(h: &Value) -> Result<(), String> {
    if h["op"] != "hello" {
        return Err("not IDN's captions worker (it didn't say IDN's hello)".to_owned());
    }
    match h["protocol"].as_u64() {
        Some(PROTOCOL) => Ok(()),
        p => Err(format!(
            "a captions worker of protocol {p:?} ({}); this engine speaks {PROTOCOL}",
            h["version"].as_str().unwrap_or("?")
        )),
    }
}
