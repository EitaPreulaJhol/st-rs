//! Painting a cell grid with GDI.
//!
//! The layer is deliberately independent of `app::Glyph`: the terminal core
//! owns attributes, palette indices and image placeholders, while this module
//! receives cells whose colours are already resolved to `0xRRGGBB`. That keeps
//! the renderer testable on its own and lets the frontend decide how a palette
//! index becomes a colour (the same split the X11 frontend has between
//! `App::xloadcols` and `xdrawline`).

use super::dib::Dib;
use super::font::{FontSet, Style};
use super::sys;

/// Cell attributes. `REVERSE` is resolved here, so callers can pass the
/// logical colours and let the renderer swap them.
pub const BOLD: u16 = 1 << 0;
pub const ITALIC: u16 = 1 << 1;
pub const UNDERLINE: u16 = 1 << 2;
pub const STRIKE: u16 = 1 << 3;
pub const DIM: u16 = 1 << 4;
pub const REVERSE: u16 = 1 << 5;
/// A double-width glyph: this cell's rune is drawn across this and the next
/// cell, which then holds `rune == 0`.
pub const WIDE: u16 = 1 << 6;

/// One character cell with its colours already resolved.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub rune: u32,
    /// `0xRRGGBB`.
    pub fg: u32,
    pub bg: u32,
    pub flags: u16,
}

impl Cell {
    pub fn blank(bg: u32) -> Cell {
        Cell {
            rune: 0,
            fg: 0,
            bg,
            flags: 0,
        }
    }

    /// The colours to paint with, after resolving `REVERSE`.
    fn colours(&self) -> (u32, u32) {
        if self.flags & REVERSE != 0 {
            (self.bg, self.fg)
        } else {
            (self.fg, self.bg)
        }
    }

    fn style(&self) -> Style {
        Style::of(self.flags & BOLD != 0, self.flags & ITALIC != 0)
    }

    /// Whether two cells share everything that a drawing run needs.
    fn same_run(&self, other: &Cell) -> bool {
        let (fg, bg) = self.colours();
        let (ofg, obg) = other.colours();
        fg == ofg && bg == obg && self.style() == other.style() && self.flags == other.flags
    }
}

/// A terminal screen: `rows * cols` cells plus the default colours.
pub struct Screen {
    cols: usize,
    rows: usize,
    cells: Vec<Cell>,
    pub fg: u32,
    pub bg: u32,
}

