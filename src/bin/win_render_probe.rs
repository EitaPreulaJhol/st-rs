//! Native Windows renderer probe: paint a terminal frame into a DIB and write
//! it out as a PNG.
//!
//! It needs no window, no X server and no Cygwin, so it runs on a CI runner
//! without a desktop. Besides saving the image it asserts that the frame is not
//! a blank rectangle, which catches the failure mode that matters: GDI calls
//! that succeed while nothing is actually rasterised (a missing `HFONT`, a DC
//! without the bitmap selected, a font that resolves to nothing).
//!
//!   cargo run --bin win_render_probe -- [output.png]

#[cfg(windows)]
fn main() {
    if let Err(e) = imp::run() {
        eprintln!("win_render_probe: FAIL: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("win_render_probe: skipped, this probe only runs on Windows");
}

#[cfg(windows)]
mod imp {
    use st::win::dib::Dib;
    use st::win::font::FontSet;
    use st::win::render::{self, Cell, Screen, BOLD, DIM, ITALIC, REVERSE, STRIKE, UNDERLINE};

    const COLS: usize = 80;
    const ROWS: usize = 24;
    const FG: u32 = 0x00cc_cccc;
    const BG: u32 = 0x0010_1018;
    const CURSOR: u32 = 0x00e0_a060;

    // A palette close enough to the default st one for the probe to be
    // recognisable, without pulling in the config.
    const RED: u32 = 0x00cc_5555;
    const GREEN: u32 = 0x008c_c85a;
    const YELLOW: u32 = 0x00e5_c07b;
    const BLUE: u32 = 0x007a_a2f0;
    const MAGENTA: u32 = 0x00c0_78c0;
    const CYAN: u32 = 0x005a_c8c8;

    pub fn run() -> Result<(), String> {
        let out = std::env::args().nth(1).unwrap_or_else(|| "win-render.png".into());
        let family = std::env::var("ST_FONT").unwrap_or_else(|_| "Consolas".to_string());
        let size: i32 = std::env::var("ST_FONT_SIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(16);

        let fonts = FontSet::new(&family, size).map_err(|e| format!("font {family:?}: {e}"))?;
        println!(
            "font: {family} at {size}px, cell {}x{}, ascent {}",
            fonts.cell_width(),
            fonts.cell_height(),
            fonts.ascent()
        );

        let mut screen = Screen::new(COLS, ROWS, FG, BG);
        frame(&mut screen);

        let width = COLS as i32 * fonts.cell_width();
        let height = ROWS as i32 * fonts.cell_height();
        println!("frame: {width}x{height} px");

        let mut back = Dib::new(width, height).map_err(|e| format!("dib: {e}"))?;
        let stats = render::paint(&mut back, &fonts, &screen, Some((2, 4)), CURSOR);
        println!("paint: {} runs, {} refused", stats.runs, stats.failed);

        // The frame has to contain more than the background: text, rules and
        // the cursor all have to survive the trip through GDI.
        if stats.failed > 0 {
            return Err(format!(
                "{} of {} text runs were refused by ExtTextOutW",
                stats.failed, stats.runs
            ));
        }
        let distinct = distinct_colours(&back);
        println!("distinct colours: {distinct}");
        if distinct < 4 {
            return Err(format!(
                "the frame has only {distinct} distinct colours, nothing was rasterised"
            ));
        }

        let path = std::path::Path::new(&out);
        back.save_png(path).map_err(|e| format!("save {out}: {e}"))?;
        let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        println!("wrote {out} ({bytes} bytes)");
        println!("--- what the grid contains ---");
        print!("{}", screen.as_text());
        println!("win_render_probe: PASS");
        Ok(())
    }

    /// A frame exercising every attribute the renderer implements.
    fn frame(screen: &mut Screen) {
        let mut row = 0;
        let put = |screen: &mut Screen, row: &mut usize, text: &str, fg: u32, flags: u16| {
            screen.write(2, *row, text, fg, BG, flags);
            *row += 1;
        };

        put(screen, &mut row, "st-rs on Windows: GDI renderer probe", FG, BOLD);
        put(screen, &mut row, "----------------------------------------", BLUE, 0);
        put(screen, &mut row, "regular   the quick brown fox 0123456789", FG, 0);
        put(screen, &mut row, "bold      the quick brown fox 0123456789", FG, BOLD);
        put(screen, &mut row, "italic    the quick brown fox 0123456789", FG, ITALIC);
        put(screen, &mut row, "underline the quick brown fox 0123456789", FG, UNDERLINE);
        put(screen, &mut row, "strike    the quick brown fox 0123456789", FG, STRIKE);
        put(screen, &mut row, "dim       the quick brown fox 0123456789", FG, DIM);
        put(screen, &mut row, "reverse   the quick brown fox 0123456789", FG, REVERSE);
        put(screen, &mut row, "red green yellow blue magenta cyan", RED, 0);
        put(screen, &mut row, "", FG, 0);
        put(screen, &mut row, "accents: acci\u{f3}n ni\u{f1}o \u{fc}ber \u{2014} \u{2713} \u{20ac}", FG, 0);

        // Coloured words on their own background, which exercises the
        // background-run path.
        let mut col = 2;
        for (text, fg) in [
            (" red ", RED),
            (" green ", GREEN),
            (" yellow ", YELLOW),
            (" blue ", BLUE),
            (" magenta ", MAGENTA),
            (" cyan ", CYAN),
        ] {
            for ch in text.chars() {
                screen.put(
                    col,
                    row,
                    Cell {
                        rune: ch as u32,
                        fg: 0x0000_0000,
                        bg: fg,
                        flags: BOLD,
                    },
                );
                col += 1;
            }
            col += 1;
        }
        row += 2;

        put(screen, &mut row, "box drawing from the font:", FG, 0);
        put(screen, &mut row, "  +---------+   \u{250c}\u{2500}\u{2500}\u{2510}", FG, 0);
        put(screen, &mut row, "  | boxes   |   \u{2514}\u{2500}\u{2500}\u{2518}", FG, 0);
        put(screen, &mut row, "  +---------+", FG, 0);
        put(screen, &mut row, "", FG, 0);
        put(screen, &mut row, "$ echo the cursor sits two cells in", FG, 0);
    }

    /// Colours used in the frame, ignoring anti-aliasing blends: a blank frame
    /// has one, a real one has many.
    fn distinct_colours(back: &Dib) -> usize {
        let mut seen = std::collections::HashSet::new();
        let rgba = back.to_rgba();
        for px in rgba.chunks_exact(4) {
            seen.insert([px[0], px[1], px[2]]);
            if seen.len() > 64 {
                break;
            }
        }
        seen.len()
    }
}
