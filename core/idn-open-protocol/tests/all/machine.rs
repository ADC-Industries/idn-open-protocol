//! Pictures and sound between programs on one machine (`machine/2`, §E.26): an output's
//! pictures and sound go to its receivers on this machine through rings of shared memory,
//! not encoded, encrypted or sent; the connection carries only setup and control.

use idn_open_protocol::api::AudioOptions;
use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig, VideoFrame,
};
use idn_open_protocol::color::AlphaMode;
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_open_protocol::shq::{Fourcc, Plane, Plane16};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn receivers_on_this_machine_take_pictures_from_the_ring() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Ring")).unwrap();
    let addr = format!("127.0.0.1:{}", out.port());
    let inputs: Vec<Input> = (0..2)
        .map(|i| {
            Input::open(InputConfig {
                receiver_name: format!("R{i}"),
                ..InputConfig::new(&addr)
            })
            .unwrap()
        })
        .collect();
    // Mid grey, 320 x 180, and sound with each picture.
    let px: Arc<[u8]> = vec![128u8; 320 * 180 * 4].into();
    let mut via = vec![Vec::<&'static str>::new(); 2];
    let mut sound = [0usize; 2];
    let mut luma = [0f64; 2];
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end
        && !(via
            .iter()
            .all(|v| v.iter().filter(|x| **x == "machine").count() >= 20)
            && sound.iter().all(|&n| n > 5))
    {
        let _ = out.send(VideoFrame::rgba(320, 180, px.clone(), AlphaMode::Opaque));
        let _ = out.send_audio(
            AudioBlock::new(48000, vec![vec![0.25; 1600]; 2]),
            AudioOptions::default(),
        );
        for (i, input) in inputs.iter().enumerate() {
            while let Some(ev) = input.recv(Duration::from_millis(1)) {
                match ev {
                    InputEvent::Video(v) => {
                        via[i].push(v.via);
                        if v.via == "machine" {
                            assert_eq!((v.picture.width, v.picture.height), (320, 180));
                            let y = &v.picture.planes[0].data;
                            luma[i] = y.iter().map(|&b| b as f64).sum::<f64>() / y.len() as f64;
                        }
                    }
                    InputEvent::Audio(a) if a.via == "machine" => {
                        sound[i] += 1;
                        assert_eq!(a.channels.len(), 2);
                        assert!((a.channels[1][0] - 0.25).abs() < 1e-6, "float, as sent");
                    }
                    _ => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(33));
    }
    // The source: both on the ring, and nothing encoded since the ring was taken (a
    // picture or two over the connection before).
    let st = out.stats();
    assert_eq!(st.machine_readers, 2, "{st:?}");
    let encodes = st.shq_encodes;
    for _ in 0..10 {
        let _ = out.send(VideoFrame::rgba(320, 180, px.clone(), AlphaMode::Opaque));
        std::thread::sleep(Duration::from_millis(33));
    }
    assert_eq!(
        out.stats().shq_encodes,
        encodes,
        "no SpeedHQ encode for receivers here"
    );
    assert!(encodes <= 4, "{encodes} encodes before the ring was taken");
    // The ring goes with its last reader.
    drop(inputs);
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..5 {
        let _ = out.send(VideoFrame::rgba(320, 180, px.clone(), AlphaMode::Opaque));
        std::thread::sleep(Duration::from_millis(33));
    }
    assert_eq!(out.stats().machine_readers, 0);
    for i in 0..2 {
        let n = via[i].iter().filter(|x| **x == "machine").count();
        assert!(
            n >= 20,
            "receiver {i}: {n} pictures through the ring of {}",
            via[i].len()
        );
        assert!(sound[i] > 5, "receiver {i}: sound through the ring");
        // Mid grey: Y' about 126 (limited range), as the encoder would have had it.
        assert!(
            (luma[i] - 126.0).abs() < 4.0,
            "receiver {i}: luma {}",
            luma[i]
        );
        // The first pictures came over the connection, until the ring was taken.
        eprintln!(
            "receiver {i}: {} over the connection first, then {n} through the ring",
            via[i].iter().take_while(|x| **x != "machine").count()
        );
    }
}

/// A block's account reaches an input with its own samples over the connection, through
/// this machine's shared memory and within the program.
#[test]
fn a_blocks_account_comes_with_its_samples_every_way() {
    use idn_sound::time::{Account, Clock};
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Accounts")).unwrap();
    let start = Account::taken(1_000_000, 48_000, Clock::Site(7)).after(1_333_333);
    for (machine, local) in [(false, false), (true, false), (false, true)] {
        let input = Input::open(InputConfig {
            machine,
            local,
            ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
        })
        .unwrap();
        // Each block's samples are its running number.
        let (mut sent, mut got) = (0usize, 0);
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && got < 5 {
            let _ = out.send_audio(
                AudioBlock::new(48000, vec![vec![sent as f32; 96]]),
                AudioOptions {
                    account: Some(start.skip(sent * 96)),
                    ..AudioOptions::default()
                },
            );
            sent += 1;
            while let Some(ev) = input.recv(Duration::from_millis(2)) {
                if let InputEvent::Audio(a) = ev
                    && (a.via == "machine") == machine
                    && (a.via == "local") == local
                {
                    let block = a.channels[0][0].round() as usize;
                    assert_eq!(a.account, Some(start.skip(block * 96)), "{}", a.via);
                    got += 1;
                }
            }
        }
        assert_eq!(got.min(5), 5, "machine {machine}, local {local}");
    }
}

#[test]
fn a_desk_taking_only_sound_gets_it_from_the_ring_in_order() {
    // As the desk takes a source: no pictures asked for, short blocks, many channels.
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Sound ring")).unwrap();
    let input = Input::open(InputConfig {
        receiver_name: "Desk".into(),
        receive_video: false,
        ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
    })
    .unwrap();
    // 2 ms blocks of 8 channels; each sample is its running number (channel c adds c).
    let (block, channels) = (96usize, 8usize);
    let mut sent = 0usize;
    let mut next: Option<usize> = None;
    let (mut via_ring, mut gaps) = (0usize, 0usize);
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end && via_ring < 400 {
        let ch: Vec<Vec<f32>> = (0..channels)
            .map(|c| {
                (0..block)
                    .map(|i| ((sent + i) % 100_000 + c) as f32)
                    .collect()
            })
            .collect();
        sent += block;
        let _ = out.send_audio(AudioBlock::new(48000, ch), AudioOptions::default());
        while let Some(ev) = input.recv(Duration::ZERO) {
            if let InputEvent::Audio(a) = ev {
                if a.via == "machine" {
                    via_ring += 1;
                } else {
                    assert_eq!(via_ring, 0, "over the connection after the ring took over");
                }
                assert_eq!(a.channels.len(), channels);
                let first = a.channels[0][0].round() as usize;
                assert_eq!(
                    a.channels[5][0].round() as usize,
                    first + 5,
                    "channels in place"
                );
                // Every block once, in order, over the connection and then the ring: none
                // twice or lost where the ring takes over.
                if next.is_some_and(|n| n != first) {
                    gaps += 1;
                    eprintln!(
                        "GAP want {next:?} got {first} len {} via {} ring# {via_ring}",
                        a.channels[0].len(),
                        a.via
                    );
                }
                next = Some((first + a.channels[0].len()) % 100_000);
            }
        }
        // In bursts of four (8 ms of sound at once), so blocks are on their way while
        // the ring is being taken.
        if sent.is_multiple_of(block * 4) {
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    assert!(via_ring >= 400, "{via_ring} blocks through the ring");
    assert_eq!(gaps, 0, "blocks in order, none lost or twice");
    assert_eq!(out.stats().machine_readers, 1);
}

/// A source above 8 bits: its receivers on this machine take its pictures through the ring
/// whether or not they want more than 8 bits, nothing encoded for either; the one that
/// does gets the 16-bit planes as sent, the other the 8-bit ones alone.
#[test]
fn a_high_precision_source_goes_through_the_ring() {
    // Each alone, then both on one output.
    for wants in [&[false][..], &[true], &[false, true]] {
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let out = Output::new(&publisher, OutputConfig::new("Deep ring")).unwrap();
        out.set_bits(10);
        let addr = format!("127.0.0.1:{}", out.port());
        let inputs: Vec<Input> = wants
            .iter()
            .map(|&precise| {
                Input::open(InputConfig {
                    precise,
                    ..InputConfig::new(&addr)
                })
                .unwrap()
            })
            .collect();
        // 10-bit levels no 8-bit plane has.
        let (w, h) = (320usize, 180usize);
        let sixteen: Arc<Vec<Plane16>> = Arc::new(
            [(w, 401u16), (w / 2, 513), (w / 2, 603)]
                .into_iter()
                .map(|(width, v)| Plane16 {
                    width,
                    height: h,
                    data: vec![v << 6; width * h],
                })
                .collect(),
        );
        let eight: Arc<Vec<Plane>> = Arc::new(sixteen.iter().map(Plane16::to_8bit).collect());
        let send = || {
            out.send_planes_precise(
                PlanarFrame {
                    layout: Fourcc::Shq2,
                    width: w,
                    height: h,
                    planes: eight.clone(),
                    timestamp: None,
                    timecode: None,
                    own_clock: false,
                    audio: None,
                    coded: None,
                    color: None,
                },
                sixteen.clone(),
            )
            .unwrap()
        };
        let mut through = vec![0usize; wants.len()];
        let take = |through: &mut Vec<usize>| {
            for (i, input) in inputs.iter().enumerate() {
                while let Some(ev) = input.recv(Duration::from_millis(1)) {
                    let InputEvent::Video(v) = ev else { continue };
                    assert!(v.picture.high_precision, "told of the source's bits");
                    assert_eq!(v.picture.precise.is_some(), wants[i], "via {}", v.via);
                    if v.via == "machine" {
                        through[i] += 1;
                        assert_eq!(v.picture.planes, *eight);
                        if let Some(p) = &v.picture.precise {
                            assert_eq!(p, &*sixteen);
                        }
                    }
                }
            }
        };
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end && !through.iter().all(|&n| n >= 10) {
            send();
            take(&mut through);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            through.iter().all(|&n| n >= 10),
            "through the ring: {through:?} of {wants:?}"
        );
        // Nothing encoded once they are on the ring.
        let encodes = out.stats().shq_encodes;
        for _ in 0..10 {
            send();
            take(&mut through);
            std::thread::sleep(Duration::from_millis(20));
        }
        let st = out.stats();
        assert_eq!(st.machine_readers, wants.len(), "{st:?}");
        assert_eq!(st.shq_encodes, encodes, "encoded for {wants:?}");
    }
}

/// Pictures through this machine's shared memory for `input` until `n` of `size` came in a
/// row, `send` called for each: their count, and the sound blocks that came meanwhile.
fn take_size(input: &Input, size: (usize, usize), n: usize, send: &dyn Fn()) -> (usize, usize) {
    let (mut run, mut sound) = (0, 0);
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end && run < n {
        send();
        while let Some(ev) = input.recv(Duration::from_millis(1)) {
            match ev {
                InputEvent::Video(v) => {
                    let as_asked =
                        v.via == "machine" && (v.picture.width, v.picture.height) == size;
                    run = if as_asked { run + 1 } else { 0 };
                }
                InputEvent::Audio(a) if a.via == "machine" => sound += 1,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    (run, sound)
}

/// A receiver on this machine that asks for a smaller picture (a multiview tile) gets it
/// through shared memory, scaled and not encoded; asked for the full one and back, it goes
/// on there, its sound too.
#[test]
fn a_smaller_picture_comes_through_shared_memory() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Tiles")).unwrap();
    let small = |name: &str| {
        Input::open(InputConfig {
            receiver_name: name.into(),
            max_size: Some((320, 180)),
            ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
        })
        .unwrap()
    };
    let input = small("Tile");
    let px: Arc<[u8]> = vec![128u8; 640 * 360 * 4].into();
    let send = || {
        let _ = out.send(VideoFrame::rgba(640, 360, px.clone(), AlphaMode::Opaque));
        let _ = out.send_audio(
            AudioBlock::new(48000, vec![vec![0.25; 960]; 2]),
            AudioOptions::default(),
        );
    };
    let (pictures, sound) = take_size(&input, (320, 180), 20, &send);
    assert!(pictures >= 20 && sound > 5, "{pictures} pictures, {sound}");
    let st = out.stats();
    assert_eq!((st.machine_readers, st.small_readers), (1, 1), "{st:?}");
    let encodes = st.shq_encodes;
    // The full picture and the smaller one again: no picture is encoded in between.
    input.set_max_size(None);
    let (pictures, sound) = take_size(&input, (640, 360), 20, &send);
    assert!(pictures >= 20 && sound > 5, "{pictures} pictures, {sound}");
    assert_eq!(out.stats().small_readers, 0);
    input.set_max_size(Some((320, 180)));
    let (pictures, sound) = take_size(&input, (320, 180), 20, &send);
    assert!(pictures >= 20 && sound > 5, "{pictures} pictures, {sound}");
    assert_eq!(out.stats().shq_encodes, encodes, "encoded for nobody");
}