impl Screen {
    pub fn new(cols: usize, rows: usize, fg: u32, bg: u32) -> Screen {
        let mut screen = Screen {
            cols,
            rows,
            cells: vec![Cell::blank(bg); cols * rows],
            fg,
            bg,
        };
        screen.clear();
        screen
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn clear(&mut self) {
        for cell in &mut self.cells {
            *cell = Cell::blank(self.bg);
        }
    }

    pub fn cell(&self, col: usize, row: usize) -> Cell {
        self.cells[row * self.cols + col]
    }

    pub fn put(&mut self, col: usize, row: usize, cell: Cell) {
        if col < self.cols && row < self.rows {
            self.cells[row * self.cols + col] = cell;
        }
    }

    /// Write `text` from (`col`, `row`) with one style, as the escape sequence
    /// parser would. Returns the column after the last cell.
    pub fn write(&mut self, col: usize, row: usize, text: &str, fg: u32, bg: u32, flags: u16) -> usize {
        let mut col = col;
        for ch in text.chars() {
            if col >= self.cols {
                break;
            }
            self.put(
                col,
                row,
                Cell {
                    rune: ch as u32,
                    fg,
                    bg,
                    flags,
                },
            );
            col += 1;
        }
        col
    }

    /// The grid as text, with trailing blanks trimmed: used by the tests to
    /// assert what a frame contains without comparing pixels.
    pub fn as_text(&self) -> String {
        let mut out = String::new();
        for row in 0..self.rows {
            let mut line = String::new();
            for col in 0..self.cols {
                let rune = self.cell(col, row).rune;
                line.push(char::from_u32(rune).unwrap_or(' '));
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }
}

/// Fill an axis-aligned rectangle with a solid colour.
fn fill(dc: sys::HDC, left: i32, top: i32, right: i32, bottom: i32, rgb24: u32) {
    if right <= left || bottom <= top {
        return;
    }
    let brush = unsafe { sys::CreateSolidBrush(sys::rgb_from_rgb24(rgb24)) };
    if brush == 0 {
        return;
    }
    let rect = sys::RECT {
        left,
        top,
        right,
        bottom,
    };
    unsafe {
        sys::FillRect(dc, &rect, brush);
        sys::DeleteObject(brush);
    }
}

/// Average the channels of `fg` towards `bg`, for the dim attribute.
fn dim(fg: u32, bg: u32) -> u32 {
    let mix = |shift: u32| {
        let a = (fg >> shift) & 0xff;
        let b = (bg >> shift) & 0xff;
        ((a + b) / 2) & 0xff
    };
    mix(16) << 16 | mix(8) << 8 | mix(0)
}

/// What a paint pass did, for tests and for tracking down GDI refusals.
#[derive(Clone, Copy, Debug, Default)]
pub struct PaintStats {
    /// Attribute runs that were drawn.
    pub runs: usize,
    /// Runs for which `ExtTextOutW` refused to draw.
    pub failed: usize,
}

/// Paint `screen` into `back`, with an optional cursor cell.
///
/// Runs of cells that share colours and style are drawn with one `ExtTextOutW`
/// call, which is what keeps the number of GDI calls close to the number of
/// attribute changes rather than the number of cells.
pub fn paint(
    back: &mut Dib,
    fonts: &FontSet,
    screen: &Screen,
    cursor: Option<(usize, usize)>,
    cursor_color: u32,
) -> PaintStats {
    let mut stats = PaintStats::default();
    let dc = back.dc();
    let cell_w = fonts.cell_width();
    let cell_h = fonts.cell_height();
    let ascent = fonts.ascent();

    back.clear(screen.bg);

    unsafe {
        sys::SetBkMode(dc, sys::TRANSPARENT);
        sys::SetTextAlign(dc, sys::TA_LEFT | sys::TA_TOP);
    }

    for row in 0..screen.rows {
        let y = row as i32 * cell_h;

        // Backgrounds first, one rectangle per run, so that text is never
        // drawn over a colour change.
        let mut col = 0;
        while col < screen.cols {
            let cell = screen.cell(col, row);
            let (_, bg) = cell.colours();
            let mut end = col + 1;
            while end < screen.cols && screen.cell(end, row).colours().1 == bg {
                end += 1;
            }
            if bg != screen.bg {
                fill(
                    dc,
                    col as i32 * cell_w,
                    y,
                    end as i32 * cell_w,
                    y + cell_h,
                    bg,
                );
            }
            col = end;
        }

        // Then the glyphs, one run per (colours, style).
        let mut col = 0;
        while col < screen.cols {
            let cell = screen.cell(col, row);
            let mut end = col + 1;
            while end < screen.cols && cell.same_run(&screen.cell(end, row)) {
                end += 1;
            }
            stats.runs += 1;
            if !draw_run(dc, fonts, screen, row, col, end, y, ascent) {
                stats.failed += 1;
            }
            col = end;
        }
    }

    if let Some((col, row)) = cursor {
        if col < screen.cols && row < screen.rows {
            let x = col as i32 * cell_w;
            let y = row as i32 * cell_h;
            fill(dc, x, y, x + cell_w, y + cell_h, cursor_color);
            // Re-draw the character under the cursor in the background colour,
            // which is how the X11 frontend draws a filled cursor.
            let cell = screen.cell(col, row);
            let rune = char::from_u32(cell.rune).unwrap_or(' ');
            let text: Vec<u16> = rune.to_string().encode_utf16().collect();
            unsafe {
                sys::SetTextColor(dc, sys::rgb_from_rgb24(screen.bg));
                sys::SelectObject(dc, fonts.face(cell.style()));
                sys::ExtTextOutW(
                    dc,
                    x,
                    y,
                    sys::ETO_NONE,
                    std::ptr::null(),
                    text.as_ptr(),
                    text.len() as u32,
                    std::ptr::null(),
                );
            }
        }
    }
    stats
}

/// Draw the glyphs of one run, plus its underline and strike-through rules.
#[allow(clippy::too_many_arguments)]
fn draw_run(
    dc: sys::HDC,
    fonts: &FontSet,
    screen: &Screen,
    row: usize,
    start: usize,
    end: usize,
    y: i32,
    ascent: i32,
) -> bool {
    let cell = screen.cell(start, row);
    if cell.rune == 0 && cell.flags & (UNDERLINE | STRIKE) == 0 {
        return true;
    }
    let (mut fg, _) = cell.colours();
    if cell.flags & DIM != 0 {
        fg = dim(fg, screen.bg);
    }

    let mut text: Vec<u16> = Vec::with_capacity(end - start + 1);
    let mut last = start;
    for col in start..end {
        let c = screen.cell(col, row);
        if c.flags & WIDE == 0 || col == last {
            let rune = char::from_u32(if c.rune == 0 { ' ' as u32 } else { c.rune })
                .unwrap_or('\u{fffd}');
            let mut buf = [0u16; 2];
            text.extend_from_slice(rune.encode_utf16(&mut buf));
            last = col;
        }
    }

    let cell_w = fonts.cell_width();
    let drawn = unsafe {
        sys::SetTextColor(dc, sys::rgb_from_rgb24(fg));
        sys::SelectObject(dc, fonts.face(cell.style()));
        sys::ExtTextOutW(
            dc,
            start as i32 * cell_w,
            y,
            sys::ETO_NONE,
            std::ptr::null(),
            text.as_ptr(),
            text.len() as u32,
            std::ptr::null(),
        )
    };

    let width = (end - start) as i32 * cell_w;
    let x = start as i32 * cell_w;
    if cell.flags & UNDERLINE != 0 {
        let top = y + ascent + 1;
        fill(dc, x, top, x + width, top + 1, fg);
    }
    if cell.flags & STRIKE != 0 {
        let top = y + ascent - ascent / 3;
        fill(dc, x, top, x + width, top + 1, fg);
    }
    drawn != 0
}
