use super::*;
use serde_json::json;

const W: usize = 64;
const H: usize = 36;

fn at(f: &Frame, x: usize, y: usize) -> (u8, u8) {
    (
        f.y()[y * f.width + x],
        f.a.as_ref().map_or(255, |a| a[y * f.width + x]),
    )
}

fn item(source: ItemSource, rect: (f32, f32, f32, f32)) -> Item {
    Item {
        source,
        rect,
        ..Default::default()
    }
}

#[test]
fn an_empty_scene_is_transparent_black() {
    let f = render(W, H, &[], &|_| None);
    assert!(f.y().iter().all(|&v| v == 16));
    assert!(f.a.as_ref().unwrap().iter().all(|&a| a == 0));
}

#[test]
fn an_upright_item_covers_its_rectangle_only() {
    let white = ItemSource::Colour(Ycc::WHITE);
    let f = render(W, H, &[item(white, (0.25, 0.25, 0.5, 0.5))], &|_| None);
    assert_eq!(at(&f, 32, 18), (235, 255), "inside");
    assert_eq!(at(&f, 2, 2), (16, 0), "outside: transparent");
    assert_eq!(at(&f, 60, 34), (16, 0));
}

#[test]
fn opacity_and_layering() {
    let f = render(
        W,
        H,
        &[
            item(ItemSource::Colour(Ycc::WHITE), (0.0, 0.0, 1.0, 1.0)),
            Item {
                opacity: 0.5,
                ..item(ItemSource::Colour(Ycc::BLACK), (0.0, 0.0, 1.0, 1.0))
            },
        ],
        &|_| None,
    );
    let (y, a) = at(&f, 10, 10);
    assert!((124..=127).contains(&y), "half black over white: {y}");
    assert_eq!(a, 255);
}

#[test]
fn a_quarter_turn_swaps_the_shape() {
    // A wide bar across the middle, turned 90°: tall instead.
    let bar = Item {
        rotation: 90.0,
        ..item(ItemSource::Colour(Ycc::WHITE), (0.25, 0.45, 0.5, 0.1))
    };
    let f = render(W, H, &[bar], &|_| None);
    // Its centre stays (32, 18); turned, it reaches up and down, not across.
    assert_eq!(at(&f, 32, 18).0, 235);
    assert_eq!(at(&f, 32, 18 - 12).0, 235, "up");
    assert_eq!(at(&f, 32 - 12, 18).0, 16, "no longer across");
}

#[test]
fn blends_on_luma() {
    assert_eq!(blend_y(16, 100, Blend::Add), 100);
    assert_eq!(blend_y(200, 100, Blend::Add), 235, "clamped");
    assert_eq!(blend_y(235, 235, Blend::Multiply), 235);
    assert_eq!(blend_y(235, 16, Blend::Multiply), 16);
    assert_eq!(blend_y(16, 16, Blend::Screen), 16);
    assert_eq!(blend_y(16, 235, Blend::Screen), 235);
    // Multiply a mid grey over white: the grey.
    let f = render(
        W,
        H,
        &[
            item(ItemSource::Colour(Ycc::WHITE), (0.0, 0.0, 1.0, 1.0)),
            Item {
                blend: Blend::Multiply,
                ..item(ItemSource::Colour(Ycc(126, 128, 128)), (0.0, 0.0, 1.0, 1.0))
            },
        ],
        &|_| None,
    );
    assert!((125..=127).contains(&at(&f, 5, 5).0));
}

#[test]
fn an_input_picture_cropped_and_placed() {
    // Left half white, right half black; the right half cropped in, top left quarter.
    let mut p = Frame::solid(40, 20, Ycc::BLACK);
    let py = p.y_mut();
    for r in 0..20 {
        for x in 0..20 {
            py[r * 40 + x] = 235;
        }
    }
    let p = Arc::new(p);
    let it = Item {
        crop: (0.5, 0.0, 1.0, 1.0),
        ..item(ItemSource::Input(7), (0.0, 0.0, 0.5, 0.5))
    };
    let f = render(W, H, &[it], &|id| (id == 7).then(|| p.clone()));
    assert_eq!(at(&f, 10, 5), (16, 255), "the black half, opaque");
    assert_eq!(at(&f, 50, 30).1, 0, "outside the quarter");
    // A missing input shows nothing.
    let it = item(ItemSource::Input(8), (0.0, 0.0, 1.0, 1.0));
    let f = render(W, H, &[it], &|_| None);
    assert!(f.a.as_ref().unwrap().iter().all(|&a| a == 0));
}

