// The program mixed in linear light (gpu/mix.rs): what compose.wgsl does on the samples, done
// here on the light of whole pixels. Each picture comes as light in a texture, the colour
// multiplied by its alpha (gpu/working.rs), and so does the mix go on: one, for every picture
// made from it. The two tables are compose.wgsl's, filled in the same way.
//
// One invocation: one pixel.

struct Globals {
    // Program width, height; two not used here.
    size: vec4<u32>,
    // (Not used here.)
    strides: vec4<u32>,
    // Transition: kind (0 none, 1 mix, 2 wipe, 3 fade, 4 luma wipe, 5 zoom), wipe direction
    // (0 left, 1 right, 2 down, 3 up, 4 circle; a luma wipe: 1 inverted), soft edge, position.
    trans: vec4<f32>,
    // Fade-to-black level; whether the preview layer is there; whether a stinger's clip
    // (layer 2) goes over the bus.
    misc: vec4<f32>,
    // A zoom's rectangle in the program: x, y, width, height.
    zoom: vec4<f32>,
};

struct Layer {
    // Where the picture goes: x, y, width, height (program pixels).
    rect: vec4<f32>,
    // Its part shown: x0, y0, x1, y1 (fractions).
    crop: vec4<f32>,
    // Its size: width, height, chroma width, has alpha.
    size: vec4<u32>,
    // (Not used here, nor the next two.)
    offs: vec4<u32>,
    brect: vec4<f32>,
    bcol: vec4<f32>,
    // Two not used here; 1 when the picture is shown at its own size, whole; one not used.
    par: vec4<f32>,
};

@group(0) @binding(0) var<uniform> g: Globals;
@group(0) @binding(1) var<uniform> layers: array<Layer, 3>;
// The program's picture, the preview's, and a luma wipe's pattern (its levels) or a stinger's
// clip.
@group(0) @binding(2) var program: texture_2d<f32>;
@group(0) @binding(3) var preview: texture_2d<f32>;
@group(0) @binding(4) var material: texture_2d<f32>;
@group(0) @binding(5) var mixed: texture_storage_2d<rgba16float, write>;

const BLACK: vec4<f32> = vec4<f32>(0.0, 0.0, 0.0, 1.0);
// A half float's largest number.
const MOST: f32 = 65504.0;

// (`taps`, `tap_index` and `tap_weight` come first, from
// idn_open_protocol::scale::TAPS_WGSL.)

// Layer `slot`'s picture at its pixel (x, y).
fn texel(slot: u32, x: u32, y: u32) -> vec4<f32> {
    let at = vec2<i32>(i32(x), i32(y));
    var v: vec4<f32>;
    switch slot {
        case 0u: { v = textureLoad(program, at, 0); }
        case 1u: { v = textureLoad(preview, at, 0); }
        default: { v = textureLoad(material, at, 0); }
    }
    return v;
}

// Layer `slot`'s picture scaled: its middle at `at`, covering `per` of its pixels each way. The
// two around it, or below half size the mean of all it covers.
fn scaled(slot: u32, at: vec2<f32>, per: vec2<f32>) -> vec4<f32> {
    let size = layers[slot].size.xy;
    let f = clamp(at, vec2<f32>(0.0), vec2<f32>(size) - vec2<f32>(1.0));
    let tx = taps(f.x, per.x, size.x);
    let ty = taps(f.y, per.y, size.y);
    var sum = vec4<f32>(0.0);
    var total = 0.0;
    for (var j = 0u; j < ty.count; j++) {
        let wy = tap_weight(ty, j);
        if wy <= 0.0 {
            continue;
        }
        let row = tap_index(ty, j);
        var across = vec4<f32>(0.0);
        var weights = 0.0;
        for (var i = 0u; i < tx.count; i++) {
            let wx = tap_weight(tx, i);
            if wx > 0.0 {
                across += texel(slot, tap_index(tx, i), row) * wx;
                weights += wx;
            }
        }
        sum += across * wy;
        total += weights * wy;
    }
    return sum / total;
}

fn inside(l: Layer, x: u32, y: u32) -> bool {
    let p = vec2<f32>(f32(x), f32(y));
    return all(p >= l.rect.xy) && all(p < l.rect.xy + l.rect.zw);
}

// Layer `slot` at the program's pixel (x, y), which is inside it.
fn layer_at(slot: u32, x: u32, y: u32) -> vec4<f32> {
    let l = layers[slot];
    let i = x - u32(l.rect.x);
    let j = y - u32(l.rect.y);
    if l.par.z > 0.5 {
        return texel(slot, i, j);
    }
    let size = vec2<f32>(l.size.xy);
    let per = (l.crop.zw - l.crop.xy) * size / l.rect.zw;
    let middle = vec2<f32>(f32(i), f32(j)) + vec2<f32>(0.5);
    return scaled(slot, l.crop.xy * size + middle * per - vec2<f32>(0.5), per);
}

