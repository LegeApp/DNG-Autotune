//! Bundled UI font: DejaVu Sans (TrueType), embedded via `include_bytes!`.
//!
//! `liminalkit-text` parses TrueType (`glyf`) faces from `&'static [u8]`, so the
//! GUI carries its own font and never depends on fontconfig or the desktop's
//! font directories. DejaVu Sans is under the permissive Bitstream Vera and
//! Arev licenses; see README.md.

use std::sync::OnceLock;

use liminalkit_text::{Face, FaceId, FontSet};

const DEJAVU_SANS: &[u8] = include_bytes!("../../../assets/fonts/DejaVuSans.ttf");

/// Face id of the bundled UI font within [`font_set`].
pub const FACE: FaceId = FaceId(0);

/// The application's font set: just DejaVu Sans, parsed once.
pub fn font_set() -> &'static FontSet {
    static SET: OnceLock<FontSet> = OnceLock::new();
    SET.get_or_init(|| {
        let face: &'static Face = Box::leak(Box::new(
            Face::from_bytes(DEJAVU_SANS).expect("bundled DejaVu Sans must parse"),
        ));
        let mut set = FontSet::new();
        let id = set.add(face);
        debug_assert!(id == FACE, "the bundled font must be face 0");
        set
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every non-ASCII codepoint the GUI paints. If this fails, the label
    /// using the missing glyph must change — tofu in the UI is a bug.
    const UI_GLYPHS: [char; 8] = ['★', '☆', '▸', '▾', '…', '–', '×', '−'];

    #[test]
    fn the_bundled_font_parses_and_covers_the_ui_glyphs() {
        let set = font_set();
        assert_eq!(set.len(), 1);
        let face = set.face(FACE);
        for glyph in UI_GLYPHS {
            assert!(face.covers(glyph), "DejaVu Sans must cover {glyph:?}");
        }
        assert!(face.covers('A'));
    }

    #[test]
    fn shaping_ui_text_produces_advance() {
        let set = font_set();
        let shaped =
            liminalkit_text::shape(set, liminalkit_text::TextStyle::new(FACE, 14.0), "Encode");
        assert!(shaped.width(14.0) > 0.0);
    }
}
