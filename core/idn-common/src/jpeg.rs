//! A small baseline JPEG encoder (JFIF, 4:2:2, the standard's example tables) for the
//! APIs' pictures: no image library and no FFmpeg needed. From the switcher's encoder for
//! its multiview picture (`idn-switcher`'s `jpeg.rs`), taking planes or RGBA so that any
//! program can use it (the display service's thumbnails, idn-display.md §D.8).

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const Q_LUMA: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const Q_CHROMA: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];
const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

/// (code, length) by symbol, from a table's code-length counts and symbols.
fn codes(bits: &[u8; 16], vals: &[u8]) -> [(u16, u8); 256] {
    let mut out = [(0u16, 0u8); 256];
    let (mut code, mut k) = (0u16, 0usize);
    for (len, &n) in bits.iter().enumerate() {
        for _ in 0..n {
            out[vals[k] as usize] = (code, len as u8 + 1);
            code += 1;
            k += 1;
        }
        code <<= 1;
    }
    out
}

struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, code: u32, len: u32) {
        self.acc = (self.acc << len) | (code & ((1 << len) - 1));
        self.n += len;
        while self.n >= 8 {
            let b = (self.acc >> (self.n - 8)) as u8;
            self.out.push(b);
            if b == 0xff {
                self.out.push(0); // byte stuffing
            }
            self.n -= 8;
        }
        self.acc &= (1 << self.n) - 1;
    }

    fn flush(&mut self) {
        if self.n > 0 {
            self.put(0x7f, 8 - self.n); // pad with ones
        }
    }
}

/// The value's size category and its bits (JPEG's magnitude coding).
fn category(v: i32) -> (u32, u32) {
    let a = v.unsigned_abs();
    let size = 32 - a.leading_zeros();
    let bits = if v < 0 { (v - 1) as u32 } else { v as u32 };
    (size, bits & ((1u32 << size).wrapping_sub(1)))
}

/// A 2-D DCT of an 8×8 block of level-shifted samples (separable, float).
fn fdct(b: &[f32; 64]) -> [f32; 64] {
    // The cosines worked out once (64 per block before).
    static COS: std::sync::LazyLock<[[f32; 8]; 8]> = std::sync::LazyLock::new(|| {
        let mut c = [[0f32; 8]; 8];
        for (u, row) in c.iter_mut().enumerate() {
            for (x, v) in row.iter_mut().enumerate() {
                let a = if u == 0 { (0.125f32).sqrt() } else { 0.5 };
                *v = a * (((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI) / 16.0).cos();
            }
        }
        c
    });
    let c = &*COS;
    let mut tmp = [0f32; 64];
    for y in 0..8 {
        for u in 0..8 {
            tmp[y * 8 + u] = (0..8).map(|x| c[u][x] * b[y * 8 + x]).sum();
        }
    }
    let mut out = [0f32; 64];
    for v in 0..8 {
        for u in 0..8 {
            out[v * 8 + u] = (0..8).map(|y| c[v][y] * tmp[y * 8 + u]).sum();
        }
    }
    out
}

/// The matrix a picture's Y'CbCr was made with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matrix {
    /// ITU-R BT.601: SD video's, and the one JFIF means.
    Bt601,
    /// ITU-R BT.709: HD video's.
    Bt709,
    /// ITU-R BT.2020 (non-constant luminance).
    Bt2020,
}

impl Matrix {
    /// What brings its samples to JFIF's Y'CbCr (BT.601), full range and chroma around 0:
    /// what its Cb and its Cr add to Y', and what they make of Cb and of Cr. `None`: they
    /// are JFIF's.
    fn to_jfif(self) -> Option<[[f32; 2]; 3]> {
        let (kr, kb) = match self {
            Matrix::Bt601 => return None,
            Matrix::Bt709 => (0.2126f32, 0.0722f32),
            Matrix::Bt2020 => (0.2627, 0.0593),
        };
        // A Cb and a Cr of its own as R'G'B' without its Y', and that as BT.601.
        let of = |cb: f32, cr: f32| {
            let (r, b) = (2.0 * (1.0 - kr) * cr, 2.0 * (1.0 - kb) * cb);
            let g = -(kr * r + kb * b) / (1.0 - kr - kb);
            let y = 0.299 * r + 0.587 * g + 0.114 * b;
            [y, (b - y) / 1.772, (r - y) / 1.402]
        };
        let (cb, cr) = (of(1.0, 0.0), of(0.0, 1.0));
        Some([[cb[0], cr[0]], [cb[1], cr[1]], [cb[2], cr[2]]])
    }
}