#[test]
fn rounded_corners_and_a_layer_drawn_without_its_alpha() {
    // A white square, rounded by a quarter of its side: its corners clear, its edges'
    // middles and centre opaque; a border rounds with it.
    let it = Item {
        radius: 0.25,
        ..item(
            ItemSource::Colour(Ycc::WHITE),
            (0.25, 0.0, 36.0 / 64.0, 1.0),
        )
    };
    let f = render(W, H, std::slice::from_ref(&it), &|_| None);
    assert_eq!(at(&f, 16, 0).1, 0, "the top left corner");
    assert_eq!(at(&f, 51, 35).1, 0, "the bottom right corner");
    assert_eq!(at(&f, 16, 18), (235, 255), "the left edge's middle");
    assert_eq!(at(&f, 34, 0), (235, 255), "the top edge's middle");
    assert_eq!(at(&f, 34, 18), (235, 255), "the centre");
    // The arc antialiased: part covered between clear and opaque.
    assert!((1..255).contains(&at(&f, 18, 3).1) || (1..255).contains(&at(&f, 17, 4).1));
    let bordered = Item {
        border: 2,
        ..it.clone()
    };
    let f = render(W, H, &[bordered], &|_| None);
    assert_eq!(at(&f, 14, 18).1, 255, "the border beside the edge");
    assert_eq!(at(&f, 15, 1).1, 0, "the border rounded too");
    // Half-transparent everywhere: keyed by it, or drawn opaque with `key: none`.
    let mut p = Frame::solid(8, 8, Ycc::WHITE);
    p.a = Some(vec![128; 64]);
    let p = Arc::new(p);
    let pic = |id| (id == 7).then(|| p.clone());
    let keyed = item(ItemSource::Input(7), (0.0, 0.0, 0.125, 8.0 / 36.0));
    let f = render(W, H, std::slice::from_ref(&keyed), &pic);
    assert_eq!(at(&f, 2, 2).1, 128);
    let unkeyed = Item {
        keyed: false,
        ..keyed.clone()
    };
    let f = render(W, H, std::slice::from_ref(&unkeyed), &pic);
    assert_eq!(at(&f, 2, 2), (235, 255));
    assert!(opaque(
        &[Item {
            rect: (0.0, 0.0, 1.0, 1.0),
            ..unkeyed
        }],
        &pic
    ));
    // Turned, the same.
    let turned = Item {
        keyed: false,
        rotation: 30.0,
        ..item(ItemSource::Input(7), (0.25, 0.25, 0.5, 0.5))
    };
    assert_eq!(at(&render(W, H, &[turned], &pic), 32, 18), (235, 255));
}

#[test]
fn past_the_edges_is_clipped() {
    let it = item(ItemSource::Colour(Ycc::WHITE), (-0.5, -0.5, 1.0, 1.0));
    let f = render(W, H, &[it], &|_| None);
    assert_eq!(at(&f, 5, 5).0, 235, "the part on the canvas");
    assert_eq!(at(&f, 50, 30).0, 16);
}

#[test]
fn nesting_is_checked() {
    use std::collections::{BTreeMap, BTreeSet};
    let on = |id| item(ItemSource::Input(id), (0.0, 0.0, 1.0, 1.0));
    // 10 holds 11 holds camera 1.
    let mut d = BTreeMap::from([(10, vec![on(11), on(2)]), (11, vec![on(1)])]);
    assert!(check_nesting(&d).is_ok());
    let mut m = BTreeSet::new();
    members(10, &d, &mut m);
    assert_eq!(m, BTreeSet::from([1, 2]), "inputs through the nested scene");
    // 11 holding 10 makes a loop.
    d.insert(11, vec![on(10)]);
    assert!(check_nesting(&d).unwrap_err().contains("itself"));
    // Five deep is too deep.
    let chain: BTreeMap<u32, Vec<Item>> = (20..25)
        .map(|i| (i, if i < 24 { vec![on(i + 1)] } else { vec![] }))
        .collect();
    assert!(check_nesting(&chain).unwrap_err().contains("deep"));
}

