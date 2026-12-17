//! QR codes, for showing invitations to new devices.

use qrcode::render::{svg, unicode};
use qrcode::{EcLevel, QrCode};

/// `text` as a QR code drawn with text characters, for a terminal. Light
/// modules are drawn and dark ones left blank, which suits terminals with a
/// dark background (where most phones read it); the link is printed too.
pub fn terminal(text: &str) -> anyhow::Result<String> {
    let code = QrCode::with_error_correction_level(text, EcLevel::L)?;
    Ok(code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

/// `text` as a QR code in SVG: black on white, with the margin scanners need.
pub fn svg(text: &str) -> anyhow::Result<String> {
    let code = QrCode::with_error_correction_level(text, EcLevel::M)?;
    Ok(code
        .render::<svg::Color>()
        .min_dimensions(240, 240)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .quiet_zone(true)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read a QR code from a grid of pixels (`true` = dark).
    fn decode(dark: &[Vec<bool>]) -> String {
        let (w, h) = (dark[0].len(), dark.len());
        let mut image =
            rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| if dark[y][x] { 0 } else { 255 });
        let grids = image.detect_grids();
        assert_eq!(grids.len(), 1, "one code");
        grids[0].decode().expect("readable").1
    }

    /// A long link, as real invitations are.
    fn invitation() -> String {
        format!(
            "pocketcloud://{}?relay=https%3A%2F%2Feuw1-1.relay.n0.iroh.link.%2F&addr=192.168.1.20%3A7070&addr=%5Bfe80%3A%3A1%5D%3A7070&pair={}",
            "ab".repeat(32),
            "0123456789abcdef".repeat(4)
        )
    }

    /// Scale each module up so the decoder sees a picture, not a grid.
    fn scaled(modules: Vec<Vec<bool>>, by: usize) -> Vec<Vec<bool>> {
        modules
            .iter()
            .flat_map(|row| {
                let wide: Vec<bool> = row.iter().flat_map(|m| std::iter::repeat_n(*m, by)).collect();
                std::iter::repeat_n(wide, by)
            })
            .collect()
    }

    #[test]
    fn the_terminal_code_reads_back() {
        let link = invitation();
        let text = terminal(&link).unwrap();
        // Each character is two modules, one above the other. Drawn characters
        // are light (for dark terminals); blanks are dark.
        let mut modules = Vec::new();
        for line in text.lines() {
            let (mut top, mut bottom) = (Vec::new(), Vec::new());
            for c in line.chars() {
                let (t, b) = match c {
                    '█' => (false, false),
                    '▀' => (false, true),
                    '▄' => (true, false),
                    ' ' => (true, true),
                    other => panic!("unexpected {other:?}"),
                };
                top.push(t);
                bottom.push(b);
            }
            modules.push(top);
            modules.push(bottom);
        }
        // An odd number of rows leaves a half-line at the end.
        let width = modules[0].len();
        while modules.len() > width {
            modules.pop();
        }
        // As a dark terminal shows it: light modules lit, dark ones not.
        assert_eq!(decode(&scaled(modules, 4)), link);
    }

    #[test]
    fn the_svg_code_reads_back() {
        let link = invitation();
        let svg = svg(&link).unwrap();
        assert!(svg.contains(r##"fill="#ffffff""##) && svg.contains(r##"fill="#000000""##));
        // Draw it: the dark path is made of squares "M{x} {y}h{s}v{s}h-{s}z".
        let size: usize = svg
            .split("width=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
            .and_then(|n| n.parse().ok())
            .unwrap();
        let mut pixels = vec![vec![false; size]; size];
        let dark = svg.split(r##"fill="#000000" d=""##).nth(1).unwrap();
        let dark = dark.split('"').next().unwrap();
        for square in dark.split('M').filter(|s| !s.is_empty()) {
            let (xy, rest) = square.split_once('h').unwrap();
            let (x, y) = xy.split_once(' ').unwrap();
            let (x, y): (usize, usize) = (x.parse().unwrap(), y.parse().unwrap());
            let side: usize = rest.split('v').next().unwrap().parse().unwrap();
            for row in pixels.iter_mut().skip(y).take(side) {
                for p in row.iter_mut().skip(x).take(side) {
                    *p = true;
                }
            }
        }
        assert_eq!(decode(&pixels), link);
    }
}