/// How the chroma planes are sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampling {
    /// 4:2:2: half width, every row (`(width + 1) / 2 × height`).
    S422,
    /// 4:2:0: half width, every other row (`(width + 1) / 2 × (height + 1) / 2`), as
    /// decoded H.264/HEVC is: no chroma to make up, and a quarter fewer blocks to code.
    S420,
}

/// A picture's planes for [`encode`]: Y' (`width × height`) and Cb, Cr as `sampling`
/// says, 8 bits, as `matrix` and `limited` say.
pub struct Planes<'a> {
    pub width: usize,
    pub height: usize,
    pub y: &'a [u8],
    pub cb: &'a [u8],
    pub cr: &'a [u8],
    /// Limited range (Y' 16–235, C 16–240), as video is; else full range (JFIF's own).
    pub limited: bool,
    /// The matrix they were made with: any but JFIF's is converted to it.
    pub matrix: Matrix,
    pub sampling: Sampling,
}

/// Encodes 4:2:2 or 4:2:0 planes as a JPEG of the same size (and the same sampling) at
/// `quality` (1–100). Empty for an empty picture or planes too short for its size.
pub fn encode(f: &Planes<'_>, quality: u8) -> Vec<u8> {
    let cw = f.width.div_ceil(2);
    let s420 = f.sampling == Sampling::S420;
    let ch = if s420 { f.height.div_ceil(2) } else { f.height };
    if f.width == 0
        || f.height == 0
        || f.width > u16::MAX as usize
        || f.height > u16::MAX as usize
        || f.y.len() < f.width * f.height
        || f.cb.len() < cw * ch
        || f.cr.len() < cw * ch
    {
        return Vec::new();
    }
    let q = quality.clamp(1, 100) as u32;
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let table = |base: &[u8; 64]| -> [u8; 64] {
        let mut t = [0u8; 64];
        for (i, v) in t.iter_mut().enumerate() {
            *v = ((base[i] as u32 * scale + 50) / 100).clamp(1, 255) as u8;
        }
        t
    };
    let (ql, qc) = (table(&Q_LUMA), table(&Q_CHROMA));
    let mut out = Vec::with_capacity(f.width * f.height / 4);
    out.extend_from_slice(&[0xff, 0xd8]); // SOI
    out.extend_from_slice(&[
        0xff, 0xe0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0,
    ]);
    for (id, t) in [(0u8, &ql), (1, &qc)] {
        out.extend_from_slice(&[0xff, 0xdb, 0, 67, id]);
        out.extend(ZIGZAG.iter().map(|&z| t[z]));
    }
    // SOF0: 8-bit, three components; Y 2×1 (4:2:2) or 2×2 (4:2:0), Cb and Cr 1×1.
    let (w, h) = (f.width as u16, f.height as u16);
    out.extend_from_slice(&[0xff, 0xc0, 0, 17, 8]);
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    let ysf = if s420 { 0x22 } else { 0x21 };
    out.extend_from_slice(&[3, 1, ysf, 0, 2, 0x11, 1, 3, 0x11, 1]);
    for (class_id, bits, vals) in [
        (0x00u8, &DC_LUMA_BITS, &DC_VALS[..]),
        (0x10, &AC_LUMA_BITS, &AC_LUMA_VALS[..]),
        (0x01, &DC_CHROMA_BITS, &DC_VALS[..]),
        (0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALS[..]),
    ] {
        let len = 2 + 1 + 16 + vals.len();
        out.extend_from_slice(&[0xff, 0xc4, (len >> 8) as u8, len as u8, class_id]);
        out.extend_from_slice(bits);
        out.extend_from_slice(vals);
    }
    out.extend_from_slice(&[0xff, 0xda, 0, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);
    let (dcl, acl) = (
        codes(&DC_LUMA_BITS, &DC_VALS),
        codes(&AC_LUMA_BITS, &AC_LUMA_VALS),
    );
    let (dcc, acc) = (
        codes(&DC_CHROMA_BITS, &DC_VALS),
        codes(&AC_CHROMA_BITS, &AC_CHROMA_VALS),
    );
    let mut bits = Bits { out, acc: 0, n: 0 };
    let mut pred = [0i32; 3];
    // To JPEG's full range, level-shifted, held to 8 bits: limited range's super-white
    // and sub-black would otherwise make coefficients baseline JPEG has no codes for (DC
    // differences past size 11, AC past 10) at high qualities. A picture of another matrix
    // than JFIF's is brought to it here, sample by sample as the blocks are read (no
    // planes of its own): a viewer knows no other.
    let (black, luma_scale, chroma_scale) = if f.limited {
        (16.0, 255.0 / 219.0, 255.0 / 224.0)
    } else {
        (0.0, 1.0, 1.0)
    };
    let mix = f.matrix.to_jfif();
    let chroma_at = |i: usize| {
        let c = |plane: &[u8]| (plane[i] as f32 - 128.0) * chroma_scale;
        (c(f.cb), c(f.cr))
    };
    let luma_block = |bx: usize, by: usize| -> [f32; 64] {
        let mut b = [0f32; 64];
        for y in 0..8 {
            let row = (by + y).min(f.height - 1);
            let chroma_row = cw * if s420 { row / 2 } else { row };
            for x in 0..8 {
                let col = (bx + x).min(f.width - 1);
                let mut v = (f.y[row * f.width + col] as f32 - black) * luma_scale - 128.0;
                if let Some([of_y, ..]) = &mix {
                    let (cb, cr) = chroma_at(chroma_row + col / 2);
                    v += of_y[0] * cb + of_y[1] * cr;
                }
                b[y * 8 + x] = v.clamp(-128.0, 127.0);
            }
        }
        b
    };
    // (`which`: 0 Cb, 1 Cr.)
    let chroma_block = |bx: usize, by: usize, which: usize| -> [f32; 64] {
        let mut b = [0f32; 64];
        for y in 0..8 {
            let row = (by + y).min(ch - 1);
            for x in 0..8 {
                let (cb, cr) = chroma_at(row * cw + (bx + x).min(cw - 1));
                let v = match &mix {
                    None => [cb, cr][which],
                    Some(m) => m[1 + which][0] * cb + m[1 + which][1] * cr,
                };
                b[y * 8 + x] = v.clamp(-128.0, 127.0);
            }
        }
        b
    };
    let emit = |bits: &mut Bits,
                samples: [f32; 64],
                qt: &[u8; 64],
                pred: &mut i32,
                dc: &[(u16, u8); 256],
                ac: &[(u16, u8); 256]| {
        let d = fdct(&samples);
        let mut z = [0i32; 64];
        for (i, &n) in ZIGZAG.iter().enumerate() {
            z[i] = (d[n] / qt[n] as f32).round() as i32;
        }
        let diff = z[0] - *pred;
        *pred = z[0];
        let (s, b) = category(diff);
        let (c, l) = dc[s as usize];
        debug_assert!(l > 0, "DC size {s} has no code");
        bits.put(c as u32, l as u32);
        if s > 0 {
            bits.put(b, s);
        }
        let mut run = 0;
        for &v in &z[1..] {
            if v == 0 {
                run += 1;
                continue;
            }
            while run > 15 {
                let (c, l) = ac[0xf0];
                bits.put(c as u32, l as u32);
                run -= 16;
            }
            let (s, b) = category(v);
            let (c, l) = ac[((run << 4) | s) as usize];
            debug_assert!(l > 0, "AC run {run} size {s} has no code");
            bits.put(c as u32, l as u32);
            bits.put(b, s);
            run = 0;
        }
        if run > 0 {
            let (c, l) = ac[0x00];
            bits.put(c as u32, l as u32);
        }
    };
    // An MCU: 16×8 (4:2:2: two luma blocks) or 16×16 (4:2:0: four), then one block
    // each of Cb and Cr.
    let (fw, fh) = (f.width, f.height);
    let mcu_h = if s420 { 16 } else { 8 };
    for my in (0..fh).step_by(mcu_h) {
        for mx in (0..fw).step_by(16) {
            let [py, pcb, pcr] = &mut pred;
            for dy in (0..mcu_h).step_by(8) {
                for dx in [0, 8] {
                    emit(&mut bits, luma_block(mx + dx, my + dy), &ql, py, &dcl, &acl);
                }
            }
            let cy = if s420 { my / 2 } else { my };
            for (which, p) in [&mut *pcb, &mut *pcr].into_iter().enumerate() {
                emit(
                    &mut bits,
                    chroma_block(mx / 2, cy, which),
                    &qc,
                    p,
                    &dcc,
                    &acc,
                );
            }
        }
    }
    bits.flush();
    let mut out = bits.out;
    out.extend_from_slice(&[0xff, 0xd9]); // EOI
    out
}

/// Encodes RGBA (`width * height * 4` bytes, alpha ignored) as a JPEG at `quality`:
/// converted to full-range BT.601 Y'CbCr 4:2:0 (JFIF's), each chroma sample the mean of
/// a 2×2 block. Empty for an empty picture or too few bytes.
pub fn encode_rgba(width: usize, height: usize, rgba: &[u8], quality: u8) -> Vec<u8> {
    if width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return Vec::new();
    }
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let (mut y, mut cb, mut cr) = (
        vec![0u8; width * height],
        vec![0u8; cw * ch],
        vec![0u8; cw * ch],
    );
    let px = |x: usize, row: usize| {
        let i = (row.min(height - 1) * width + x.min(width - 1)) * 4;
        let p = &rgba[i..i + 3];
        (p[0] as f32, p[1] as f32, p[2] as f32)
    };
    for row in 0..height {
        for x in 0..width {
            let (r, g, b) = px(x, row);
            y[row * width + x] = (0.299 * r + 0.587 * g + 0.114 * b)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
    for cy in 0..ch {
        for cx in 0..cw {
            let (mut r, mut g, mut b) = (0.0, 0.0, 0.0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let p = px(cx * 2 + dx, cy * 2 + dy);
                (r, g, b) = (r + p.0 / 4.0, g + p.1 / 4.0, b + p.2 / 4.0);
            }
            cb[cy * cw + cx] = (128.0 - 0.168_736 * r - 0.331_264 * g + 0.5 * b)
                .round()
                .clamp(0.0, 255.0) as u8;
            cr[cy * cw + cx] = (128.0 + 0.5 * r - 0.418_688 * g - 0.081_312 * b)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
    encode(
        &Planes {
            width,
            height,
            y: &y,
            cb: &cb,
            cr: &cr,
            limited: false,
            matrix: Matrix::Bt601,
            sampling: Sampling::S420,
        },
        quality,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Between SOS and EOI no marker but stuffed 0xff00.
    fn well_formed(j: &[u8]) {
        assert_eq!(&j[..2], &[0xff, 0xd8]);
        assert_eq!(&j[j.len() - 2..], &[0xff, 0xd9]);
        let sos = j.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
        let data = &j[sos + 14..j.len() - 2];
        assert!(data.windows(2).all(|w| w[0] != 0xff || w[1] == 0));
    }

    #[test]
    fn planes_and_rgba_make_well_formed_jpegs() {
        let (w, h): (usize, usize) = (321, 181);
        let cw = w.div_ceil(2);
        let y: Vec<u8> = (0..w * h).map(|i| 16 + (i % 200) as u8).collect();
        let (cb, cr) = (vec![90u8; cw * h], vec![200u8; cw * h]);
        let j = encode(
            &Planes {
                width: w,
                height: h,
                y: &y,
                cb: &cb,
                cr: &cr,
                limited: true,
                matrix: Matrix::Bt709,
                sampling: Sampling::S422,
            },
            80,
        );
        well_formed(&j);
        assert!(j.len() < w * h, "{} bytes", j.len());
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 256) as u8).collect();
        let j = encode_rgba(w, h, &rgba, 100);
        well_formed(&j);
        // Too few bytes, or nothing: nothing.
        assert!(encode_rgba(w, h, &rgba[..10], 80).is_empty());
        assert!(encode_rgba(0, 0, &[], 80).is_empty());
    }

    /// The worst picture at the finest quality: luma 0/255 in a checkerboard (outside
    /// limited range) and chroma at its ends. Every value must have a code (the debug
    /// assertions), and the stream must stay free of markers.
    #[test]
    fn extremes_at_quality_100_have_codes() {
        let (w, h) = (64, 32);
        let y: Vec<u8> = (0..w * h)
            .map(|i| if (i % w + i / w) % 2 == 0 { 0 } else { 255 })
            .collect();
        let cb: Vec<u8> = (0..w / 2 * h)
            .map(|i| if i % 2 == 0 { 0 } else { 255 })
            .collect();
        let cr: Vec<u8> = (0..w / 2 * h)
            .map(|i| if i % 2 == 0 { 255 } else { 0 })
            .collect();
        for (limited, matrix) in [true, false]
            .into_iter()
            .flat_map(|l| [Matrix::Bt601, Matrix::Bt709, Matrix::Bt2020].map(|m| (l, m)))
        {
            let j = encode(
                &Planes {
                    width: w,
                    height: h,
                    y: &y,
                    cb: &cb,
                    cr: &cr,
                    limited,
                    matrix,
                    sampling: Sampling::S422,
                },
                100,
            );
            well_formed(&j);
        }
    }

    /// Both samplings decode (with an independent decoder) to the picture given: the
    /// size, and colours where they are flat.
    #[test]
    fn both_samplings_decode_to_the_picture() {
        let (w, h): (usize, usize) = (100, 60);
        let y = vec![180u8; w * h];
        for sampling in [Sampling::S422, Sampling::S420] {
            let ch = if sampling == Sampling::S420 {
                h.div_ceil(2)
            } else {
                h
            };
            let (cb, cr) = (
                vec![90u8; w.div_ceil(2) * ch],
                vec![200u8; w.div_ceil(2) * ch],
            );
            let j = encode(
                &Planes {
                    width: w,
                    height: h,
                    y: &y,
                    cb: &cb,
                    cr: &cr,
                    limited: true,
                    matrix: Matrix::Bt601,
                    sampling,
                },
                90,
            );
            well_formed(&j);
            let mut d = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(&j));
            let rgb = d.decode().unwrap();
            let info = d.info().unwrap();
            assert_eq!(
                (info.width as usize, info.height as usize),
                (w, h),
                "{sampling:?}"
            );
            // Limited-range Y'CbCr (180, 90, 200) as RGB, roughly.
            let mid = ((h / 2) * w + w / 2) * 3;
            let px = &rgb[mid..mid + 3];
            assert!(
                px[0] > 200 && px[1] < 190 && px[2] < 140,
                "{sampling:?} {px:?}"
            );
        }
        let rgba: Vec<u8> = (0..w * h).flat_map(|_| [40u8, 160, 220, 255]).collect();
        let j = encode_rgba(w, h, &rgba, 90);
        let mut d = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(&j));
        let rgb = d.decode().unwrap();
        let px = &rgb[..3];
        assert!(
            px[0].abs_diff(40) < 8 && px[1].abs_diff(160) < 8 && px[2].abs_diff(220) < 8,
            "{px:?}"
        );
    }

    /// A picture's colours come out of a viewer (BT.601, full range: all it knows) as they
    /// were, whatever matrix and range its planes have. (BT.709 planes were stored as they
    /// are: 204, 34, 34 was shown as 188, 15, 36.)
    #[test]
    fn colours_are_kept_from_every_matrix_and_range() {
        let (w, h) = (32usize, 32usize);
        for (matrix, kr, kb) in [
            (Matrix::Bt601, 0.299f32, 0.114f32),
            (Matrix::Bt709, 0.2126, 0.0722),
            (Matrix::Bt2020, 0.2627, 0.0593),
        ] {
            for (limited, sampling, rgb) in [true, false].into_iter().flat_map(|l| {
                [Sampling::S422, Sampling::S420]
                    .into_iter()
                    .flat_map(move |s| {
                        [[204u8, 34, 34], [34, 204, 34], [128, 128, 128]].map(|c| (l, s, c))
                    })
            }) {
                let [r, g, b] = rgb.map(|v| f32::from(v) / 255.0);
                let y = kr * r + (1.0 - kr - kb) * g + kb * b;
                let (cb, cr) = ((b - y) / (2.0 * (1.0 - kb)), (r - y) / (2.0 * (1.0 - kr)));
                let (y, c) = if limited {
                    (16.0 + 219.0 * y, 224.0)
                } else {
                    (255.0 * y, 255.0)
                };
                let [y, cb, cr] = [y, 128.0 + c * cb, 128.0 + c * cr].map(|v| v.round() as u8);
                let j = encode(
                    &Planes {
                        width: w,
                        height: h,
                        y: &vec![y; w * h],
                        cb: &vec![cb; w / 2 * h],
                        cr: &vec![cr; w / 2 * h],
                        limited,
                        matrix,
                        sampling,
                    },
                    95,
                );
                let mut d = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(&j));
                let shown = d.decode().unwrap();
                // (The others' colours are further from an 8-bit limited sample.)
                let off = if matrix == Matrix::Bt709 { 2 } else { 3 };
                let mid = (h / 2 * w + w / 2) * 3;
                let px = &shown[mid..mid + 3];
                assert!(
                    px.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= off),
                    "{matrix:?} limited {limited} {sampling:?}: {rgb:?} shown as {px:?}"
                );
            }
        }
    }
}
