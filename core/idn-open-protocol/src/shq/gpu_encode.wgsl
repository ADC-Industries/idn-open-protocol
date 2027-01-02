
// pr: 0 cols, 1 rows, 2 blocks per MB, 3 chroma MB width, 4 chroma MB height, 5 short DC,
// 6 words per row region, 7 samples of 16 bits (else 8), 8..20 planes (offset, row bytes,
// width, height) Y Cb Cr, 20..44 the MB's blocks (plane, dx, dy).
@group(0) @binding(0) var<storage, read> pic: array<u32>;
@group(0) @binding(1) var<storage, read_write> blk: array<u32>;
@group(0) @binding(2) var<storage, read> pr: array<u32>;
// tf: 0..64 DCT basis b[u][x], 64..128 quantiser factor, 128..192 level limit (raster).
@group(0) @binding(3) var<storage, read> tf: array<f32>;
// tu: 0..64 zigzag, 64..64+64*41 AC codes (code | len << 24, sign not included),
// then DC luma (12), DC chroma (12).
@group(0) @binding(4) var<storage, read> tu: array<u32>;
@group(0) @binding(5) var<storage, read_write> rows_out: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> lens: array<u32>;
// Per macroblock: its predictors after it (Y, Cb, Cr), its size in bits or SKIPPED.
@group(0) @binding(7) var<storage, read_write> mbs: array<i32>;

const REC: u32 = 35u;
const AC0: u32 = 64u;
const DCL: u32 = 2688u;  // 64 + 64 * 41
const DCC: u32 = 2700u;

// A sample in 8-bit units: a byte, or 16 bits with their fraction (both exact in f32).
fn sample(off: u32, row: u32, x: u32, y: u32) -> f32 {
    if (pr[7] != 0u) {
        let at = off + y * row + 2u * x;
        return f32((pic[at >> 2u] >> ((at & 2u) * 8u)) & 0xffffu) * 0.00390625;
    }
    let i = off + y * row + x;
    return f32((pic[i >> 2u] >> ((i & 3u) * 8u)) & 255u);
}

fn ac_len(run: u32, a: u32) -> u32 {
    if (a <= 40u) {
        let e = tu[AC0 + run * 41u + a];
        if (e != 0u) { return (e >> 24u) + 1u; }
    }
    return 24u;
}

// One workgroup per block, one invocation per sample (then per coefficient): the same
// sums in the same order as one invocation per block did, without its three 64-entry
// arrays spilling to memory (10 ms of a 2160p picture on a Radeon 680M).
var<workgroup> ws: array<f32, 64>;
var<workgroup> wt: array<f32, 64>;
var<workgroup> wf: array<f32, 64>;
var<workgroup> wl: array<i32, 64>;
var<workgroup> w_notflat: atomic<u32>;
var<workgroup> w_any: atomic<u32>;
var<workgroup> w_bits: atomic<u32>;

