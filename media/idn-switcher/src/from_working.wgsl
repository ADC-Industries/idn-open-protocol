// A picture made from the linear working space (gpu/working.rs): light in a texture of half
// floats, the colour multiplied by alpha, as planes of Y'CbCr samples in a buffer, 8-bit ones
// dithered or 16-bit ones, in any matrix, range, transfer and layout. The sums are
// idn_open_protocol::color::linear's, whose text comes first (`from_light`, `in_primaries`,
// `tone_mapped`, `threshold`).
//
// One invocation: 8 pixels of a row, and on the first row of each chroma sample that part of the
// chroma, so that each word of the buffer is written once. A row's last word is filled with
// zeros. (Rows and planes start on whole words.)

struct Job {
    // Byte offsets of Y, Cb, Cr, A in the buffer.
    offs: vec4<u32>,
    // Bytes from one row to the next, of each.
    rows: vec4<u32>,
    // Width, height, chroma width, chroma height.
    size: vec4<u32>,
    // Pixels to a chroma sample across, down; bytes a sample; alpha: 0 none, 1 straight,
    // 2 the colour is multiplied by it, 3 a plane that doesn't count (written opaque).
    form: vec4<u32>,
    // Transfer; change of primaries; 1 tone-mapped; unused.
    how: vec4<u32>,
    // Luma's weights of R', G', B'; black's level.
    ka: vec4<f32>,
    // Levels luma spans, levels chroma spans, the SDR white in nits, unused.
    kb: vec4<f32>,
    // The tone map's knee and peak, unused.
    tone: vec4<f32>,
};

@group(0) @binding(0) var<uniform> job: Job;
@group(0) @binding(1) var light: texture_2d<f32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;

// The samples to write next.
var<private> held: array<u32, 8>;

// The pixel's Y', Cb and Cr in levels, not rounded, and its alpha.
fn made(x: u32, y: u32) -> vec4<f32> {
    let p = textureLoad(light, vec2<i32>(i32(x), i32(y)), 0);
    var c = p.rgb;
    var alpha = 1.0;
    if job.form.w == 1u || job.form.w == 2u {
        alpha = clamp(p.a, 0.0, 1.0);
        c = select(vec3<f32>(0.0), c / p.a, p.a > 0.0);
    }
    c = in_primaries(c, job.how.y);
    if job.how.z == 1u {
        c = tone_mapped(c, job.tone.x, job.tone.y);
    }
    var e = from_light(c, job.how.x, job.kb.z);
    if job.form.w == 2u {
        e = e * alpha;
    }
    let l = dot(job.ka.xyz, e);
    let cb = (e.z - l) / (2.0 * (1.0 - job.ka.z));
    let cr = (e.x - l) / (2.0 * (1.0 - job.ka.x));
    return vec4<f32>(job.ka.w + job.kb.x * l, 128.0 + job.kb.y * cb, 128.0 + job.kb.y * cr, alpha);
}

// A level as the sample (x, y) of its plane.
fn sample_of(level: f32, x: u32, y: u32) -> u32 {
    if job.form.z == 2u {
        return u32(clamp(round(level * 256.0), 0.0, 65535.0));
    }
    return u32(clamp(floor(level + threshold(x, y)), 0.0, 255.0));
}

// Writes the first `count` held samples into the plane at byte `off`, from its sample
// (`x0`, `y`), `x0` a multiple of 4.
fn put(off: u32, row: u32, x0: u32, y: u32, count: u32) {
    let bytes = job.form.z;
    let at = (off + y * row + x0 * bytes) >> 2u;
    let per = 4u / bytes;
    for (var w = 0u; w * per < count; w++) {
        var word = 0u;
        for (var b = 0u; b < per; b++) {
            let k = w * per + b;
            if k < count {
                word |= held[k] << (b * 8u * bytes);
            }
        }
        dst[at + w] = word;
    }
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let x0 = id.x * 8u;
    let y = id.y;
    if x0 >= job.size.x || y >= job.size.y {
        return;
    }
    let count = min(8u, job.size.x - x0);
    let sx = job.form.x;
    let sy = job.form.y;
    let first = y % sy == 0u;
    // Cb and Cr by their pixels' alpha, and the alpha, for each chroma sample.
    var sums: array<vec3<f32>, 8>;
    var alphas: array<f32, 8>;
    for (var i = 0u; i < count; i++) {
        let p = made(x0 + i, y);
        held[i] = sample_of(p.x, x0 + i, y);
        alphas[i] = p.w;
        sums[i / sx] += vec3<f32>(p.y * p.w, p.z * p.w, p.w);
    }
    put(job.offs.x, job.rows.x, x0, y, count);
    if job.form.w != 0u {
        let full = 255.0 * select(1.0, 256.0, job.form.z == 2u);
        for (var i = 0u; i < count; i++) {
            held[i] = u32(round(alphas[i] * full));
        }
        put(job.offs.w, job.rows.w, x0, y, count);
    }
    if !first {
        return;
    }
    if sy == 2u && y + 1u < job.size.y {
        for (var i = 0u; i < count; i++) {
            let p = made(x0 + i, y + 1u);
            sums[i / sx] += vec3<f32>(p.y * p.w, p.z * p.w, p.w);
        }
    }
    let c0 = x0 / sx;
    let cy = y / sy;
    let some = (count + sx - 1u) / sx;
    for (var plane = 0u; plane < 2u; plane++) {
        for (var c = 0u; c < some; c++) {
            let s = sums[c];
            let sum = select(s.y, s.x, plane == 0u);
            let mean = select(128.0, sum / s.z, s.z > 0.0);
            held[c] = sample_of(mean, c0 + c, cy);
        }
        if plane == 0u {
            put(job.offs.y, job.rows.y, c0, cy, some);
        } else {
            put(job.offs.z, job.rows.z, c0, cy, some);
        }
    }
}