/// A scene shown by many layers is walked once for its members, and again where it is
/// reached less deep than before (what it reaches then is still found).
#[test]
fn members_walk_a_shared_scene_once() {
    use std::collections::{BTreeMap, BTreeSet};
    let on = |id| item(ItemSource::Input(id), (0.0, 0.0, 1.0, 1.0));
    // Each scene: 15 layers of the next, and camera i - 39.
    let defs: BTreeMap<u32, Vec<Item>> = (40..46)
        .map(|i| {
            let mut v = vec![on(i + 1); 15];
            v.push(on(i - 39));
            (i, v)
        })
        .collect();
    let mut m = BTreeSet::new();
    members(40, &defs, &mut m);
    // Five scenes deep at most, as before.
    assert_eq!(m, BTreeSet::from([1, 2, 3, 4, 5]));
    // 55 is past the depth by way of 51, within it by way of 53.
    let defs = BTreeMap::from([
        (50, vec![on(51), on(53)]),
        (51, vec![on(52)]),
        (52, vec![on(53)]),
        (53, vec![on(54)]),
        (54, vec![on(55)]),
        (55, vec![on(7)]),
    ]);
    let mut m = BTreeSet::new();
    members(50, &defs, &mut m);
    assert_eq!(m, BTreeSet::from([7]));
}

