//! An input's picture made ready for the program on the input's own thread, never the one
//! that composes: its samples taken into a frame, its two fields made one picture
//! ([`idn_open_protocol::fields`]), and other colours made the program's (BT.709 limited).
//! Before its filters, its scaling and its delay.

use super::*;
use crate::frame::Original;
use idn_open_protocol::color::{ColorConfig, Transfer};
use idn_open_protocol::fields::Deinterlacer;

/// Whether an input's pictures are taken as two woven fields (`input_fields`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Deinterlace {
    /// When the source says they are.
    #[default]
    Auto,
    /// Never.
    Off,
    /// Always: a source that is interlaced and doesn't say so.
    On,
}

/// Which field was taken first: the one kept whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FieldOrder {
    /// As the source says; it can only say top first.
    #[default]
    Auto,
    /// The even lines.
    Top,
    /// The odd lines.
    Bottom,
}

impl Deinterlace {
    /// Its name in commands and the state.
    pub fn name(self) -> &'static str {
        match self {
            Deinterlace::Auto => "auto",
            Deinterlace::Off => "off",
            Deinterlace::On => "on",
        }
    }

    /// By its name.
    pub fn from_name(s: &str) -> Option<Deinterlace> {
        [Deinterlace::Auto, Deinterlace::Off, Deinterlace::On]
            .into_iter()
            .find(|d| d.name() == s)
    }
}

impl FieldOrder {
    /// Its name in commands and the state.
    pub fn name(self) -> &'static str {
        match self {
            FieldOrder::Auto => "auto",
            FieldOrder::Top => "top",
            FieldOrder::Bottom => "bottom",
        }
    }

    /// By its name.
    pub fn from_name(s: &str) -> Option<FieldOrder> {
        [FieldOrder::Auto, FieldOrder::Top, FieldOrder::Bottom]
            .into_iter()
            .find(|d| d.name() == s)
    }
}

/// An input's setting for interlaced pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fields {
    pub deinterlace: Deinterlace,
    pub order: FieldOrder,
}

impl Fields {
    /// For a picture that says it is two woven fields, or doesn't: whether it is
    /// deinterlaced, and then whether the top field is the one kept.
    pub(super) fn top_first(self, woven: bool) -> Option<bool> {
        let on = match self.deinterlace {
            Deinterlace::Auto => woven,
            Deinterlace::Off => false,
            Deinterlace::On => true,
        };
        on.then_some(self.order != FieldOrder::Bottom)
    }
}

/// Whether pictures in `c` are converted for a program in `program`'s transfer: all but
/// BT.709 limited ones, and those already in an HDR program's own (taken up as they are).
pub(super) fn other_colours(c: &ColorConfig, program: Transfer) -> bool {
    if program != Transfer::Sdr && c.transfer == program {
        return false;
    }
    !idn_open_protocol::color::is_bt709(c)
}

/// A picture that came, on its way to the thread that makes it the input's.
pub(super) struct Came {
    pub(super) what: What,
    pub(super) stamp: i64,
    /// The colours of its samples, as the frame made of it says them ([`Frame::color`]).
    pub(super) color: ColorConfig,
    /// The picture as its source sent it, where the program takes more than these samples.
    pub(super) original: Option<Arc<Original>>,
    /// Two fields to be made one picture, the top one kept or the bottom.
    pub(super) fields: Option<bool>,
    /// Its colours, when they are to be made the program's.
    pub(super) recolour: Option<ColorConfig>,
}

/// Its samples: as decoded, or a frame already (kept on the GPU, to be read back).
pub(super) enum What {
    Picture(idn_open_protocol::shq::Picture),
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    Frame(Frame),
}

/// Makes one input's pictures ready, in turn.
#[derive(Default)]
pub(super) struct Maker {
    fields: Deinterlacer,
    /// The last picture was deinterlaced: the next is compared with it.
    in_a_row: bool,
}

impl Maker {
    /// `came` as a frame; `keep_420`: 4:2:0 pictures stay so.
    pub(super) fn make(&mut self, came: Came, keep_420: bool) -> Frame {
        let mut f = match came.what {
            What::Picture(p) => Frame::from_owned_as(p, keep_420),
            What::Frame(f) => f,
        };
        if (came.fields.is_some() || came.recolour.is_some()) && f.deferred() {
            f = f.pixels_as(if keep_420 {
                crate::frame::Sampling::S420
            } else {
                crate::frame::Sampling::S422
            });
        }
        f.color = came.color;
        if let Some(top) = came.fields {
            if !self.in_a_row {
                self.fields.restart();
            }
            f.deinterlace(&mut self.fields, top);
        }
        self.in_a_row = came.fields.is_some();
        if let Some(from) = &came.recolour {
            f.to_bt709(from);
        }
        // (Last: samples written to are no longer the original's. Two fields are still both in
        // it: the samples made here are taken instead.)
        f.original = came.original.filter(|_| came.fields.is_none());
        f
    }
}

/// The colours an input's pictures came in, for its state, and whether they are converted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ColoursIn {
    pub(super) said: idn_open_protocol::ext::ColorInfo,
    pub(super) converted: bool,
}

