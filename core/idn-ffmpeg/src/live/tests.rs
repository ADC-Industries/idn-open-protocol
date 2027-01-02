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

/// An encoder that may make 10-bit video gives the same video of an 8-bit picture as one that
/// may not, a codec that doesn't open before H.264 or not: the same first keyframe (with its
/// parameter sets: profile, size, depth), as many units, the same ones keyframes.
#[test]
fn eight_bit_pictures_go_out_as_ever() {
    let mut ff = Ffmpeg::probe_device(None);
    if ff.cpu_h264().is_none() {
        idn_common::testing::skip("ffmpeg", "no CPU H.264 encoder in this FFmpeg");
        return;
    }
    // (H.264 on the CPU alone: its first keyframe is the same bytes for the same picture. The
    // pictures after it aren't always: its threads share the rate between them as they come.)
    ff.encoders.clear();
    ff.gpu_alternatives.clear();
    ff.cpu_encoders.retain(|e| e.0 == Codec::H264);
    let (w, h) = (320, 180);
    let mut planes = one_colour(Fourcc::Shq2, w, h, [63, 102, 240]);
    for (i, v) in planes[0].data.iter_mut().enumerate() {
        *v = 16 + (i % 200) as u8;
    }
    let pic = LivePicture {
        planes: &planes,
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        fps: (25, 1),
        color: ColorConfig::default(),
    };
    let video = |codecs: Option<(Vec<Codec>, Vec<Codec>)>| {
        let mut e = LiveEncoder::new(Codec::H264, "test");
        if let Some((eight, ten)) = codecs {
            e.set_codecs(eight, ten);
        }
        let mut out: Vec<(bool, Vec<u8>)> = Vec::new();
        for i in 0..6 {
            let units = e.encode(&ff, &pic, |_| 2_000_000, i, i == 0).unwrap();
            out.extend(units.into_iter().flatten().map(|u| (u.keyframe, u.data)));
        }
        assert_eq!(e.codec(), Codec::H264);
        assert!(out.first().is_some_and(|u| u.0), "begun with a keyframe");
        let first = out[0].1.clone();
        (first, out.into_iter().map(|u| u.0).collect::<Vec<_>>())
    };
    let before = video(None);
    assert!(before == video(None), "the measure itself");
    let ten = vec![Codec::Av1, Codec::Hevc];
    assert!(before == video(Some((vec![Codec::H264], ten.clone()))));
    assert!(before == video(Some((vec![Codec::Av1, Codec::H264], ten))));
}

/// Without an encoder of 10 bits each codec for it is given up in turn, and 8-bit video goes
/// on, begun with a keyframe.
#[test]
fn ten_bits_give_way_to_eight() {
    let mut ff = Ffmpeg::probe_device(None);
    if ff.cpu_h264().is_none() {
        idn_common::testing::skip("ffmpeg", "no CPU H.264 encoder in this FFmpeg");
        return;
    }
    ff.ten.clear();
    let (w, h) = (320, 180);
    let planes = one_colour(Fourcc::Shq2, w, h, [63, 102, 240]);
    let pic = LivePicture {
        planes: &planes,
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        fps: (25, 1),
        color: ColorConfig::default(),
    };
    let mut e = LiveEncoder::new(Codec::H264, "test");
    assert!(!e.takes_ten());
    e.set_codecs(vec![Codec::H264], vec![Codec::Av1, Codec::Hevc]);
    assert!(e.takes_ten());
    let out = e
        .encode16(&ff, &pic, None, |_| 2_000_000, 0, false)
        .unwrap();
    assert!(out.is_none() && !e.takes_ten());
    let mut units = Vec::new();
    for i in 1..20 {
        let out = e.encode(&ff, &pic, |_| 2_000_000, i, false).unwrap();
        units.extend(out.into_iter().flatten());
    }
    assert!(units.first().is_some_and(|u| u.keyframe));
}

/// Pictures above 8 bits are 10-bit video in their own colours, scaled or not; in other colours
/// from then on, video that says those; and an 8-bit picture afterwards is 8-bit video again.
#[test]
fn deep_pictures_keep_their_depth_and_colours() {
    use idn_open_protocol::codec::DecoderFactory as _;
    let ff = Ffmpeg::probe();
    let can = |c: &Codec| ff.best_codec(&[*c], Depth::Sixteen).is_some() && ff.decodes_ten_bits(*c);
    let Some(codec) = [Codec::Hevc, Codec::Av1].into_iter().find(can) else {
        idn_common::testing::skip(
            "gpu-encoder",
            "no codec encoded and decoded in 10 bits here",
        );
        return;
    };
    let (w, h) = (640, 360);
    let planes = one_colour(Fourcc::Shq2, w, h, [100, 128, 128]);
    // (100.75 in 8-bit levels: no 8-bit value.)
    let deep: Vec<Plane16> = planes
        .iter()
        .map(|p| Plane16 {
            width: p.width,
            height: p.height,
            data: p.data.iter().map(|&v| u16::from(v) * 256 + 192).collect(),
        })
        .collect();
    let mut e = LiveEncoder::new(Codec::H264, "test");
    e.set_codecs(vec![Codec::H264], vec![codec]);
    let pq = ColorConfig {
        matrix: Matrix::Bt2020,
        primaries: color::Primaries::Bt2020,
        transfer: Transfer::Pq,
        ..Default::default()
    };
    let mut pts = 0;
    for (max, color) in [
        (None, pq),
        (Some((320, 180)), pq),
        (Some((320, 180)), ColorConfig::default()),
    ] {
        e.set_max(max);
        let pic = LivePicture {
            planes: &planes,
            layout: Fourcc::Shq2,
            width: w,
            height: h,
            fps: (25, 1),
            color,
        };
        let mut d = ff.open(codec).unwrap();
        assert!(d.keep_depth(true));
        let (mut shown, mut first) = (None, true);
        for _ in 0..30 {
            pts += 1;
            let out = e
                .encode16(&ff, &pic, Some(&deep), |_| 4_000_000, pts, false)
                .unwrap();
            for u in out.into_iter().flatten() {
                assert!(u.keyframe || !first, "opened again: a keyframe first");
                first = false;
                shown = d.decode(&u.data, u.keyframe, pts).unwrap().or(shown);
            }
            shown = d.poll().unwrap().or(shown);
        }
        assert_eq!(e.codec(), codec);
        let shown = shown.expect("a picture decoded");
        assert_eq!((shown.width, shown.height), max.unwrap_or((w, h)));
        assert_eq!(shown.transfer.unwrap_or_default(), color.transfer);
        let p = &shown.precise.expect("16-bit planes")[0];
        let y = p.data[p.height / 2 * p.width + p.width / 2];
        assert!(y.abs_diff(100 * 256 + 192) <= 128, "{max:?}: {y}");
    }
    if ff.cpu_h264().is_none() {
        return;
    }
    let pic = LivePicture {
        planes: &planes,
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        fps: (25, 1),
        color: ColorConfig::default(),
    };
    e.encode(&ff, &pic, |_| 4_000_000, pts + 1, false).unwrap();
    assert_eq!(e.codec(), Codec::H264);
}
