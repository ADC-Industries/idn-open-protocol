//! `idn-codec picture` as the switcher runs it: told what to read on its standard input, the
//! picture on its standard output.

use idn_common::testing::{TempDir, skip};
use idn_ffmpeg::player::{
    PICTURE, PictureAnswer, PictureAsk, PictureForm, PictureLimits, PictureStage, picture_answer,
};
use std::io::{BufReader, Write as _};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

/// What the program answers to `ask`; `None`: it can't run here (said as skipped).
fn answer(ask: &PictureAsk) -> Option<PictureAnswer> {
    let mut c = Command::new(env!("CARGO_BIN_EXE_idn-codec"));
    c.arg(PICTURE).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = match c.stderr(Stdio::null()).spawn() {
        Ok(child) => child,
        Err(e) => {
            skip("programs", format!("idn-codec: {e}"));
            return None;
        }
    };
    let mut input = child.stdin.take().unwrap();
    let _ = writeln!(input, "{}", ask.line());
    let stage = PictureStage::default();
    let mut from = BufReader::new(child.stdout.take().unwrap());
    let answer = picture_answer(&mut from, ask, &stage);
    // (Held open until here: closed, it ends.)
    drop(input);
    let status = child.wait().unwrap();
    // (What the loader says of a library that isn't there.)
    if status.code() == Some(127) {
        skip("programs", "idn-codec doesn't load here");
        return None;
    }
    assert!(stage.here.load(Ordering::Acquire), "it says it is there");
    // (How often, not whether it decodes now: a picture refused is read once more.)
    assert!(
        stage.begun.load(Ordering::Acquire) > 0,
        "and that the file is read"
    );
    Some(answer)
}

/// A picture comes back as it is in the file, in both forms; one over the limit, and a file
/// that is no picture, are refused without their path.
#[test]
fn a_picture_read_by_a_program_of_its_own() {
    let dir = TempDir::new("picture-program");
    // (A 2×2 bitmap of 24 bits, red: its rows of 6 bytes filled up to 8.)
    let path = dir.join("two.bmp");
    let mut file = b"BM".to_vec();
    for v in [70u32, 0, 54, 40, 2, 2] {
        file.extend(v.to_le_bytes());
    }
    file.extend(1u16.to_le_bytes());
    file.extend(24u16.to_le_bytes());
    for v in [0u32, 16, 2835, 2835, 0, 0] {
        file.extend(v.to_le_bytes());
    }
    file.extend([0, 0, 250, 0, 0, 250, 0, 0].repeat(2));
    std::fs::write(&path, file).unwrap();
    let ask = |form, pixels| PictureAsk {
        path: path.to_string_lossy().into_owned(),
        form,
        limits: PictureLimits {
            pixels,
            bytes: 1000,
        },
    };
    let Some(read) = answer(&ask(PictureForm::Rgba, 4)) else {
        return;
    };
    let p = match read {
        PictureAnswer::Picture(p) => p,
        PictureAnswer::Refused(why) => panic!("no picture: refused: {why}"),
        PictureAnswer::Broken(why) => panic!("no picture: broken: {why}"),
    };
    assert_eq!((p.width, p.height), (2, 2));
    assert_eq!(p.planes, [[250, 0, 0, 255].repeat(4)]);
    let Some(PictureAnswer::Picture(p)) = answer(&ask(PictureForm::Planes, 4)) else {
        panic!("no picture");
    };
    let sizes: Vec<usize> = p.planes.iter().map(Vec::len).collect();
    assert_eq!(sizes, [4, 2, 2]);
    let refused = |ask: &PictureAsk| match answer(ask) {
        Some(PictureAnswer::Refused(e)) => {
            assert!(!e.contains("two.bmp"), "{e}");
            e
        }
        _ => panic!("not refused"),
    };
    let e = refused(&ask(PictureForm::Rgba, 3));
    assert!(e.contains("too large a picture"), "{e}");
    std::fs::write(&path, "no picture at all").unwrap();
    refused(&ask(PictureForm::Rgba, 4));
}