/// The input's state told of a picture's colours, when they changed since the last one;
/// said once in the log when they are converted.
pub(super) fn note_colours(slot: &Slot, c: &ColorConfig, converted: bool) {
    let mut now = slot.status.colours.lock_ok();
    let same = now.as_ref().is_some_and(|n| {
        n.converted == converted && n.said == idn_open_protocol::ext::ColorInfo::from_config(c)
    });
    if same {
        return;
    }
    let said = idn_open_protocol::ext::ColorInfo::from_config(c);
    let (matrix, range, transfer) = (&said.matrix, &said.range, &said.transfer);
    if converted {
        idn_open_protocol::log::log(&format!(
            "switcher: input {}: its pictures are {matrix} {range}, transfer {transfer}: made \
             the program's colours",
            slot.id
        ));
    }
    *now = Some(ColoursIn { said, converted });
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::color::{Matrix, Primaries};
    use idn_open_protocol::shq::{Format, Picture};

    /// A picture 8 × 4 of one colour, its odd lines `odd`.
    fn picture(even: u8, odd: u8, chroma: u8) -> Picture {
        let plane = |width: usize, data: Vec<u8>| Plane {
            width,
            height: 4,
            data,
        };
        let y = (0..4)
            .flat_map(|r| vec![if r % 2 == 0 { even } else { odd }; 8])
            .collect();
        Picture {
            fourcc: Fourcc::Shq2,
            width: 8,
            height: 4,
            format: Format::New,
            quality: 99,
            short_dc: false,
            high_precision: false,
            planes: vec![
                plane(8, y),
                plane(4, vec![chroma; 16]),
                plane(4, vec![chroma; 16]),
            ],
            precise: None,
            coefficients: None,
        }
    }

    fn came(p: Picture, fields: Option<bool>, recolour: Option<ColorConfig>) -> Came {
        Came {
            what: What::Picture(p),
            stamp: 0,
            color: ColorConfig::default(),
            original: None,
            fields,
            recolour,
        }
    }

    #[test]
    fn colours_are_converted_only_where_they_differ_from_the_programs() {
        let sdr = ColorConfig::default();
        let sd = ColorConfig {
            matrix: Matrix::Bt601,
            ..sdr
        };
        let full = ColorConfig {
            limited: false,
            ..sdr
        };
        let pq = ColorConfig {
            matrix: Matrix::Bt2020,
            primaries: Primaries::Bt2020,
            transfer: Transfer::Pq,
            ..sdr
        };
        for program in [Transfer::Sdr, Transfer::Pq, Transfer::Hlg] {
            assert!(!other_colours(&sdr, program));
            assert!(other_colours(&sd, program) && other_colours(&full, program));
            // An HDR source in the program's own transfer is taken up as it is.
            assert_eq!(other_colours(&pq, program), program != Transfer::Pq);
        }
    }

    #[test]
    fn a_full_range_picture_comes_out_limited() {
        let full = ColorConfig {
            limited: false,
            ..ColorConfig::default()
        };
        let mut m = Maker::default();
        let f = m.make(came(picture(255, 0, 128), None, Some(full)), false);
        assert_eq!((f.y()[0], f.y()[8], f.cb()[0]), (235, 16, 128));
        // As it is without.
        let f = m.make(came(picture(200, 40, 100), None, None), false);
        assert_eq!((f.y()[0], f.y()[8], f.cb()[0]), (200, 40, 100));
    }

    /// The original goes with the picture, also with one made the program's colours, and not
    /// with one made of two fields; its own colours are said.
    #[test]
    fn the_original_goes_with_its_picture() {
        use crate::frame::Samples;
        let pq = ColorConfig {
            matrix: Matrix::Bt2020,
            primaries: Primaries::Bt2020,
            transfer: Transfer::Pq,
            ..ColorConfig::default()
        };
        let original = Arc::new(Original {
            color: pq,
            samples: Samples::Here([vec![9000; 32], vec![32768; 16], vec![32768; 16]]),
        });
        let make = |fields, recolour| {
            let mut c = came(picture(100, 100, 128), fields, recolour);
            (c.color, c.original) = (pq, Some(original.clone()));
            Maker::default().make(c, false)
        };
        let f = make(None, None);
        assert!(
            f.original
                .as_ref()
                .is_some_and(|o| Arc::ptr_eq(o, &original))
        );
        assert_eq!(f.color, pq);
        let f = make(None, Some(pq));
        assert!(f.original.is_some());
        assert_eq!(f.color, ColorConfig::default());
        let f = make(Some(true), None);
        assert!(f.original.is_none());
        assert_eq!(f.color, pq);
    }

    #[test]
    fn two_fields_are_made_one_picture_as_the_setting_says() {
        let of = |d, o| Fields {
            deinterlace: d,
            order: o,
        };
        use Deinterlace as D;
        use FieldOrder as O;
        assert_eq!(of(D::Auto, O::Auto).top_first(true), Some(true));
        assert_eq!(of(D::Auto, O::Bottom).top_first(true), Some(false));
        assert_eq!(of(D::Auto, O::Auto).top_first(false), None);
        assert_eq!(of(D::On, O::Top).top_first(false), Some(true));
        assert_eq!(of(D::Off, O::Top).top_first(true), None);
        let mut m = Maker::default();
        let f = m.make(came(picture(200, 50, 128), Some(true), None), false);
        assert!(f.y().iter().all(|&v| v == 200));
        let f = Maker::default().make(came(picture(200, 50, 128), Some(false), None), false);
        assert!(f.y().iter().all(|&v| v == 50));
        for d in [D::Auto, D::Off, D::On] {
            assert_eq!(D::from_name(d.name()), Some(d));
        }
        for o in [O::Auto, O::Top, O::Bottom] {
            assert_eq!(O::from_name(o.name()), Some(o));
        }
        assert_eq!((D::from_name("yes"), O::from_name("")), (None, None));
    }
}
