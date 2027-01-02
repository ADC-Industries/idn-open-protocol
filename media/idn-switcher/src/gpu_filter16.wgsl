// An input's filters on the GPU on a picture of 16-bit samples (gpu_filter.rs): one step a
// pass, from `src` into `dst`. What each step does is gpu_filter.wgsl's (the CPU's), by
// tables whose values have their fractions: a sample between two 8-bit levels gets what lies
// between their two values. Everything is in 8-bit levels here: a sample is 256 to a level.
//
// The first pass reads the picture where it lies (rows as they are, 4:2:0 or 4:2:2, with
// alpha or without); what is written is 4:2:2, rows and starts on whole words. One
// invocation: four pixels of a row, their two chroma samples.

struct Params {
    // Byte offsets of Y, Cb, Cr, A.
    src_off: vec4<u32>,
    // Bytes from one row to the next, of each.
    src_row: vec4<u32>,
    dst_off: vec4<u32>,
    dst_row: vec4<u32>,
    // Width, height, chroma width, the source's rows of chroma.
    size: vec4<u32>,
    // The step (as in gpu_filter.wgsl), whether the picture had alpha before it (else 255
    // everywhere), whether it has after it, a correction's opacity.
    how: vec4<u32>,
    // How far a scroll moves the picture: to the right (even), down.
    shift: vec4<u32>,
};

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;
@group(0) @binding(3) var<storage, read> table: array<u32>;

// A 16-bit step in 8-bit levels.
const STEP = 0.00390625;

fn level_at(off: u32, row_bytes: u32, x: u32, row: u32) -> f32 {
    let i = off + row * row_bytes + 2u * x;
    return f32((src[i >> 2u] >> ((i & 2u) * 8u)) & 0xFFFFu) * STEP;
}

fn y_at(x: u32, row: u32) -> f32 {
    return level_at(p.src_off.x, p.src_row.x, x, row);
}

// The chroma sample `c` for picture row `row` (a 4:2:0 source's serves two).
fn c_at(c: u32, row: u32) -> vec2<f32> {
    var r = row;
    if p.size.w < p.size.y {
        r = min(row >> 1u, p.size.w - 1u);
    }
    return vec2<f32>(
        level_at(p.src_off.y, p.src_row.y, c, r),
        level_at(p.src_off.z, p.src_row.z, c, r),
    );
}

// The chroma an odd pixel takes: between its sample and the next.
fn c_odd(c: u32, row: u32) -> vec2<f32> {
    let here = c_at(c, row);
    if c + 1u < p.size.z {
        return (here + c_at(c + 1u, row)) * 0.5;
    }
    return here;
}

fn a_at(x: u32, row: u32) -> f32 {
    if p.how.y == 0u {
        return 255.0;
    }
    return min(level_at(p.src_off.w, p.src_row.w, x, row), 255.0);
}

// A table word's two values.
fn two(i: u32) -> vec2<f32> {
    let v = table[i];
    return vec2<f32>(f32(v & 0xFFFFu), f32(v >> 16u)) * STEP;
}

// By a level: 256 words.
fn by_level(v: f32) -> f32 {
    let i = min(u32(v), 255u);
    let a = two(i).x;
    let b = two(min(i + 1u, 255u)).x;
    return a + (b - a) * (v - f32(i));
}

// By a chroma pair: 65536 words from `base`, `cb << 8 | cr`.
fn by_chroma(base: u32, c: vec2<f32>) -> vec2<f32> {
    let i = min(vec2<u32>(c), vec2<u32>(255u));
    let j = min(i + vec2<u32>(1u), vec2<u32>(255u));
    let f = c - vec2<f32>(i);
    let b = base + (i.x << 8u);
    let d = base + (j.x << 8u);
    let near = two(b + i.y) * (1.0 - f.y) + two(b + j.y) * f.y;
    let far = two(d + i.y) * (1.0 - f.y) + two(d + j.y) * f.y;
    return near * (1.0 - f.x) + far * f.x;
}

// By a colour, `at` counted in the table's cells along Y, Cb and Cr (`last`: the last cell of
// each; 64 of Cb and of Cr): `wide`, two words a cell with three values, else one with one.
fn by_colour(at: vec3<f32>, last: vec3<u32>, wide: bool) -> vec3<f32> {
    let i = min(vec3<u32>(at), last);
    let f = at - vec3<f32>(i);
    var sum = vec3<f32>(0.0);
    for (var k = 0u; k < 8u; k++) {
        let up = vec3<u32>(k >> 2u, (k >> 1u) & 1u, k & 1u);
        let w = select(vec3<f32>(1.0) - f, f, up == vec3<u32>(1u));
        let weight = w.x * w.y * w.z;
        if weight > 0.0 {
            let c = min(i + up, last);
            let n = (c.x << 12u) | (c.y << 6u) | c.z;
            if wide {
                sum += weight * vec3<f32>(two(2u * n), two(2u * n + 1u).x);
            } else {
                sum += weight * vec3<f32>(two(n).x, 0.0, 0.0);
            }
        }
    }
    return sum;
}

// Where a level lies among the cells of four levels each, counted from their middles.
fn cells(v: vec2<f32>) -> vec2<f32> {
    return clamp((v - vec2<f32>(1.5)) * 0.25, vec2<f32>(0.0), vec2<f32>(63.0));
}