@compute @workgroup_size(64, 1, 1)
fn blocks(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) j: u32) {
    let cols = pr[0];
    let nb = pr[2];
    let idx = wg.x + wg.y * 65535u;
    if (idx >= cols * pr[1] * nb) { return; }
    let mb = idx / nb;
    let b = idx % nb;
    let r = mb / cols;
    let m = mb % cols;
    let pl = pr[20u + 3u * b];
    var ox = 16u * m;
    var oy = 16u * r;
    if (pl != 0u) { ox = pr[3] * m; oy = pr[4] * r; }
    let x0 = ox + pr[21u + 3u * b];
    let y0 = oy + pr[22u + 3u * b];
    let off = pr[8u + 4u * pl];
    let row = pr[9u + 4u * pl];
    let pw = pr[10u + 4u * pl];
    let ph = pr[11u + 4u * pl];
    let base = idx * REC;
    if (x0 >= pw || y0 >= ph) {
        if (j == 0u) { blk[base] = 2u; } // outside the picture: the predictor repeated
        return;
    }
    let x = j & 7u;
    let y = j >> 3u;
    let v = sample(off, row, min(x0 + x, pw - 1u), min(y0 + y, ph - 1u));
    ws[j] = v;
    if (j == 0u) {
        atomicStore(&w_notflat, 0u);
        atomicStore(&w_any, 0u);
        atomicStore(&w_bits, 0u);
    }
    workgroupBarrier();
    if (v != ws[0]) { atomicOr(&w_notflat, 1u); }
    // The separable DCT, raster 8·v + u: this invocation's t[y][u = x], then f[v = y][u = x].
    var acc = 0.0;
    for (var k = 0u; k < 8u; k = k + 1u) {
        acc = acc + tf[8u * x + k] * ws[8u * y + k];
    }
    wt[j] = acc;
    workgroupBarrier();
    acc = 0.0;
    for (var k = 0u; k < 8u; k = k + 1u) {
        acc = acc + tf[8u * y + k] * wt[8u * k + x];
    }
    wf[j] = acc;
    workgroupBarrier();
    // This invocation's level: scan position j (1..63).
    var c = 0;
    if (j >= 1u) {
        let k = tu[j];
        let xq = wf[k] * tf[64u + k];
        let mag = min(abs(xq) + 0.5, tf[128u + k]);
        c = i32(mag);
        if (xq < 0.0) { c = -c; }
    }
    wl[j] = c;
    workgroupBarrier();
    if (c != 0) {
        // Its run: the zeros just before it (from position 1).
        var run = 0u;
        var i = j - 1u;
        loop {
            if (i == 0u || wl[i] != 0) { break; }
            run = run + 1u;
            i = i - 1u;
        }
        atomicAdd(&w_bits, ac_len(run, u32(abs(c))));
        atomicOr(&w_any, 1u);
    }
    workgroupBarrier();
    let short = pr[5] != 0u;
    if (atomicLoad(&w_notflat) == 0u) {
        if (j == 0u) {
            // (Exactly 8 times a byte; of 16 bits, their fraction to an eighth.)
            var d = u32(clamp(floor(8.0 * ws[0] + 0.5), 0.0, 2047.0));
            if (short) { d = u32(ws[0]); }
            blk[base] = 0u;
            blk[base + 1u] = d;
            blk[base + 2u] = 0u;
        }
        return;
    }
    // Levels in zigzag order, two to a word (position 0's half unused).
    if (j < 32u) {
        blk[base + 3u + j] = (u32(wl[2u * j]) & 0xffffu) | (u32(wl[2u * j + 1u]) << 16u);
    }
    if (j == 0u) {
        let any_ac = atomicLoad(&w_any) != 0u;
        let dc = wf[0];
        var d: i32;
        if (short) {
            d = i32(clamp(floor(dc / 8.0 + 0.5), 0.0, 255.0));
        } else if (any_ac || pr[7] != 0u) {
            // (Of 16 bits, a block without AC keeps its eighths too.)
            d = i32(clamp(floor(dc + 0.5), 0.0, 2047.0));
        } else {
            d = 8 * i32(clamp(floor(dc / 8.0 + 0.5), 0.0, 255.0));
        }
        blk[base] = select(0u, 1u, any_ac);
        blk[base + 1u] = u32(d);
        blk[base + 2u] = atomicLoad(&w_bits);
    }
}

// ---- rows ------------------------------------------------------------------------------

// One workgroup per macroblock row, each invocation a run of its macroblocks. A
// macroblock's DC values don't depend on the ones before it (the first block of each
// plane is in the picture), so each one's kind, mode and size come first; then the skip
// runs and every macroblock's bit offset by prefix sums over the invocations; then all
// write their codes at once, into words OR-ed together where two meet.

struct BW { acc: u32, n: u32, w: u32, base: u32 };

fn emit_word(bw: ptr<function, BW>, v: u32) {
    if (v != 0u) { atomicOr(&rows_out[(*bw).base + (*bw).w], v); }
    (*bw).w = (*bw).w + 1u;
}

