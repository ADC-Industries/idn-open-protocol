use super::*;
use idn_open_protocol::color::{self, Matrix, Transfer};

/// A `w` × `h` picture of one colour in `layout`.
fn one_colour(layout: Fourcc, w: usize, h: usize, ycbcr: [u8; 3]) -> Vec<Plane> {
    layout
        .plane_sizes(w, h)
        .into_iter()
        .zip(ycbcr.into_iter().chain([255]))
        .map(|((width, height), v)| Plane {
            width,
            height,
            data: vec![v; width * height],
        })
        .collect()
}

fn near(planes: &[Plane], want: [u8; 3], what: &str) {
    for (p, want) in planes.iter().zip(want) {
        assert!(
            p.data.iter().all(|v| v.abs_diff(want) <= 2),
            "{what}: {} for {want}",
            p.data[0]
        );
    }
}

/// Pictures in other colours come out as BT.709 SDR's: BT.601 red as BT.709's red, a full
/// range picture limited, and HDR's white as white.
#[test]
fn other_colours_are_made_bt709() {
    let (w, h) = (64, 36);
    let red = [63, 102, 240];
    let bt601 = ColorConfig {
        matrix: Matrix::Bt601,
        ..Default::default()
    };
    for layout in [Fourcc::Shq2, Fourcc::Shq7, Fourcc::Shq0, Fourcc::Shq4] {
        let p = one_colour(layout, w, h, [81, 90, 240]);
        let got = to_bt709(&p, w, h, layout, &bt601);
        assert_eq!(got.len(), p.len(), "{layout:?}");
        near(&got, red, &format!("{layout:?}"));
    }
    let full = ColorConfig {
        limited: false,
        ..Default::default()
    };
    let p = one_colour(Fourcc::Shq2, w, h, [255, 128, 128]);
    near(
        &to_bt709(&p, w, h, Fourcc::Shq2, &full),
        [235, 128, 128],
        "full range white",
    );
    for (transfer, y) in [(Transfer::Pq, 143), (Transfer::Hlg, 180)] {
        let hdr = ColorConfig {
            matrix: Matrix::Bt2020,
            primaries: color::Primaries::Bt2020,
            transfer,
            ..Default::default()
        };
        // (Reference white, 203 nits: 58 % of PQ's range, 75 % of HLG's.)
        let p = one_colour(Fourcc::Shq2, w, h, [y, 128, 128]);
        let got = to_bt709(&p, w, h, Fourcc::Shq2, &hdr);
        assert!(got[0].data[0] >= 228, "{transfer:?}: {}", got[0].data[0]);
        assert!(got[1].data[0].abs_diff(128) <= 2, "{transfer:?}");
    }
}

/// What the encoder is given is BT.709's red for a BT.601 source's, scaled or not: seen in
/// what a decoder makes of its video.
#[test]
fn a_bt601_source_is_encoded_as_bt709() {
    use idn_open_protocol::codec::DecoderFactory as _;
    let ff = Ffmpeg::probe_device(None);
    if ff.cpu_h264().is_none() {
        idn_common::testing::skip("ffmpeg", "no CPU H.264 encoder in this FFmpeg");
        return;
    }
    let (w, h) = (320, 180);
    let planes = one_colour(Fourcc::Shq2, w, h, [81, 90, 240]);
    let pic = LivePicture {
        planes: &planes,
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        fps: (25, 1),
        color: ColorConfig {
            matrix: Matrix::Bt601,
            ..Default::default()
        },
    };
    for max in [None, Some((160, 90))] {
        let mut e = LiveEncoder::new(Codec::H264, "test");
        e.set_max(max);
        let mut d = ff.open(Codec::H264).unwrap();
        let mut shown = None;
        for i in 0..20 {
            let out = e.encode(&ff, &pic, |_| 2_000_000, i, i == 0).unwrap();
            for u in out.into_iter().flatten() {
                let key = u.keyframe;
                let got = d.decode(&crate::h264::with_params(u), key, i).unwrap();
                shown = got.or(shown);
            }
            shown = d.poll().unwrap().or(shown);
        }
        let shown = shown.expect("a picture decoded");
        let p = &shown.planes[0];
        let y = p.data[p.height / 2 * p.width + p.width / 2];
        assert!(y.abs_diff(63) <= 4, "{max:?}: luma {y}, BT.601's red is 81");
    }
}
