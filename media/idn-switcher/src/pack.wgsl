// A 16-bit picture's planes (Y, Cb, Cr) as one buffer of P216 or P016 (gpu/mix.rs): Y, then Cb
// and Cr taking turns, rows without padding, two samples to a word. The width is even.
//
// One invocation: one word of Y and one of Cb and Cr.

struct Job {
    // Byte offsets of Y, Cb, Cr (rows and starts on whole words), one unused.
    offs: vec4<u32>,
    // Bytes from one row to the next, of each, one unused.
    rows: vec4<u32>,
    // Width, height, chroma width, chroma height.
    size: vec4<u32>,
};

@group(0) @binding(0) var<uniform> job: Job;
@group(0) @binding(1) var<storage, read> planes: array<u32>;
@group(0) @binding(2) var<storage, read_write> words: array<u32>;

fn sample_at(off: u32, row: u32, x: u32, y: u32) -> u32 {
    let two = planes[(off + y * row) / 4u + x / 2u];
    return (two >> ((x & 1u) * 16u)) & 0xFFFFu;
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    let w = job.size.x;
    if x < w / 2u && y < job.size.y {
        words[(y * w) / 2u + x] = planes[(job.offs.x + y * job.rows.x) / 4u + x];
    }
    if x < job.size.z && y < job.size.w {
        let cb = sample_at(job.offs.y, job.rows.y, x, y);
        let cr = sample_at(job.offs.z, job.rows.z, x, y);
        words[(w * job.size.y) / 2u + y * job.size.z + x] = cb | (cr << 16u);
    }
}