// `len` (≤ 32) bits of `v`, the first sent in bit 0.
fn put(bw: ptr<function, BW>, v: u32, len: u32) {
    if (len == 0u) { return; }
    let n = (*bw).n;
    (*bw).acc = (*bw).acc | (v << n);
    let t = n + len;
    if (t >= 32u) {
        emit_word(bw, (*bw).acc);
        (*bw).acc = select(v >> (32u - n), 0u, n == 0u);
        (*bw).n = t - 32u;
    } else {
        (*bw).n = t;
    }
}

fn put_code(bw: ptr<function, BW>, e: u32) {
    put(bw, e & 0xffffffu, e >> 24u);
}

fn dc_size(diff: i32) -> u32 {
    if (diff == 0) { return 0u; }
    return 32u - countLeadingZeros(u32(abs(diff)));
}

fn dc_entry(s: u32, chroma: bool) -> u32 {
    return select(tu[DCL + s], tu[DCC + s], chroma);
}

fn dc_bits(diff: i32, chroma: bool) -> u32 {
    let s = dc_size(diff);
    return (dc_entry(s, chroma) >> 24u) + s;
}

fn write_dc(bw: ptr<function, BW>, diff: i32, chroma: bool) {
    let s = dc_size(diff);
    put_code(bw, dc_entry(s, chroma));
    if (s > 0u) {
        var v = diff;
        if (diff <= 0) { v = diff + (1 << s) - 1; }
        put(bw, u32(v) & ((1u << s) - 1u), s);
    }
}

fn skiprun_bits(n: u32) -> u32 {
    let r = n % 31u;
    var k = 0u;
    if (r != 0u) { k = 31u - countLeadingZeros(r + 1u); }
    return 5u * (n / 31u) + 2u * k + 1u;
}

fn write_skiprun(bw: ptr<function, BW>, n: u32) {
    for (var i = 0u; i < n / 31u; i = i + 1u) { put(bw, 0u, 5u); }
    let r = n % 31u;
    if (r == 0u) { put(bw, 1u, 1u); return; }
    let k = 31u - countLeadingZeros(r + 1u);
    put(bw, 0u, k);
    put(bw, 1u, 1u);
    put(bw, r - ((1u << k) - 1u), k);
}

// A block's AC codes then EOB (`0110`, sent first bit first: 6, 4 bits).
fn write_ac(bw: ptr<function, BW>, base: u32) {
    var run = 0u;
    for (var i = 1u; i < 64u; i = i + 1u) {
        let word = blk[base + 3u + i / 2u];
        let half = select(word & 0xffffu, word >> 16u, (i & 1u) == 1u);
        let l = (i32(half << 16u)) >> 16u;
        if (l == 0) { run = run + 1u; continue; }
        let a = u32(abs(l));
        var e = 0u;
        if (a <= 40u) { e = tu[AC0 + run * 41u + a]; }
        if (e != 0u) {
            let len = e >> 24u;
            put(bw, (e & 0xffffffu) | (select(0u, 1u, l < 0) << len), len + 1u);
        } else {
            // ESC (`000001`: 32, 6 bits), the run, the level + 2048 in 12 bits.
            put(bw, 32u | (run << 6u) | (u32(l + 2048) << 12u), 24u);
        }
        run = 0u;
    }
    put(bw, 6u, 4u);
}

// A macroblock's blocks: DC (outside the picture: the predictor so far, from `p`) and
// whether each has AC; `p` ends as the predictors after it.
struct Mb { d: array<i32, 8>, ac: array<bool, 8> };

fn mb_blocks(first: u32, p: ptr<function, array<i32, 4>>) -> Mb {
    var o: Mb;
    for (var b = 0u; b < pr[2]; b = b + 1u) {
        let pl = pr[20u + 3u * b];
        let base = (first + b) * REC;
        let flags = blk[base];
        if ((flags & 2u) != 0u) {
            o.d[b] = (*p)[pl];
            o.ac[b] = false;
        } else {
            o.d[b] = i32(blk[base + 1u]);
            o.ac[b] = (flags & 1u) != 0u;
        }
        (*p)[pl] = o.d[b];
    }
    return o;
}

