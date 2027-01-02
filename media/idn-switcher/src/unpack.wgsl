// One buffer of P216 or P016 (gpu/unpack.rs) as a 16-bit picture's planes (Y, Cb, Cr): what
// pack.wgsl does, the other way round. Y, then Cb and Cr taking turns, rows without padding, two
// samples to a word. The width is even.
//
// One invocation: one word of Y, and one of Cb and of Cr (the last of a row may be half one).

struct Job {
    // Byte offsets of Y, Cb, Cr (rows and starts on whole words), one unused.
    offs: vec4<u32>,
    // Bytes from one row to the next, of each, one unused.
    rows: vec4<u32>,
    // Width, height, chroma width, chroma height.
    size: vec4<u32>,
};

@group(0) @binding(0) var<uniform> job: Job;
@group(0) @binding(1) var<storage, read> words: array<u32>;
@group(0) @binding(2) var<storage, read_write> planes: array<u32>;

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    let w = job.size.x;
    let cw = job.size.z;
    if x < w / 2u && y < job.size.y {
        planes[(job.offs.x + y * job.rows.x) / 4u + x] = words[(y * w) / 2u + x];
    }
    if 2u * x < cw && y < job.size.w {
        // (A pair of chroma to a word.)
        let at = (w * job.size.y) / 2u + y * cw + 2u * x;
        let a = words[at];
        var b = 0u;
        if 2u * x + 1u < cw {
            b = words[at + 1u];
        }
        planes[(job.offs.y + y * job.rows.y) / 4u + x] = (a & 0xFFFFu) | (b << 16u);
        planes[(job.offs.z + y * job.rows.z) / 4u + x] = (a >> 16u) | (b & 0xFFFF0000u);
    }
}
