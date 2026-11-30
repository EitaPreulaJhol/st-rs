//! Fonts through GDI.
//!
//! The X11 frontend loads a font per style through fontconfig/Xft and packs
//! glyphs into `XftGlyphFontSpec`s. GDI has a different model: a `HFONT` per
//! (family, size, weight, slant) is created once, selected into the DC and then
//! used with `ExtTextOutW`, which draws a whole run of text with the system's
//! own shaping and hinting.
//!
//! Cell metrics come from the regular face: `TEXTMETRICW` for the height and
//! ascent, and the advance of a wide glyph for the width. The styled faces are
//! created at the same pixel height so that their metrics agree, which is what
//! lets a run be drawn without measuring every character.

use std::io;

use super::sys;

/// The styles the terminal needs, one face each.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

impl Style {
    pub fn of(bold: bool, italic: bool) -> Style {
        match (bold, italic) {
            (false, false) => Style::Regular,
            (true, false) => Style::Bold,
            (false, true) => Style::Italic,
            (true, true) => Style::BoldItalic,
        }
    }
}

const WEIGHT_NORMAL: i32 = 400;
const WEIGHT_BOLD: i32 = 700;

// GDI constants used when creating a font.
const DEFAULT_CHARSET: u32 = 1;
const OUT_TT_PRECIS: u32 = 4;
const CLIP_DEFAULT_PRECIS: u32 = 0;
const CLEARTYPE_QUALITY: u32 = 5;
const FIXED_PITCH: u32 = 1;
const FF_MODERN: u32 = 48;

/// One `HFONT`, released on drop.
struct Face {
    handle: sys::HFONT,
}

impl Face {
    fn new(family: &str, pixel_height: i32, weight: i32, italic: bool) -> io::Result<Face> {
        let face = sys::wide(family);
        let handle = unsafe {
            sys::CreateFontW(
                // Negative height selects a character height in pixels, which
                // is what the cell grid needs (a positive value is cell height
                // including internal leading).
                -pixel_height,
                0,
                0,
                0,
                weight,
                italic as u32,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                FIXED_PITCH | FF_MODERN,
                face.as_ptr(),
            )
        };
        if handle == 0 {
            return Err(sys::last_error());
        }
        Ok(Face { handle })
    }
}

impl Drop for Face {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe { sys::DeleteObject(self.handle) };
        }
    }
}

/// The four faces of one family plus the cell metrics they share.
pub struct FontSet {
    regular: Face,
    bold: Face,
    italic: Face,
    bold_italic: Face,
    /// Advance of a full-width glyph, in pixels.
    cell_width: i32,
    /// Distance between the tops of two rows, in pixels.
    cell_height: i32,
    /// Baseline distance from the top of the cell.
    ascent: i32,
    pixel_height: i32,
}

impl FontSet {
    /// Create the four faces of `family` at `pixel_height` and measure them.
    pub fn new(family: &str, pixel_height: i32) -> io::Result<FontSet> {
        let pixel_height = pixel_height.max(1);
        let regular = Face::new(family, pixel_height, WEIGHT_NORMAL, false)?;
        let bold = Face::new(family, pixel_height, WEIGHT_BOLD, false)?;
        let italic = Face::new(family, pixel_height, WEIGHT_NORMAL, true)?;
        let bold_italic = Face::new(family, pixel_height, WEIGHT_BOLD, true)?;

        let set = FontSet {
            regular,
            bold,
            italic,
            bold_italic,
            cell_width: 0,
            cell_height: 0,
            ascent: 0,
            pixel_height,
        };

        // Measure through a throwaway memory DC so that callers do not need a
        // window before they can size the grid.
        let dc = unsafe { sys::CreateCompatibleDC(0) };
        if dc == 0 {
            return Err(sys::last_error());
        }
        let old = unsafe { sys::SelectObject(dc, set.regular.handle) };
        let mut metrics: sys::TEXTMETRICW = unsafe { std::mem::zeroed() };
        let ok = unsafe { sys::GetTextMetricsW(dc, &mut metrics) };
        let mut size = sys::SIZE::default();
        // A capital M is full width in every monospaced font worth the name.
        let probe = sys::wide("M");
        let measured = unsafe { sys::GetTextExtentPoint32W(dc, probe.as_ptr(), 1, &mut size) };
        unsafe {
            sys::SelectObject(dc, old);
            sys::DeleteDC(dc);
        }
        if ok == 0 || measured == 0 {
            return Err(sys::last_error());
        }

        Ok(FontSet {
            cell_width: size.cx.max(1),
            // The character height GDI reports already excludes external
            // leading; adding it back keeps descenders from touching the next
            // row, which is what the X11 frontend does with descent+leading.
            cell_height: (metrics.tm_height + metrics.tm_external_leading).max(1),
            ascent: metrics.tm_ascent,
            pixel_height,
            ..set
        })
    }

    pub fn cell_width(&self) -> i32 {
        self.cell_width
    }

    pub fn cell_height(&self) -> i32 {
        self.cell_height
    }

    /// Baseline offset inside a cell.
    pub fn ascent(&self) -> i32 {
        self.ascent
    }

    /// The character height the faces were created with.
    pub fn pixel_height(&self) -> i32 {
        self.pixel_height
    }

    /// An extra face at the same metrics, for the configured fallback fonts
    /// and for the emoji/wide ranges later on.
    pub fn face(&self, style: Style) -> sys::HFONT {
        match style {
            Style::Regular => self.regular.handle,
            Style::Bold => self.bold.handle,
            Style::Italic => self.italic.handle,
            Style::BoldItalic => self.bold_italic.handle,
        }
    }
}