const SKIPPED: u32 = 0x80000000u;
const RT: u32 = 256u;
var<workgroup> w_last: array<i32, 256>;
var<workgroup> w_sum: array<u32, 256>;
var<workgroup> w_total: u32;

@compute @workgroup_size(256, 1, 1)
fn rows(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) t: u32) {
    let cols = pr[0];
    let r = wg.x;
    let nb = pr[2];
    let per = (cols + RT - 1u) / RT;
    let m0 = min(t * per, cols);
    let m1 = min(m0 + per, cols);
    let init = select(1024, 128, pr[5] != 0u);
    // Each macroblock's predictors after it.
    for (var m = m0; m < m1; m = m + 1u) {
        var p = array<i32, 4>(init, init, init, init);
        _ = mb_blocks((r * cols + m) * nb, &p);
        let at = 4u * (r * cols + m);
        mbs[at] = p[0];
        mbs[at + 1u] = p[1];
        mbs[at + 2u] = p[2];
    }
    storageBarrier();
    // Each macroblock skipped (nothing new), or its size in bits (without its skip run)
    // in the cheaper mode: 1 (every block FULL) or 0 (each its own kind).
    var last = -1;
    for (var m = m0; m < m1; m = m + 1u) {
        let at = 4u * (r * cols + m);
        var preds = array<i32, 4>(init, init, init, init);
        if (m > 0u) {
            preds = array<i32, 4>(mbs[at - 4u], mbs[at - 3u], mbs[at - 2u], init);
        }
        var p = preds;
        let first = (r * cols + m) * nb;
        let o = mb_blocks(first, &p);
        var skip = true;
        for (var b = 0u; b < nb; b = b + 1u) {
            let pl = pr[20u + 3u * b];
            if (o.ac[b] || o.d[b] != preds[pl]) { skip = false; }
        }
        if (skip) {
            mbs[at + 3u] = i32(SKIPPED);
            continue;
        }
        var cost1 = 1u;
        var cost0 = 1u;
        p = preds;
        for (var b = 0u; b < nb; b = b + 1u) {
            let pl = pr[20u + 3u * b];
            let base = (first + b) * REC;
            let dcb = dc_bits(p[pl] - o.d[b], pl != 0u);
            var full = dcb + 4u;
            if (o.ac[b]) { full = dcb + blk[base + 2u] + 4u; }
            cost1 = cost1 + full;
            if (o.ac[b]) {
                cost0 = cost0 + 1u + full;
            } else if (o.d[b] == p[pl]) {
                cost0 = cost0 + 2u;
            } else {
                cost0 = cost0 + 2u + dcb;
            }
            p[pl] = o.d[b];
        }
        mbs[at + 3u] = i32(min(cost1, cost0));
        last = i32(m);
    }
    // The last macroblock before each invocation's run that isn't skipped (a max scan).
    w_last[t] = last;
    workgroupBarrier();
    for (var s = 1u; s < RT; s = s * 2u) {
        var v = w_last[t];
        if (t >= s) { v = max(v, w_last[t - s]); }
        workgroupBarrier();
        w_last[t] = v;
        workgroupBarrier();
    }
    var prev = -1;
    if (t > 0u) { prev = w_last[t - 1u]; }
    let last_all = w_last[RT - 1u];
    // This run's bits (skip runs included), then the offsets (a sum scan).
    var sum = 0u;
    var q = prev;
    for (var m = m0; m < m1; m = m + 1u) {
        let info = u32(mbs[4u * (r * cols + m) + 3u]);
        if (info == SKIPPED) { continue; }
        sum = sum + skiprun_bits(u32(i32(m) - q - 1)) + info;
        q = i32(m);
    }
    w_sum[t] = sum;
    workgroupBarrier();
    for (var s = 1u; s < RT; s = s * 2u) {
        var v = w_sum[t];
        if (t >= s) { v = v + w_sum[t - s]; }
        workgroupBarrier();
        w_sum[t] = v;
        workgroupBarrier();
    }
    let start = w_sum[t] - sum;
    // The skip run at the end of the row.
    let tail = cols - u32(last_all + 1);
    if (t == 0u) {
        var bits = w_sum[RT - 1u];
        if (tail > 0u) { bits = bits + skiprun_bits(tail); }
        w_total = bits;
    }
    let total = workgroupUniformLoad(&w_total);
    let words = (total + 31u) / 32u;
    let over = words > pr[6];
    if (t == 0u) {
        lens[r] = (total + 7u) / 8u | (select(0u, 1u, over) << 31u);
    }
    if (over) { return; }
    let base = r * pr[6];
    for (var i = t; i < words; i = i + RT) { atomicStore(&rows_out[base + i], 0u); }
    storageBarrier();
    var bw: BW;
    bw.base = base;
    bw.w = start / 32u;
    bw.n = start % 32u;
    bw.acc = 0u;
    q = prev;
    for (var m = m0; m < m1; m = m + 1u) {
        let at = 4u * (r * cols + m);
        if (u32(mbs[at + 3u]) == SKIPPED) { continue; }
        var preds = array<i32, 4>(init, init, init, init);
        if (m > 0u) {
            preds = array<i32, 4>(mbs[at - 4u], mbs[at - 3u], mbs[at - 2u], init);
        }
        var p = preds;
        let first = (r * cols + m) * nb;
        let o = mb_blocks(first, &p);
        write_skiprun(&bw, u32(i32(m) - q - 1));
        q = i32(m);
        // The mode again, as above.
        var cost1 = 1u;
        var cost0 = 1u;
        p = preds;
        for (var b = 0u; b < nb; b = b + 1u) {
            let pl = pr[20u + 3u * b];
            let base = (first + b) * REC;
            let dcb = dc_bits(p[pl] - o.d[b], pl != 0u);
            var full = dcb + 4u;
            if (o.ac[b]) { full = dcb + blk[base + 2u] + 4u; }
            cost1 = cost1 + full;
            if (o.ac[b]) {
                cost0 = cost0 + 1u + full;
            } else if (o.d[b] == p[pl]) {
                cost0 = cost0 + 2u;
            } else {
                cost0 = cost0 + 2u + dcb;
            }
            p[pl] = o.d[b];
        }
        let mode1 = cost1 <= cost0;
        put(&bw, select(0u, 1u, mode1), 1u);
        for (var b = 0u; b < nb; b = b + 1u) {
            let pl = pr[20u + 3u * b];
            let chroma = pl != 0u;
            let base = (first + b) * REC;
            if (mode1 || o.ac[b]) {
                if (!mode1) { put(&bw, 0u, 1u); }
                write_dc(&bw, preds[pl] - o.d[b], chroma);
                preds[pl] = o.d[b];
                if (o.ac[b]) { write_ac(&bw, base); } else { put(&bw, 6u, 4u); }
            } else if (o.d[b] == preds[pl]) {
                put(&bw, 1u, 2u); // REPEAT `10`
            } else {
                put(&bw, 3u, 2u); // DCONLY `11`
                write_dc(&bw, preds[pl] - o.d[b], chroma);
                preds[pl] = o.d[b];
            }
        }
    }
    if (t == 0u && tail > 0u) {
        let end = w_sum[RT - 1u];
        var tb: BW;
        tb.base = base;
        tb.w = end / 32u;
        tb.n = end % 32u;
        tb.acc = 0u;
        write_skiprun(&tb, tail);
        if (tb.n > 0u) { emit_word(&tb, tb.acc); }
    }
    if (bw.n > 0u) { emit_word(&bw, bw.acc); }
}
