//! Reads of real curved HUD menus. tests/fixtures/curve*.png are crops, at `origin`, of 2560x1440 captures taken at the
//! HUD scale and curve in their name.

use std::path::PathBuf;

use hd_scanner::curve::{GAME_SCALE_AT_ONE, Warp};
use hd_scanner::data::Data;
use hd_scanner::img::Img;
use hd_scanner::matcher::{Matcher, column_box};

const SEVEN: &[&str] = &["Reinforce", "Beacon", "Resupply", "Barrage", "Stalwart", "Cannon", "Rover"];
// Upload Data reads as Reinforcement Pods: the two share their icon and their code
const EIGHT: &[&str] = &["Reinforce", "Beacon", "Resupply", "Pods", "Barrage", "Strike", "Strike", "Barrage"];

struct Frame {
    name: &'static str,
    game_scale: f64,
    curve: f64,
    origin: (usize, usize),
    rows: &'static [&'static str],
}

const FRAMES: &[Frame] = &[
    Frame { name: "curve10_scale075", game_scale: 0.75, curve: 1.0, origin: (36, 40), rows: SEVEN },
    Frame { name: "curve05_scale100", game_scale: 1.0, curve: 0.5, origin: (56, 40), rows: SEVEN },
    Frame { name: "curve10_scale100_8rows", game_scale: 1.0, curve: 1.0, origin: (56, 40), rows: EIGHT },
    Frame { name: "curve10_scale125_8rows", game_scale: 1.25, curve: 1.0, origin: (76, 40), rows: EIGHT },
];

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Last word of each row's stratagem, with a mark on an unsure one.
fn read(m: &mut Matcher, f: &Frame, curve: f64) -> Vec<String> {
    let img = Img::load_png(&manifest_dir().join("tests/fixtures").join(format!("{}.png", f.name))).expect(f.name);
    let scale = f.game_scale / GAME_SCALE_AT_ONE;
    let (x0, y0, x1, _) = column_box(2560, 1440, scale);
    let flat = (x0, y0, x1, f.origin.1 + img.h - 10);
    let col = match Warp::new(scale, curve, 1440) {
        Some(w) => w.flatten(&img, f.origin, flat),
        None => img.crop(x0 as isize - f.origin.0 as isize, y0 as isize - f.origin.1 as isize, x1 - x0, flat.3 - y0),
    };
    m.read_rows(&col, 1440, (x0, y0), scale)
        .iter()
        .map(|r| {
            let word = m.catalog[r.index].name.rsplit(' ').next().unwrap_or_default().to_string();
            if r.sure { word } else { format!("{word}?") }
        })
        .collect()
}

#[test]
fn a_curved_menu_reads_every_row_once_flattened() {
    let mut m = Matcher::load(&Data::Dir(manifest_dir().join("../data"))).expect("catalog");
    let mut bad = Vec::new();
    for f in FRAMES {
        let got = read(&mut m, f, f.curve);
        if got != f.rows {
            bad.push(format!("{}: read {got:?}, shows {:?}", f.name, f.rows));
        }
    }
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
}

#[test]
fn a_curved_menu_read_as_flat_misses_rows() {
    let mut m = Matcher::load(&Data::Dir(manifest_dir().join("../data"))).expect("catalog");
    let f = FRAMES.iter().find(|f| f.name == "curve10_scale125_8rows").unwrap();
    assert_ne!(read(&mut m, f, 0.0), f.rows, "the curve alone breaks the flat reading, so the warp is what reads it");
}