// A bus (program, preview): its picture, black around it.
fn bus(slot: u32, x: u32, y: u32) -> vec4<f32> {
    if !inside(layers[slot], x, y) {
        return BLACK;
    }
    return layer_at(slot, x, y);
}

// A zoom's preview at the program's pixel (x, y): the bus picture, bars and all, made as small
// as the zoom's rectangle, scaled once from the picture itself. Its bars are black, or clear
// for one with alpha. Where a pixel is partly bar, that much of it is.
fn zoomed(x: u32, y: u32) -> vec4<f32> {
    let l = layers[1];
    // Pixels of the whole bus to one here, and where this one's middle is in it.
    let per = vec2<f32>(g.size.xy) / g.zoom.zw;
    let at = (vec2<f32>(f32(x), f32(y)) + vec2<f32>(0.5) - g.zoom.xy) * per;
    let low = max(at - per * 0.5, l.rect.xy);
    let high = min(at + per * 0.5, l.rect.xy + l.rect.zw);
    let share = clamp((high - low) / per, vec2<f32>(0.0), vec2<f32>(1.0));
    var v = vec4<f32>(0.0);
    if share.x > 0.0 && share.y > 0.0 {
        let size = vec2<f32>(l.size.xy);
        let own = (l.crop.zw - l.crop.xy) * size / l.rect.zw;
        let middle = l.crop.xy * size + (at - l.rect.xy) * own - vec2<f32>(0.5);
        v = scaled(1u, middle, own * per) * (share.x * share.y);
    }
    if l.size.w == 0u {
        v.a = 1.0;
    }
    return v;
}

fn over(top: vec4<f32>, below: vec4<f32>) -> vec4<f32> {
    return top + below * (1.0 - clamp(top.a, 0.0, 1.0));
}

// How much of the new picture shows at place `s` (0 to 1 along the wipe) at position `t`.
fn wipe_weight(s: f32, t: f32, soft: f32) -> f32 {
    if soft > 0.0 {
        return clamp((t * (1.0 + soft) - s) / soft, 0.0, 1.0);
    }
    return select(0.0, 1.0, s < t);
}

// How much of the preview shows at the pixel (x, y), in a mix or a wipe of `kind`.
fn weight(kind: u32, x: u32, y: u32, t: f32) -> f32 {
    if kind == 1u {
        return t;
    }
    let soft = g.trans.z;
    if kind == 4u {
        // The pattern's level against the position.
        var level = 0.0;
        if inside(layers[2], x, y) {
            level = clamp(layer_at(2u, x, y).x, 0.0, 1.0);
        }
        if g.trans.y > 0.5 {
            level = 1.0 - level;
        }
        return wipe_weight(level, t, soft);
    }
    let size = vec2<f32>(g.size.xy);
    let at = vec2<f32>(f32(x), f32(y)) + vec2<f32>(0.5);
    var s: f32;
    switch u32(g.trans.y) {
        case 0u: { s = at.x / size.x; }
        case 1u: { s = 1.0 - at.x / size.x; }
        case 2u: { s = at.y / size.y; }
        case 3u: { s = 1.0 - at.y / size.y; }
        default: { s = length(at - size * 0.5) / (length(size) * 0.5); }
    }
    return wipe_weight(s, t, soft);
}

// The program bus with its transition.
fn blended(x: u32, y: u32) -> vec4<f32> {
    let kind = u32(g.trans.x);
    let t = g.trans.w;
    if kind == 0u || g.misc.y < 0.5 || t <= 0.0 {
        return bus(0u, x, y);
    }
    if t >= 1.0 {
        return bus(1u, x, y);
    }
    if kind == 5u {
        let p = vec2<f32>(f32(x), f32(y));
        if all(p >= g.zoom.xy) && all(p < g.zoom.xy + g.zoom.zw) {
            return over(zoomed(x, y), bus(0u, x, y));
        }
        return bus(0u, x, y);
    }
    if kind == 3u {
        if t < 0.5 {
            return bus(0u, x, y) * (1.0 - 2.0 * t);
        }
        return bus(1u, x, y) * (2.0 * t - 1.0);
    }
    let w = weight(kind, x, y, t);
    if w <= 0.0 {
        return bus(0u, x, y);
    }
    if w >= 1.0 {
        return bus(1u, x, y);
    }
    return mix(bus(0u, x, y), bus(1u, x, y), w);
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    if x >= g.size.x || y >= g.size.y {
        return;
    }
    var v = blended(x, y);
    // A stinger's clip over it. Around a clip that isn't the program's shape: black, or
    // nothing when it has alpha.
    if g.misc.z > 0.5 {
        let l = layers[2];
        if inside(l, x, y) {
            v = over(layer_at(2u, x, y), v);
        } else if l.size.w == 0u {
            v = BLACK;
        }
    }
    let c = v.rgb * (1.0 - clamp(g.misc.x, 0.0, 1.0));
    let at = vec2<i32>(i32(x), i32(y));
    textureStore(mixed, at, vec4<f32>(clamp(c, vec3<f32>(-MOST), vec3<f32>(MOST)), 1.0));
}
