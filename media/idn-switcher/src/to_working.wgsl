// A picture into the linear working space (gpu/working.rs): its planes of 8-bit or 16-bit
// Y'CbCr samples in a buffer, of any matrix, range, transfer and layout, as light in a texture of
// half floats, the colour multiplied by alpha. The sums are idn_open_protocol::color::linear's,
// whose text comes first (`to_light`, `in_primaries`, `tone_mapped`, `kept`).
//
// One invocation: one pixel.

struct Job {
    // Byte offsets of Y, Cb, Cr, A in the buffer.
    offs: vec4<u32>,
    // Bytes from one row to the next, of each.
    rows: vec4<u32>,
    // Width, height, chroma width, chroma height.
    size: vec4<u32>,
    // Pixels to a chroma sample across, down; bytes a sample; alpha: 0 none, 1 straight,
    // 2 the colour is multiplied by it, 3 a plane that doesn't count.
    form: vec4<u32>,
    // Transfer, or 3: no light, the luma as it is, 0 to 1; change of primaries; 1 tone-mapped;
    // 1 chroma interpolated.
    how: vec4<u32>,
    // From levels to R'G'B': Y' scale, black's level, Cr to R', Cb to G'.
    ka: vec4<f32>,
    // Cr to G', Cb to B', the SDR white in nits, unused.
    kb: vec4<f32>,
    // The tone map's knee and peak, unused.
    tone: vec4<f32>,
};

@group(0) @binding(0) var<uniform> job: Job;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var light: texture_storage_2d<rgba16float, write>;

// The sample (x, y) of the plane at byte `off`, in 8-bit levels.
fn level(off: u32, row: u32, x: u32, y: u32) -> f32 {
    if job.form.z == 2u {
        let i = off + y * row + 2u * x;
        return f32((src[i >> 2u] >> ((i & 2u) * 8u)) & 0xFFFFu) / 256.0;
    }
    let i = off + y * row + x;
    return f32((src[i >> 2u] >> ((i & 3u) * 8u)) & 0xFFu);
}

// A chroma plane at the pixel (x, y): the sample over it, or interpolated (a sample lies in the
// middle of the pixels it covers).
fn chroma(off: u32, row: u32, x: u32, y: u32) -> f32 {
    let last = job.size.zw - vec2<u32>(1u);
    if job.how.w == 0u {
        let c = min(vec2<u32>(x, y) / job.form.xy, last);
        return level(off, row, c.x, c.y);
    }
    let at = (vec2<f32>(f32(x), f32(y)) + vec2<f32>(0.5)) / vec2<f32>(job.form.xy) - vec2<f32>(0.5);
    let f = clamp(at, vec2<f32>(0.0), vec2<f32>(last));
    let a = vec2<u32>(floor(f));
    let b = min(a + vec2<u32>(1u), last);
    let w = f - floor(f);
    let top = mix(level(off, row, a.x, a.y), level(off, row, b.x, a.y), w.x);
    let low = mix(level(off, row, a.x, b.y), level(off, row, b.x, b.y), w.x);
    return mix(top, low, w.y);
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    if x >= job.size.x || y >= job.size.y {
        return;
    }
    let at = vec2<i32>(i32(x), i32(y));
    let l = (level(job.offs.x, job.rows.x, x, y) - job.ka.y) * job.ka.x;
    if job.how.x == 3u {
        textureStore(light, at, vec4<f32>(l, l, l, 1.0));
        return;
    }
    var alpha = 1.0;
    if job.form.w == 1u || job.form.w == 2u {
        alpha = min(level(job.offs.w, job.rows.w, x, y) / 255.0, 1.0);
        if alpha <= 0.0 {
            textureStore(light, at, vec4<f32>(0.0));
            return;
        }
    }
    let cb = chroma(job.offs.y, job.rows.y, x, y) - 128.0;
    let cr = chroma(job.offs.z, job.rows.z, x, y) - 128.0;
    var signal = vec3<f32>(l + job.ka.z * cr, l + job.ka.w * cb + job.kb.x * cr, l + job.kb.y * cb);
    if job.form.w == 2u {
        signal = signal / alpha;
    }
    var c = in_primaries(to_light(signal, job.how.x, job.kb.z), job.how.y);
    if job.how.z == 1u {
        c = tone_mapped(c, job.tone.x, job.tone.y);
    }
    textureStore(light, at, vec4<f32>(kept(c) * alpha, alpha));
}