/// Scenes whose every layer shows the next, eight deep, are refused at once: each
/// scene's depth is worked out once (16^7 walks, minutes under the
/// scenes' lock).
#[test]
fn a_wide_deep_nesting_is_refused_at_once() {
    use std::collections::BTreeMap;
    let on = |id| item(ItemSource::Input(id), (0.0, 0.0, 1.0, 1.0));
    let defs: BTreeMap<u32, Vec<Item>> = (30..38)
        .map(|i| (i, if i < 37 { vec![on(i + 1); 16] } else { vec![] }))
        .collect();
    let t = std::time::Instant::now();
    assert!(check_nesting(&defs).unwrap_err().contains("deep"));
    assert!(t.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn json_round_trips_and_rejects_nonsense() {
    let v = json!([{"source": 3, "rect": [0.1, 0.2, 0.3, 0.4], "rotation": 15,
            "opacity": 0.5, "blend": "screen", "border": 4, "border_colour": "#ff0000",
            "radius": 0.9, "key": "none"},
            {"source": {"colour": "#00ff00"}}]);
    let items = items_from_json(&v).unwrap();
    assert_eq!(items[0].source, ItemSource::Input(3));
    assert_eq!(items[0].blend, Blend::Screen);
    assert_eq!((items[0].radius, items[0].keyed), (0.5, false));
    assert_eq!((items[1].radius, items[1].keyed), (0.0, true));
    assert_eq!(
        items_from_json(&json!(items.iter().map(Item::to_json).collect::<Vec<_>>())).unwrap(),
        items
    );
    assert!(items_from_json(&json!([{"source": "x"}])).is_err());
    assert!(items_from_json(&json!([{"source": 1, "crop": [0.5, 0, 0.2, 1]}])).is_err());
    assert!(items_from_json(&json!([{"source": 1, "blend": "dodge"}])).is_err());
    assert!(items_from_json(&json!([{"source": 1, "key": "luma"}])).is_err());
    assert!(items_from_json(&json!(vec![json!({"source": 1}); 17])).is_err());
    assert!(items_from_json(&json!(vec![json!({"source": 1}); 16])).is_ok());
}

/// A rect from the API (a saved scene, an import) is kept to −1–2, as a title layer's:
/// one a thousand canvases wide made the CPU renderer ask for terabytes.
#[test]
fn a_huge_rect_from_json_is_bounded() {
    let it = Item::from_json(&json!({"source": 1, "rect": [-1e9, 5, 1000, 1e30]})).unwrap();
    assert_eq!(it.rect, (RECT_MIN, RECT_MAX, RECT_MAX, RECT_MAX));
    let it = Item::from_json(&json!({"source": 1, "rect": [0.5, -0.5, -3, 1.5]})).unwrap();
    assert_eq!(it.rect, (0.5, -0.5, 0.0, 1.5));
}

/// The fast way scales only the part on the canvas: a layer a million canvases big
/// (past the JSON's bounds) covers it rather than aborting on its allocation, and a
/// picture past the right and bottom shows as the whole one scaled would.
#[test]
fn a_layer_far_past_the_edges_scales_only_what_shows() {
    let huge = item(ItemSource::Colour(Ycc::WHITE), (0.0, 0.0, 1e6, 1e6));
    let f = render(W, H, &[huge], &|_| None);
    assert_eq!(at(&f, 0, 0), (235, 255));
    assert_eq!(at(&f, W - 1, H - 1), (235, 255));
    let p = Arc::new(crate::frame::varied(40, 20, 5, false));
    let it = item(ItemSource::Input(1), (0.5, 0.5, 1.0, 1.0));
    let f = render(W, H, &[it], &|_| Some(p.clone()));
    let whole = p.scaled((0.0, 0.0, 1.0, 1.0), W, H);
    for (x, y) in [(32, 18), (40, 20), (W - 1, H - 1)] {
        assert_eq!(
            f.y()[y * W + x],
            whole.y()[(y - 18) * W + (x - 32)],
            "({x}, {y})"
        );
    }
    assert_eq!(at(&f, 31, 17).1, 0, "nothing above or left of it");
}

/// A small box of a picture of fine lines (every fourth column white) is their mean grey,
/// upright, with round corners and turned: its samples were made of two columns each, and
/// the lines came and went as anything moved.
#[test]
fn a_small_box_shows_the_mean_of_fine_lines() {
    let (w, h) = (4 * W, 4 * H);
    let mut p = Frame::black(w, h);
    for (i, v) in p.y_mut().iter_mut().enumerate() {
        *v = if i % w % 4 == 0 { 236 } else { 16 };
    }
    let p = Arc::new(p);
    let small = item(ItemSource::Input(1), (0.25, 0.25, 0.5, 0.5));
    for (radius, rotation) in [(0.0, 0.0), (0.2, 0.0), (0.0, 180.0), (0.0, 90.0)] {
        let it = Item {
            radius,
            rotation,
            ..small.clone()
        };
        let f = render(W, H, &[it], &|_| Some(p.clone()));
        for dx in 0..4 {
            let (y, a) = at(&f, W / 2 - 2 + dx, H / 2);
            assert!(
                y.abs_diff(71) <= 1 && a == 255,
                "{radius} {rotation}: {y}, {a}"
            );
        }
    }
}

#[test]
fn ids_stay_and_new_layers_get_new_ones() {
    let on = |id, src| Item {
        id,
        ..item(ItemSource::Input(src), (0.0, 0.0, 1.0, 1.0))
    };
    let old = vec![on(1, 5), on(2, 6), on(7, 8)];
    // Sent back reordered, one new, one twice.
    let mut new = vec![on(7, 8), on(0, 9), on(1, 5), on(1, 6)];
    assign_ids(&old, &mut new);
    let ids: Vec<u32> = new.iter().map(|i| i.id).collect();
    assert_eq!(ids, [7, 8, 1, 9]);
    assert_eq!(LayerRef::Id(9).find(&new), Some(3));
    assert_eq!(LayerRef::Index(1).find(&new), Some(1));
    assert_eq!(LayerRef::Id(2).find(&new), None);
    // A copy of a global layer keeps its id and visibility.
    let def = Item {
        id: 3,
        name: "Logo".into(),
        opacity: 0.8,
        ..item(ItemSource::Input(4), (0.8, 0.0, 0.2, 0.2))
    };
    let mut copy = Item {
        id: 12,
        visible: false,
        ..Item::default()
    };
    apply_global(&mut copy, &def);
    assert_eq!(
        (copy.id, copy.visible, copy.global, copy.name.as_str()),
        (12, false, Some(3), "Logo")
    );
    assert_eq!(copy.rect, def.rect);
}

#[test]
fn a_full_frame_layer_passes_its_input_through() {
    let full = item(ItemSource::Input(4), (0.0, 0.0, 1.0, 1.0));
    assert_eq!(pass_through(std::slice::from_ref(&full)), Some(4));
    let hidden_logo = Item {
        visible: false,
        ..item(ItemSource::Input(9), (0.8, 0.0, 0.2, 0.2))
    };
    assert_eq!(pass_through(&[full.clone(), hidden_logo.clone()]), Some(4));
    let logo = Item {
        visible: true,
        ..hidden_logo
    };
    assert_eq!(pass_through(&[full.clone(), logo]), None);
    let half = Item {
        opacity: 0.5,
        ..full.clone()
    };
    assert_eq!(pass_through(&[half]), None);
    let colour = item(ItemSource::Colour(Ycc::WHITE), (0.0, 0.0, 1.0, 1.0));
    assert_eq!(pass_through(&[colour]), None);
    // Rounded corners and `key: none` are drawn, not passed through.
    let rounded = Item {
        radius: 0.2,
        ..full.clone()
    };
    assert_eq!(pass_through(&[rounded]), None);
    let unkeyed = Item {
        keyed: false,
        ..full.clone()
    };
    assert_eq!(pass_through(&[unkeyed]), None);
}

/// §S.2a: a scene drawn on a 4:2:0 canvas is the 4:2:2 one averaged down: a picture,
/// a smaller one with alpha (scaled, faded, multiplied), a turned colour and a border.
/// Luma and alpha to the bit; the chroma to the bit for one layer. Over more layers,
/// where a layer's coverage differs between the two rows of a pair and so does the
/// chroma under it, the 4:2:0 canvas blends over their mean: off by up to
/// |Δα·ΔC|/4 there (this test's alpha is noise: many such pixels), within a level
/// elsewhere.
#[test]
fn a_scene_in_420_is_the_422_one_averaged_down() {
    use crate::frame::varied;
    let p = Arc::new(varied(40, 20, 5, false));
    let mut q = varied(W, H, 6, false);
    q.a = Some((0..W * H).map(|i| ((i * 29) % 256) as u8).collect());
    let q = Arc::new(q);
    let items = [
        item(ItemSource::Input(1), (0.0, 0.0, 1.0, 1.0)),
        Item {
            opacity: 0.6,
            ..item(ItemSource::Input(2), (0.1, 0.13, 0.5, 0.5))
        },
        Item {
            blend: Blend::Multiply,
            border: 2,
            ..item(ItemSource::Input(2), (0.55, 0.05, 0.4, 0.3))
        },
        Item {
            rotation: 30.0,
            ..item(
                ItemSource::Colour(Ycc::from_rgb(200, 40, 90)),
                (0.3, 0.3, 0.3, 0.2),
            )
        },
    ];
    let pic = |id: u32| match id {
        1 => Some(p.clone()),
        2 => Some(q.clone()),
        _ => None,
    };
    // One layer: exact.
    let one = render_as(W, H, &items[..1], &pic, Sampling::S420);
    assert_eq!(one.sampling, Sampling::S420);
    assert_eq!(one, render(W, H, &items[..1], &pic).into_420());
    // All of them: luma and alpha exact, the chroma within a level.
    let got = render_as(W, H, &items, &pic, Sampling::S420);
    let want = render(W, H, &items, &pic).into_420();
    assert_eq!((got.y() == want.y(), got.a == want.a), (true, true));
    let d: Vec<u8> = got
        .cb()
        .iter()
        .chain(got.cr())
        .zip(want.cb().iter().chain(want.cr()))
        .map(|(g, w)| g.abs_diff(*w))
        .collect();
    // At most a quarter of the widest chroma step (224 levels) where coverage goes
    // from 0 to 1 between the rows; most samples within a level.
    let worst = d.iter().copied().max().unwrap_or(0);
    let within = d.iter().filter(|&&x| x <= 1).count() as f64 / d.len() as f64;
    assert!(worst <= 56, "chroma off by {worst}");
    assert!(
        within > 0.8,
        "{:.1}% of the chroma within a level",
        within * 100.0
    );
}
