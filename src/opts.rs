//! Command line handling.
//!
//! This is shared by both frontends: the terminal core and the option parser do
//! not touch the window system, only the geometry part of `parse_args` differs
//! between X11 (where `XParseGeometry` also handles window placement) and
//! Windows (where the window manager decides).

use std::ffi::{CString, OsStr};

use crate::app::{die, App};
use crate::config;

#[derive(Default)]
pub struct Options {
    pub class: Option<CString>,
    pub cmd: Vec<CString>,
    pub embed: Option<CString>,
    pub font: Option<CString>,
    pub io: Option<CString>,
    pub line: Option<CString>,
    pub name: Option<CString>,
    pub title: Option<CString>,
}

pub struct ParsedArgs {
    pub opts: Options,
    pub cols: u32,
    pub rows: u32,
}

/// Port of the ARGBEGIN/ARGEND argument handling in `main()`.
pub fn parse_args(argv: &[std::ffi::OsString], app: &mut App, argv0: &str) -> ParsedArgs {
    let mut opts = Options::default();
    let mut cols = config::COLS;
    let mut rows = config::ROWS;
    let mut i = 1usize;
    let mut command_start: Option<usize> = None;

    'outer: while i < argv.len() {
        let arg = argv[i].to_string_lossy().into_owned();
        if !arg.starts_with('-') || arg.len() == 1 {
            break;
        }
        if arg == "--" {
            i += 1;
            command_start = Some(i);
            break;
        }

        let chars: Vec<char> = arg.chars().skip(1).collect();
        let mut ci = 0usize;
        while ci < chars.len() {
            let c = chars[ci];
            match c {
                'a' => app.allowaltscreen = false,
                'i' => fixed_size(app),
                'v' => die(&format!("{} {}\n", argv0, env!("CARGO_PKG_VERSION"))),
                'e' => {
                    // Remaining args are the command; the rest of this
                    // argument is ignored, like the C version.
                    command_start = Some(i + 1);
                    break 'outer;
                }
                'c' | 'f' | 'g' | 'o' | 'l' | 'n' | 't' | 'T' | 'w' | 'A' => {
                    let rest: String = chars[ci + 1..].iter().collect();
                    let value = if !rest.is_empty() {
                        rest
                    } else {
                        i += 1;
                        if i >= argv.len() {
                            usage(argv0);
                        }
                        argv[i].to_string_lossy().into_owned()
                    };

                    match c {
                        'c' => opts.class = Some(CString::new(value).unwrap()),
                        'f' => opts.font = Some(CString::new(value).unwrap()),
                        'o' => opts.io = Some(CString::new(value).unwrap()),
                        'l' => opts.line = Some(CString::new(value).unwrap()),
                        'n' => opts.name = Some(CString::new(value).unwrap()),
                        't' | 'T' => opts.title = Some(CString::new(value).unwrap()),
                        'w' => opts.embed = Some(CString::new(value).unwrap()),
                        'A' => {
                            app.alpha = value
                                .parse::<f32>()
                                .unwrap_or(0.0)
                                .clamp(0.0, 1.0);
                        }
                        'g' => geometry(app, &value, &mut cols, &mut rows),
                        _ => unreachable!(),
                    }
                    break; // the rest of this argument was the value
                }
                _ => usage(argv0),
            }
            ci += 1;
        }
        i += 1;
    }

    if command_start.is_none() && i < argv.len() {
        command_start = Some(i);
    }
    if let Some(start) = command_start {
        opts.cmd = argv[start..].iter().map(|s| os_to_cstring(s)).collect();
    }

    ParsedArgs { opts, cols, rows }
}

/// `-i`: fix the window size to the cell grid.
#[cfg(unix)]
fn fixed_size(app: &mut App) {
    app.xw.isfixed = true;
}

#[cfg(windows)]
fn fixed_size(_app: &mut App) {
    // A Win32 window has no resize hints to disable; the window is resizable
    // and the grid follows it, so the flag is accepted and ignored.
}

/// `-g`: the geometry is `[=]<cols>x<rows>`, optionally followed by window
/// placement, which only X11 can honour.
#[cfg(unix)]
fn geometry(app: &mut App, value: &str, cols: &mut u32, rows: &mut u32) {
    let g = CString::new(value).unwrap();
    let mut x = app.xw.l;
    let mut y = app.xw.t;
    let mut w = *cols;
    let mut h = *rows;
    app.xw.gm = unsafe { x11::xlib::XParseGeometry(g.as_ptr(), &mut x, &mut y, &mut w, &mut h) };
    app.xw.l = x;
    app.xw.t = y;
    *cols = w;
    *rows = h;
}

#[cfg(windows)]
fn geometry(_app: &mut App, value: &str, cols: &mut u32, rows: &mut u32) {
    let (w, h) = value
        .trim_start_matches('=')
        .split_once('x')
        .map(|(w, h)| {
            let digits = |s: &str| -> u32 {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            };
            (digits(w), digits(h))
        })
        .unwrap_or((0, 0));
    if w > 0 {
        *cols = w;
    }
    if h > 0 {
        *rows = h;
    }
}

/// The command line, as parsed from `argv`.
pub fn usage(argv0: &str) -> ! {
    die(&format!(
        "usage: {} [-aiv] [-c class] [-f font] [-g geometry] [-n name] [-o file]\n\
         \x20         [-T title] [-t title] [-w windowid] [[-e] command [args ...]]\n\
         \x20      {} [-aiv] [-c class] [-f font] [-g geometry] [-n name] [-o file]\n\
         \x20         [-T title] [-t title] [-w windowid] -l line [stty_args ...]\n",
        argv0, argv0
    ))
}

/// `argv` entries as C strings, which is what the pty layer spawns from.
#[cfg(unix)]
fn os_to_cstring(s: &OsStr) -> CString {
    use std::os::unix::ffi::OsStrExt;
    CString::new(s.as_bytes()).unwrap_or_else(|_| CString::new("").unwrap())
}

/// Windows arguments are UTF-16; ConPTY takes a UTF-8 command line, so the
/// lossy conversion is the closest thing available.
#[cfg(windows)]
fn os_to_cstring(s: &OsStr) -> CString {
    CString::new(s.to_string_lossy().as_bytes()).unwrap_or_else(|_| CString::new("").unwrap())
}