// The LUT's Y′, Cb′ and Cr′ for a pixel.
fn lut(y: f32, c: vec2<f32>) -> vec3<f32> {
    return by_colour(vec3<f32>(y, cells(c)), vec3<u32>(255u, 63u, 63u), true);
}

// Unsharp masking: pushed away from the 3×3 mean by the table's one word (the amount × 256),
// the edges as they are.
fn sharpened(x: u32, row: u32, y: f32) -> f32 {
    if x == 0u || row == 0u || x + 1u >= p.size.x || row + 1u >= p.size.y {
        return y;
    }
    var sum = 0.0;
    for (var r = row - 1u; r <= row + 1u; r++) {
        for (var c = x - 1u; c <= x + 1u; c++) {
            sum += y_at(c, r);
        }
    }
    let amount = f32(bitcast<i32>(table[0])) * STEP;
    return clamp(y + (y - sum / 9.0) * amount, 1.0, 254.0);
}

// Pixel (x, row) after the step: its luma, a LUT's Cb′ and Cr′ for it (else 0), its alpha.
fn pixel(x: u32, row: u32) -> vec4<f32> {
    let c = x / 2u;
    let odd = (x & 1u) == 1u;
    let y = y_at(x, row);
    let a = a_at(x, row);
    switch p.how.x {
        case 0u: {
            return vec4<f32>(by_level(y), 0.0, 0.0, a * f32(p.how.w) / 255.0);
        }
        case 1u: {
            if odd {
                return vec4<f32>(lut(y, c_odd(c, row)), a);
            }
            return vec4<f32>(lut(y, c_at(c, row)), a);
        }
        case 2u: {
            var k = by_chroma(65536u, c_at(c, row)).x;
            if odd && c + 1u < p.size.z {
                k = (k + by_chroma(65536u, c_at(c + 1u, row)).x) * 0.5;
            }
            return vec4<f32>(y, 0.0, 0.0, a * k / 255.0);
        }
        case 3u: {
            let at = vec3<f32>(cells(vec2<f32>(y, 0.0)).x, cells(c_at(c, row)));
            let k = by_colour(at, vec3<u32>(63u), false).x;
            return vec4<f32>(y, 0.0, 0.0, a * k / 255.0);
        }
        case 4u: {
            return vec4<f32>(y, 0.0, 0.0, a * by_level(y) / 255.0);
        }
        case 5u: {
            return vec4<f32>(sharpened(x, row, y), 0.0, 0.0, a);
        }
        case 6u: {
            let i = row * p.size.x + x;
            let k = f32((table[i >> 2u] >> ((i & 3u) * 8u)) & 0xFFu);
            return vec4<f32>(y, 0.0, 0.0, a * k / 255.0);
        }
        case 7u: {
            let sx = (x + p.size.x - p.shift.x) % p.size.x;
            let sr = (row + p.size.y - p.shift.y) % p.size.y;
            return vec4<f32>(y_at(sx, sr), 0.0, 0.0, a_at(sx, sr));
        }
        default: {
            return vec4<f32>(y, 0.0, 0.0, a);
        }
    }
}

// Chroma sample (c, row) after a step that isn't a LUT.
fn chroma(c: u32, row: u32) -> vec2<f32> {
    switch p.how.x {
        case 0u: {
            return by_chroma(256u, c_at(c, row));
        }
        case 2u: {
            return by_chroma(0u, c_at(c, row));
        }
        case 7u: {
            let sc = (c + p.size.z - p.shift.x / 2u) % p.size.z;
            return c_at(sc, (row + p.size.y - p.shift.y) % p.size.y);
        }
        default: {
            return c_at(c, row);
        }
    }
}

// Two samples as a word.
fn word(a: f32, b: f32) -> u32 {
    let v = vec2<u32>(clamp(floor(vec2<f32>(a, b) * 256.0 + 0.5), vec2<f32>(0.0), vec2<f32>(65535.0)));
    return v.x | (v.y << 16u);
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let row = id.y;
    let x0 = id.x * 4u;
    if x0 >= p.size.x || row >= p.size.y {
        return;
    }
    var px = array<vec4<f32>, 4>();
    for (var k = 0u; k < 4u; k++) {
        if x0 + k < p.size.x {
            px[k] = pixel(x0 + k, row);
        }
    }
    var ch = array<vec2<f32>, 2>();
    for (var k = 0u; k < 2u; k++) {
        let c = x0 / 2u + k;
        if c >= p.size.z {
            break;
        }
        if p.how.x != 1u {
            ch[k] = chroma(c, row);
        } else if 2u * c + 1u < p.size.x {
            // A LUT's: the mean of its two pixels'.
            ch[k] = (px[2u * k].yz + px[2u * k + 1u].yz) * 0.5;
        } else {
            ch[k] = px[2u * k].yz;
        }
    }
    let at = (p.dst_off + row * p.dst_row) >> vec4<u32>(2u);
    dst[at.x + 2u * id.x] = word(px[0].x, px[1].x);
    if x0 + 2u < p.size.x {
        dst[at.x + 2u * id.x + 1u] = word(px[2].x, px[3].x);
    }
    dst[at.y + id.x] = word(ch[0].x, ch[1].x);
    dst[at.z + id.x] = word(ch[0].y, ch[1].y);
    if p.how.z == 1u {
        dst[at.w + 2u * id.x] = word(px[0].w, px[1].w);
        if x0 + 2u < p.size.x {
            dst[at.w + 2u * id.x + 1u] = word(px[2].w, px[3].w);
        }
    }
}
