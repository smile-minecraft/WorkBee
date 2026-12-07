//! The WorkBee mascot for the status header, drawn with half-block cells.
//!
//! Each terminal cell shows two vertical pixels: `▀` with the upper pixel as the foreground and the
//! lower one as the background. The bee has no outline so it stays legible on dark terminals; the
//! colors are the ones of the WorkBee logo.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Pixel rows, two per terminal line: `.` transparent, `K` ink, `Y` body, `S` body shadow,
/// `b` back wing, `B` front wing.
const PIXELS: [&str; 12] = [
    ".......bbBBB.....",
    "......bbbBBBB....",
    "....YYYKYYBBB....",
    "..YYYYYYKYYKY....",
    ".YYYYYYYKKYYKY...",
    "YYKYYKYYYKKYYKYK.",
    "YYYYYYYYYKKYYKYKK",
    "YYYKKYYYYKKYYKYK.",
    "SYYYYYYYKKYYKY...",
    ".SSSYYYYKYYKY....",
    "...SSSYKYYK......",
    "...KK.KK.KK.KK...",
];

/// Width of the mascot in terminal columns.
pub(super) const WIDTH: u16 = PIXELS[0].len() as u16;
/// Height of the mascot in terminal lines.
pub(super) const HEIGHT: u16 = (PIXELS.len() / 2) as u16;

fn color(pixel: u8) -> Option<Color> {
    match pixel {
        b'K' => Some(Color::Rgb(0x3E, 0x37, 0x2F)),
        b'Y' => Some(Color::Rgb(0xED, 0xB3, 0x47)),
        b'S' => Some(Color::Rgb(0xD6, 0x99, 0x2F)),
        b'b' => Some(Color::Rgb(0xB5, 0xD5, 0xE0)),
        b'B' => Some(Color::Rgb(0xBE, 0xDF, 0xE8)),
        _ => None,
    }
}

/// The mascot as `HEIGHT` lines of `WIDTH` cells.
pub(super) fn lines() -> Vec<Line<'static>> {
    PIXELS
        .chunks(2)
        .map(|pair| {
            let (upper, lower) = (pair[0].as_bytes(), pair[1].as_bytes());
            let spans = upper
                .iter()
                .zip(lower)
                .map(|(&up, &down)| match (color(up), color(down)) {
                    (None, None) => Span::raw(" "),
                    (Some(fg), None) => Span::styled("▀", Style::new().fg(fg)),
                    (None, Some(fg)) => Span::styled("▄", Style::new().fg(fg)),
                    (Some(fg), Some(bg)) => Span::styled("▀", Style::new().fg(fg).bg(bg)),
                })
                .collect::<Vec<_>>();
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pixel_row_has_the_same_width_and_a_known_palette() {
        assert_eq!(PIXELS.len() % 2, 0);
        for row in PIXELS {
            assert_eq!(row.len(), WIDTH as usize, "{row}");
            assert!(
                row.bytes()
                    .all(|pixel| pixel == b'.' || color(pixel).is_some()),
                "{row}"
            );
        }
    }

    #[test]
    fn the_face_is_mirror_symmetric() {
        // Eyes on pixel row 5, mouth on row 7: both centred on the same column.
        let centre = |row: &str| {
            let ink: Vec<usize> = row[..8]
                .bytes()
                .enumerate()
                .filter(|(_, pixel)| *pixel == b'K')
                .map(|(x, _)| x)
                .collect();
            (ink[0] + ink[ink.len() - 1]) as f32 / 2.0
        };
        assert_eq!(centre(PIXELS[5]), centre(PIXELS[7]));
    }
}
