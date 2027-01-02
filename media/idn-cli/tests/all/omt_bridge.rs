//! The bridge (§O.5) both ways, as the Node runs it: an IDN source through `idn-omt send`
//! to an OMT receiver, and an OMT source through `idn-omt recv` to an IDN receiver.

use crate::common;
use common::idn;

use idn_omt::vmx::to_uyvy;
use idn_omt::{Event, Receiver, Sender, SenderConfig};
use idn_open_protocol::api::AudioOptions;
use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig, VideoFrame,
};
use idn_open_protocol::color::AlphaMode;
use idn_open_protocol::input::{Input, InputConfig, InputEvent, weave_fields};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Kill(std::process::Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `idn omt send` of the IDN source on `port` of this machine, and its OMT port.
fn omt_send(port: u16) -> (Kill, u16) {
    let mut prog = Kill(
        idn("omt")
            .args([
                "send",
                &format!("127.0.0.1:{port}"),
                "--name",
                "Bridged out",
            ])
            .args(["--no-node", "--seconds", "20"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // Its OMT port, from what it says.
    let err = BufReader::new(prog.0.stderr.take().unwrap());
    let mut lines = err.lines().map_while(Result::ok);
    let port: u16 = lines
        .find_map(|l| {
            l.split("(port ")
                .nth(1)
                .and_then(|p| p.trim_end_matches(')').parse().ok())
        })
        .expect("the OMT port");
    std::thread::spawn(move || for _ in lines {});
    (prog, port)
}

#[test]
fn an_idn_source_goes_out_as_omt() {
    let p = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&p, OutputConfig::new("Bridge test")).unwrap();
    let (_prog, port) = omt_send(out.port());
    let rx = Receiver::start(&format!("127.0.0.1:{port}"), true).unwrap();
    let rgba: std::sync::Arc<[u8]> = vec![200u8; 640 * 360 * 4].into();
    let end = Instant::now() + Duration::from_secs(15);
    let (mut v, mut a) = (0, 0);
    while Instant::now() < end && (v < 5 || a < 3) {
        let _ = out.send(VideoFrame::rgba(640, 360, rgba.clone(), AlphaMode::Opaque));
        let _ = out.send_audio(
            AudioBlock::new(48000, vec![vec![0.5; 1600]; 2]),
            AudioOptions::default(),
        );
        while let Some(e) = rx.recv(Duration::from_millis(30)) {
            match e {
                Event::Video(p) => {
                    assert_eq!((p.width, p.height, p.interlaced), (640, 360, false));
                    // BT.709 as every IDN picture that says nothing else, small or not.
                    assert_eq!(p.color_space, 709);
                    v += 1;
                }
                Event::Audio { channels, .. } => {
                    assert!((channels[0][5] - 0.5).abs() < 1e-6);
                    a += 1;
                }
                _ => {}
            }
        }
    }
    assert!(v >= 5 && a >= 3, "video {v}, audio {a}");
    // The OMT receiver's tally reaches the IDN source.
    rx.set_tally(true, false);
    let end = Instant::now() + Duration::from_secs(5);
    while out.tally() != (true, false) && Instant::now() < end {
        let _ = out.send(VideoFrame::rgba(640, 360, rgba.clone(), AlphaMode::Opaque));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(out.tally(), (true, false));
}

#[test]
fn an_omt_source_comes_in_as_idn() {
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Bridge in")
    })
    .unwrap();
    let name = format!("Bridged in {}", std::process::id());
    let _prog = Kill(
        idn("omt")
            .args(["recv", &format!("127.0.0.1:{}", tx.port()), "--name", &name])
            .args(["--no-node", "--seconds", "20"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let host = idn_open_protocol::discovery::hostname();
    let input = Input::open(InputConfig::new(&format!("{host} ({name})"))).unwrap();
    let (w, h) = (640usize, 360usize);
    let y: Vec<u8> = (0..w * h).map(|i| 16 + ((i % w) * 200 / w) as u8).collect();
    let (cb, cr) = (vec![128u8; w * h / 2], vec![128u8; w * h / 2]);
    let plane = |data: &[u8], pw: usize| idn_open_protocol::shq::Plane {
        width: pw,
        height: h,
        data: data.to_vec(),
    };
    let planes = [plane(&y, w), plane(&cb, w / 2), plane(&cr, w / 2)];
    let end = Instant::now() + Duration::from_secs(15);
    let (mut v, mut a) = (0, 0);
    let mut k = 0;
    while Instant::now() < end && (v < 5 || a < 3) {
        let mut uyvy = to_uyvy(idn_open_protocol::shq::Fourcc::Shq2, &planes, None, w, h);
        tx.send_video(&mut uyvy, w, h, (30, 1), false, false, k * 333_333)
            .unwrap();
        tx.send_audio(&[vec![0.25; 1600], vec![0.25; 1600]], 48000, k * 333_333);
        k += 1;
        while let Some(e) = input.recv(Duration::from_millis(30)) {
            match e {
                InputEvent::Video(p) => {
                    assert_eq!((p.picture.width, p.picture.height), (w, h));
                    let row = &p.picture.planes[0].data;
                    assert!(
                        (row[w - 1] as i32 - y[w - 1] as i32).abs() <= 16,
                        "{} vs {}",
                        row[w - 1],
                        y[w - 1]
                    );
                    v += 1;
                }
                InputEvent::Audio(au) => {
                    assert!((au.channels[0][3] - 0.25).abs() < 1e-3);
                    a += 1;
                }
                _ => {}
            }
        }
    }
    assert!(v >= 5 && a >= 3, "video {v}, audio {a}");
    // The IDN receiver's tally reaches the OMT source.
    input.set_tally(true, true);
    idn_common::testing::wait_until(Duration::from_secs(5), || tx.tally() == (true, true));
    assert_eq!(tx.tally(), (true, true));
}

/// Two woven fields, 4:2:2: the even lines dark (the first field), the odd ones bright.
fn woven(w: usize, h: usize) -> Vec<Plane> {
    let chroma = Plane {
        width: w / 2,
        height: h,
        data: vec![128; w / 2 * h],
    };
    let luma = Plane {
        width: w,
        height: h,
        data: (0..w * h).map(|i| line_luma(i / w)).collect(),
    };
    vec![luma, chroma.clone(), chroma]
}

fn line_luma(line: usize) -> u8 {
    if line.is_multiple_of(2) { 60 } else { 180 }
}

/// `luma` is [`woven`]'s, every line its own field's.
fn assert_woven(luma: &[u8], w: usize) {
    for (line, row) in luma.chunks(w).enumerate() {
        let (got, want) = (row[w / 2], line_luma(line));
        assert!(got.abs_diff(want) <= 12, "line {line}: {got}, not {want}");
    }
}

/// An interlaced IDN source, sent field by field, goes out as whole interlaced frames (each
/// field went as a progressive picture of half the height).
#[test]
fn an_interlaced_idn_source_goes_out_whole() {
    let p = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&p, OutputConfig::new("Bridge fields")).unwrap();
    out.set_interlaced(true);
    let (_prog, port) = omt_send(out.port());
    let rx = Receiver::start(&format!("127.0.0.1:{port}"), false).unwrap();
    let (w, h) = (640usize, 360usize);
    let planes = Arc::new(woven(w, h));
    let end = Instant::now() + Duration::from_secs(15);
    let mut v = 0;
    while Instant::now() < end && v < 5 {
        let _ = out.send_planes(PlanarFrame {
            layout: Fourcc::Shq2,
            width: w,
            height: h,
            planes: planes.clone(),
            timestamp: None,
            timecode: None,
            own_clock: false,
            audio: None,
            coded: None,
            color: None,
        });
        while let Some(e) = rx.recv(Duration::from_millis(30)) {
            let Event::Video(p) = e else { continue };
            assert_eq!((p.width, p.height, p.interlaced), (w, h, true));
            assert_eq!((p.rate, p.color_space), ((30_000, 1_001), 709));
            let (y, _, _, _) = idn_omt::vmx::uyvy_to_planes(&p.uyvy, w, h, false);
            assert_woven(&y, w);
            v += 1;
        }
    }
    assert!(v >= 5, "{v} pictures");
}

/// An interlaced OMT source comes in as an interlaced IDN one: its two fields, one after
/// the other (its woven frames went as progressive pictures).
#[test]
fn an_interlaced_omt_source_comes_in_as_fields() {
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Bridge fields in")
    })
    .unwrap();
    let name = format!("Bridged fields {}", std::process::id());
    let _prog = Kill(
        idn("omt")
            .args(["recv", &format!("127.0.0.1:{}", tx.port()), "--name", &name])
            .args(["--no-node", "--seconds", "20"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let host = idn_open_protocol::discovery::hostname();
    let input = Input::open(InputConfig {
        raw_fields: true,
        ..InputConfig::new(&format!("{host} ({name})"))
    })
    .unwrap();
    let (w, h) = (640usize, 360usize);
    let planes = woven(w, h);
    let end = Instant::now() + Duration::from_secs(15);
    let (mut v, mut k, mut first) = (0, 0, None);
    while Instant::now() < end && v < 5 {
        let mut uyvy = to_uyvy(Fourcc::Shq2, &planes, None, w, h);
        tx.send_video(&mut uyvy, w, h, (30, 1), false, true, k * 333_333)
            .unwrap();
        k += 1;
        while let Some(e) = input.recv(Duration::from_millis(30)) {
            let InputEvent::Video(p) = e else { continue };
            assert_eq!((p.picture.width, p.picture.height), (w, h / 2));
            match p.header.field_id {
                1 => first = Some(p.picture),
                2 => {
                    let Some(f1) = first.take() else { continue };
                    let whole = weave_fields(&f1, &p.picture).expect("the fields match");
                    assert_woven(&whole.planes[0].data, w);
                    v += 1;
                }
                id => panic!("a picture with field id {id}"),
            }
        }
    }
    assert!(v >= 5, "{v} frames");
}
