//! Win32 frontend: window, message loop, GDI drawing, keyboard and ConPTY.
//!
//! This is the counterpart of `x.rs`, but the two are not organised the same
//! way. `x.rs` draws incrementally into an X pixmap because talking to an X
//! server is expensive; here the back buffer is a DIB in this process, so the
//! same incremental interface costs nothing extra: `xdrawline` renders the row
//! segment it is handed into the back buffer and `xfinishdraw` blits it.
//!
//! Everything the core asks for appears under the same method name the X11
//! frontend uses, so `term.rs` stays frontend agnostic. That includes the pty
//! methods (`ttynew`, `ttyread`, `ttywrite`, `ttyresize`, `ttyhangup`), which
//! this module implements on top of `pty::Pty` (ConPTY) instead of a POSIX pty.

use std::ffi::CString;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::app::*;
use crate::config;
use crate::config::DEFAULTFG;
use crate::mouse::{Kind, Mouse};
use crate::keysym;
use crate::keysym::*;
use st::pty::Pty;
use st::win::dib::Dib;
use st::win::font::FontSet;
use st::win::render;
use st::win::sys;

// ---------------------------------------------------------------------------
// Window messages and constants used below
// ---------------------------------------------------------------------------

const WM_QUIT: sys::UINT = 0x0012;
const WM_TIMER: sys::UINT = 0x0113;
const WM_SETFOCUS: sys::UINT = 0x0007;
const WM_MOUSEMOVE: sys::UINT = 0x0200;
const WM_LBUTTONDOWN: sys::UINT = 0x0201;
const WM_LBUTTONUP: sys::UINT = 0x0202;
const WM_RBUTTONDOWN: sys::UINT = 0x0204;
const WM_RBUTTONUP: sys::UINT = 0x0205;
const WM_MBUTTONDOWN: sys::UINT = 0x0207;
const WM_MBUTTONUP: sys::UINT = 0x0208;
const WM_KILLFOCUS: sys::UINT = 0x0008;
const PM_REMOVE: sys::UINT = 0x0001;
const QS_ALLINPUT: sys::UINT = 0x04FF;
const SRCCOPY: u32 = 0x00CC_0020;

/// A single pass waits this long for input before going around again. The
/// console output pipe is drained by a thread inside `pty::win`, so the loop
/// only has to be responsive enough to feel immediate.
const POLL_MS: u32 = 8;

extern "system" {
    fn MsgWaitForMultipleObjectsEx(
        count: u32,
        handles: *const sys::HANDLE,
        milliseconds: u32,
        wake_mask: sys::UINT,
        flags: sys::UINT,
    ) -> u32;
    fn SetTimer(hwnd: sys::HWND, id: usize, ms: u32, cb: *mut std::ffi::c_void) -> usize;
    fn MessageBeep(kind: sys::UINT) -> sys::BOOL;
    fn OpenClipboard(hwnd: sys::HWND) -> sys::BOOL;
    fn CloseClipboard() -> sys::BOOL;
    fn EmptyClipboard() -> sys::BOOL;
    fn SetClipboardData(format: sys::UINT, mem: sys::HANDLE) -> sys::HANDLE;
    fn GetClipboardData(format: sys::UINT) -> sys::HANDLE;
    fn GlobalAlloc(flags: sys::UINT, bytes: usize) -> sys::HANDLE;
    fn GlobalLock(mem: sys::HANDLE) -> *mut std::ffi::c_void;
    fn GlobalUnlock(mem: sys::HANDLE) -> sys::BOOL;
    fn GlobalSize(mem: sys::HANDLE) -> usize;
    fn ScreenToClient(hwnd: sys::HWND, point: *mut sys::POINT) -> sys::BOOL;
    fn PostMessageW(hwnd: sys::HWND, msg: sys::UINT, w: sys::WPARAM, l: sys::LPARAM) -> sys::BOOL;
}

const CF_UNICODETEXT: sys::UINT = 13;
const GMEM_MOVEABLE: sys::UINT = 0x0002;

// ---------------------------------------------------------------------------
// Frontend state
// ---------------------------------------------------------------------------

/// State that lives next to the (portable) terminal core.
pub struct State {
    hwnd: sys::HWND,
    instance: sys::HINSTANCE,
    class_name: Vec<u16>,
    back: Option<Dib>,
    fonts: Option<FontSet>,
    palette: Vec<(u8, u8, u8)>,
    pty: Option<Pty>,
    /// Cell metrics, copied from the font set for convenience.
    cell: (i32, i32),
    /// Set when the window was closed or the shell exited.
    closing: bool,
    /// `Primary` selection as text, mirrored to the Windows clipboard.
    pub(crate) clipboard: Option<Vec<u8>>,
    /// Diagnostic mode: type, select, capture and exit with a verdict.
    selftest: Option<SelfTest>,
    started: Instant,
}

impl Default for State {
    fn default() -> State {
        State {
            hwnd: 0,
            instance: 0,
            class_name: Vec::new(),
            back: None,
            fonts: None,
            palette: Vec::new(),
            pty: None,
            cell: (0, 0),
            closing: false,
            clipboard: None,
            selftest: std::env::var_os("ST_WINDOWS_SELFTEST").map(|p| SelfTest {
                path: PathBuf::from(p),
                phase: 0,
                phase_started: Instant::now(),
            }),
            started: Instant::now(),
        }
    }
}

/// Steps of the scripted self test, which proves that keys reach the shell and
/// that a mouse drag produces a selection, without a human in front of the
/// window.
struct SelfTest {
    path: PathBuf,
    phase: u8,
    phase_started: Instant,
}

/// The text the self test types and then selects.
const SELFTEST_TEXT: &str = "ST-KBD-OK";

/// `MAKELPARAM` for a client coordinate.
fn lparam(x: i32, y: i32) -> sys::LPARAM {
    (((y & 0xffff) << 16) | (x & 0xffff)) as sys::LPARAM
}

/// `family:pixelsize=N`, the Xft-style description that the configuration uses.
fn parse_font(spec: &str) -> (String, i32) {
    let mut family = spec.to_string();
    let mut size = 16;
    for part in spec.split(':') {
        if let Some(v) = part.strip_prefix("pixelsize=") {
            if let Ok(n) = v.parse::<i32>() {
                size = n;
            }
        } else if let Some(v) = part.strip_prefix("size=") {
            if let Ok(n) = v.parse::<f32>() {
                // Points at 96 dpi, which is where the X11 build ends up.
                size = (n as i32 * 4 / 3).max(1);
            }
        } else if !part.contains('=') {
            family = part.to_string();
        }
    }
    (family, size)
}

/// A colour from the configuration: `#rgb`, `#rrggbb`, or one of the X11 names
/// the bundled themes use.
fn parse_colour(name: &str) -> Option<(u8, u8, u8)> {
    let n = name.trim();
    if let Some(hex) = n.strip_prefix('#') {
        let v = u32::from_str_radix(hex, 16).ok()?;
        return match hex.len() {
            3 => Some((
                ((v >> 8) & 0xf) as u8 * 17,
                ((v >> 4) & 0xf) as u8 * 17,
                (v & 0xf) as u8 * 17,
            )),
            6 => Some(((v >> 16) as u8, (v >> 8) as u8, v as u8)),
            _ => None,
        };
    }
    let rgb = match n {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "red3" => 0xcd0000,
        "green" => 0x00ff00,
        "green3" => 0x00cd00,
        "yellow" => 0xffff00,
        "yellow3" => 0xcdcd00,
        "blue" => 0x0000ff,
        "blue2" => 0x0000ee,
        "magenta" => 0xff00ff,
        "magenta3" => 0xcd00cd,
        "cyan" => 0x00ffff,
        "cyan3" => 0x00cdcd,
        "gray50" => 0x7f7f7f,
        "gray90" => 0xe5e5e5,
        _ => return None,
    };
    Some(((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

/// One configured palette entry.
fn palette_entry(index: usize) -> (u8, u8, u8) {
    let name = config::COLORNAME
        .get(index)
        .copied()
        .flatten()
        .unwrap_or(config::THEME.background);
    parse_colour(name).unwrap_or((0x80, 0x80, 0x80))
}

/// Resolve a `Glyph` colour: a palette index, or a true colour tagged with
/// `1 << 24` (see `TRUECOLOR` in `app.rs`).
fn resolve(c: u32, palette: &[(u8, u8, u8)]) -> u32 {
    if is_truecolor(c) {
        return c & 0x00ff_ffff;
    }
    let (r, g, b) = palette
        .get(c as usize)
        .copied()
        .unwrap_or((0x80, 0x80, 0x80));
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// A `Glyph` as the renderer's cell, with attributes and colours resolved.
fn cell_of(glyph: &Glyph, palette: &[(u8, u8, u8)]) -> render::Cell {
    let mode = glyph.mode;
    let mut flags = 0u16;
    if mode & ATTR_BOLD != 0 {
        flags |= render::BOLD;
    }
    if mode & ATTR_ITALIC != 0 {
        flags |= render::ITALIC;
    }
    if mode & ATTR_FAINT != 0 && mode & ATTR_BOLD == 0 {
        flags |= render::DIM;
    }
    if mode & ATTR_UNDERLINE != 0 || mode & ATTR_URL != 0 {
        flags |= render::UNDERLINE;
    }
    if mode & ATTR_STRUCK != 0 {
        flags |= render::STRIKE;
    }
    if mode & ATTR_REVERSE != 0 {
        flags |= render::REVERSE;
    }
    if mode & ATTR_WIDE != 0 {
        flags |= render::WIDE;
    }
    let mut fg = resolve(glyph.fg, palette);
    let bg = resolve(glyph.bg, palette);
    if mode & ATTR_INVISIBLE != 0 {
        fg = bg;
    }
    render::Cell {
        rune: glyph.u,
        fg,
        bg,
        flags,
    }
}

fn modbit_u(v: &mut u32, set: bool, bit: u32) {
    if set {
        *v |= bit;
    } else {
        *v &= !bit;
    }
}

fn app_ptr() -> *mut App {
    APP.load(Ordering::Relaxed)
}

/// The modifier mask in X11 numbering, from the state of the modifier keys.
fn modifier_mask() -> u32 {
    let pressed = |vk: i32| (unsafe { sys::GetKeyState(vk) } as u16 & 0x8000) != 0;
    const VK_SHIFT: i32 = 0x10;
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12;
    const VK_CAPITAL: i32 = 0x14;
    let mut mask = 0;
    if pressed(VK_SHIFT) {
        mask |= keysym::ShiftMask;
    }
    if pressed(VK_CONTROL) {
        mask |= keysym::ControlMask;
    }
    if pressed(VK_MENU) {
        mask |= keysym::Mod1Mask;
    }
    if pressed(VK_CAPITAL) {
        mask |= keysym::LockMask;
    }
    mask
}

/// The X keysym for a virtual key, so that the configured key tables apply
/// exactly as they do on X11.
fn keysym_of(vk: u32, mask: u32) -> Option<u64> {
    const VK_RETURN: u32 = 0x0d;
    const VK_BACK: u32 = 0x08;
    const VK_TAB: u32 = 0x09;
    const VK_ESCAPE: u32 = 0x1b;
    const VK_SPACE: u32 = 0x20;
    const VK_PRIOR: u32 = 0x21;
    const VK_NEXT: u32 = 0x22;
    const VK_END: u32 = 0x23;
    const VK_HOME: u32 = 0x24;
    const VK_LEFT: u32 = 0x25;
    const VK_UP: u32 = 0x26;
    const VK_RIGHT: u32 = 0x27;
    const VK_DOWN: u32 = 0x28;
    const VK_INSERT: u32 = 0x2d;
    const VK_DELETE: u32 = 0x2e;

    let shift = mask & keysym::ShiftMask != 0;
    Some(match vk {
        VK_RETURN => keysym::XK_Return,
        VK_BACK => keysym::XK_BackSpace,
        VK_TAB if shift => keysym::XK_ISO_Left_Tab,
        VK_TAB => keysym::XK_Tab,
        VK_ESCAPE => keysym::XK_Escape,
        VK_SPACE => 0x20,
        VK_LEFT => keysym::XK_Left,
        VK_UP => keysym::XK_Up,
        VK_RIGHT => keysym::XK_Right,
        VK_DOWN => keysym::XK_Down,
        VK_HOME => keysym::XK_Home,
        VK_END => keysym::XK_End,
        VK_PRIOR => keysym::XK_Prior,
        VK_NEXT => keysym::XK_Next,
        VK_INSERT => keysym::XK_Insert,
        VK_DELETE => keysym::XK_Delete,
        0x30..=0x39 => vk as u64,
        0x41..=0x5a => vk as u64 + 0x20,
        0xba => 0x3b,
        0xbb => 0x3d,
        0xbc => 0x2c,
        0xbd => 0x2d,
        0xbe => 0x2e,
        0xbf => 0x2f,
        0xc0 => 0x60,
        0xdb => 0x5b,
        0xdc => 0x5c,
        0xdd => 0x5d,
        0xde => 0x27,
        0x70..=0x7b => keysym::XK_F1 + (vk as u64 - 0x70),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

fn clipboard_set(text: &[u8]) {
    let s = String::from_utf8_lossy(text);
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    unsafe {
        if OpenClipboard(0) == 0 {
            return;
        }
        EmptyClipboard();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem != 0 {
            let dst = GlobalLock(mem);
            if !dst.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, dst as *mut u8, bytes);
                GlobalUnlock(mem);
                if SetClipboardData(CF_UNICODETEXT, mem) == 0 {
                    // The clipboard did not take ownership; leak-on-failure is
                    // the documented behaviour here.
                }
            }
        }
        CloseClipboard();
    }
}

fn clipboard_get() -> Option<Vec<u8>> {
    unsafe {
        if OpenClipboard(0) == 0 {
            return None;
        }
        let mem = GetClipboardData(CF_UNICODETEXT);
        if mem == 0 {
            CloseClipboard();
            return None;
        }
        let src = GlobalLock(mem) as *const u16;
        if src.is_null() {
            CloseClipboard();
            return None;
        }
        let len = GlobalSize(mem) / 2;
        let mut wide = Vec::with_capacity(len);
        for i in 0..len {
            let c = *src.add(i);
            if c == 0 {
                break;
            }
            wide.push(c);
        }
        GlobalUnlock(mem);
        CloseClipboard();
        Some(String::from_utf16_lossy(&wide).into_bytes())
    }
}

// ---------------------------------------------------------------------------
// Window procedure
// ---------------------------------------------------------------------------

unsafe extern "system" fn wndproc(
    hwnd: sys::HWND,
    msg: sys::UINT,
    wparam: sys::WPARAM,
    lparam: sys::LPARAM,
) -> sys::LRESULT {
    match msg {
        sys::WM_PAINT => {
            let mut ps: sys::PAINTSTRUCT = std::mem::zeroed();
            sys::BeginPaint(hwnd, &mut ps);
            let app = app_ptr();
            if !app.is_null() {
                let app = &mut *app;
                app.tfulldirt();
                app.draw();
            }
            sys::EndPaint(hwnd, &ps);
            0
        }
        sys::WM_SIZE => {
            let width = (lparam & 0xffff) as i32;
            let height = ((lparam >> 16) & 0xffff) as i32;
            let app = app_ptr();
            if !app.is_null() && width > 0 && height > 0 {
                let app = &mut *app;
                let (cols, rows) = app.ww.compute_grid(width, height);
                app.win.w = width;
                app.win.h = height;
                app.win.tw = cols * app.win.cw;
                app.win.th = rows * app.win.ch;
                app.tresize(cols, rows);
                app.ttyresize(cols * app.win.cw, rows * app.win.ch);
                app.tfulldirt();
                app.draw();
            }
            0
        }
        WM_SETFOCUS => {
            let app = app_ptr();
            if !app.is_null() {
                let app = &mut *app;
                app.win.mode |= MODE_FOCUSED;
            }
            0
        }
        WM_KILLFOCUS => {
            let app = app_ptr();
            if !app.is_null() {
                let app = &mut *app;
                app.win.mode &= !MODE_FOCUSED;
            }
            0
        }
        sys::WM_CLOSE => {
            let app = app_ptr();
            if !app.is_null() {
                (*app).ww.closing = true;
            }
            sys::DestroyWindow(hwnd);
            0
        }
        sys::WM_DESTROY => {
            sys::PostQuitMessage(0);
            0
        }
        sys::WM_KEYDOWN => {
            let app = app_ptr();
            if !app.is_null() {
                (*app).on_key(wparam as u32);
            }
            0
        }
        sys::WM_CHAR => {
            let app = app_ptr();
            if !app.is_null() {
                if let Some(c) = char::from_u32(wparam as u32) {
                    let mut buf = [0u8; 4];
                    let text = c.encode_utf8(&mut buf).as_bytes().to_vec();
                    (*app).ttywrite(&text, true);
                }
            }
            0
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP => {
            let app = app_ptr();
            if !app.is_null() {
                (*app).on_mouse(msg, wparam, lparam);
            }
            0
        }
        sys::WM_MOUSEWHEEL => {
            let app = app_ptr();
            if !app.is_null() {
                let delta = ((wparam >> 16) & 0xffff) as i16;
                (*app).on_wheel(delta, lparam);
            }
            0
        }
        WM_TIMER => {
            // Cursor blinking and image animation.
            let app = app_ptr();
            if !app.is_null() {
                let app = &mut *app;
                app.redraw();
            }
            0
        }
        _ => sys::DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

impl State {
    fn compute_grid(&self, width: i32, height: i32) -> (i32, i32) {
        let (cw, ch) = self.cell;
        if cw <= 0 || ch <= 0 {
            return (1, 1);
        }
        let border = 2 * config::BORDERPX;
        (
            ((width - border) / cw).max(1),
            ((height - border) / ch).max(1),
        )
    }

    /// Blit the back buffer into the window.
    fn present(&mut self) {
        let (Some(back), hwnd) = (self.back.as_ref(), self.hwnd) else {
            return;
        };
        unsafe {
            let hdc = sys::GetDC(hwnd);
            if hdc != 0 {
                sys::BitBlt(
                    hdc,                 // destination
                    0,                   // x
                    0,                   // y
                    back.width(),        // width
                    back.height(),       // height
                    back.dc(),           // source
                    0,                   // source x
                    0,                   // source y
                    SRCCOPY,             // raster operation
                );
                sys::ReleaseDC(hwnd, hdc);
            }
        }
    }

    fn write_pty(&mut self, bytes: &[u8]) {
        if let Some(pty) = self.pty.as_mut() {
            let mut sent = 0;
            while sent < bytes.len() {
                match pty.write(&bytes[sent..]) {
                    Ok(0) => break,
                    Ok(n) => sent += n,
                    Err(_) => break,
                }
            }
        }
    }

    fn screenshot(&self, path: &std::path::Path) -> std::io::Result<()> {
        let (Some(back), hwnd) = (self.back.as_ref(), self.hwnd) else {
            return Err(std::io::Error::other("no back buffer"));
        };
        let capture = Dib::new(back.width(), back.height())?;
        unsafe {
            if sys::PrintWindow(hwnd, capture.dc(), sys::PW_CLIENTONLY) == 0 {
                return Err(sys::last_error());
            }
        }
        capture.save_png(path)
    }
}

// ---------------------------------------------------------------------------
// The frontend interface the core expects
// ---------------------------------------------------------------------------

impl App {
    /// Create the fonts, the window and the back buffer.
    pub fn xinit(&mut self, cols: i32, rows: i32) {
        let (family, size) = parse_font(config::FONT);
        let fonts = match FontSet::new(&family, size) {
            Ok(f) => f,
            Err(e) => die(&format!("could not create a font: {e}\n")),
        };
        let (cw, ch) = (fonts.cell_width(), fonts.cell_height());
        self.win.cw = cw;
        self.win.ch = ch;
        self.ww.cell = (cw, ch);

        let width = cols * cw + 2 * config::BORDERPX;
        let height = rows * ch + 2 * config::BORDERPX;

        if let Err(e) = Dib::new(width, height) {
            die(&format!("could not create the back buffer: {e}\n"));
        }

        unsafe {
            self.ww.instance = sys::GetModuleHandleW(ptr::null());
            let name = sys::wide("st-rs");
            let class = sys::WNDCLASSW {
                style: sys::CS_HREDRAW | sys::CS_VREDRAW,
                lpfn_wnd_proc: Some(wndproc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: self.ww.instance,
                h_icon: 0,
                h_cursor: 0,
                hbr_background: 0,
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: name.as_ptr(),
            };
            sys::RegisterClassW(&class);
            self.ww.class_name = name;

            let title = sys::wide("st");
            let hwnd = sys::CreateWindowExW(
                0,
                self.ww.class_name.as_ptr(),
                title.as_ptr(),
                sys::WS_OVERLAPPEDWINDOW,
                sys::CW_USEDEFAULT,
                sys::CW_USEDEFAULT,
                width,
                height,
                0,
                0,
                self.ww.instance,
                ptr::null_mut(),
            );
            if hwnd == 0 {
                die(&format!(
                    "could not create the window: {}\n",
                    sys::last_error()
                ));
            }
            self.ww.hwnd = hwnd;
            sys::ShowWindow(hwnd, sys::SW_SHOW);
            sys::UpdateWindow(hwnd);
            SetTimer(hwnd, 1, 500, ptr::null_mut());
        }

        self.ww.fonts = Some(fonts);
        self.ww.back = match Dib::new(width, height) {
            Ok(d) => Some(d),
            Err(e) => die(&format!("could not create the back buffer: {e}\n")),
        };

        self.win.w = width;
        self.win.h = height;
        self.win.tw = cols * cw;
        self.win.th = rows * ch;
        self.xloadcols();
        self.win.mode |= MODE_VISIBLE | MODE_FOCUSED;

        // `x.rs` starts the shell from its `xinit` as well: the pty needs the
        // geometry and the caller's option handling, not the window.
        // `config::SHELL` defaults to a POSIX path, which means nothing here;
        // the console shell is %COMSPEC% unless the configuration names a
        // Windows program.
        let configured = config::SHELL;
        let cmd = if configured.is_empty() || configured.starts_with('/') {
            std::env::var("COMSPEC")
                .unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_string())
        } else {
            configured.to_string()
        };
        let args = if self.opts.cmd.is_empty() {
            None
        } else {
            Some(self.opts.cmd.clone())
        };
        let line = self.opts.line.clone();
        let io = self.opts.io.clone();
        self.ttynew(line.as_ref(), &cmd, io.as_ref(), args.as_deref());
        self.ttyresize(cols * cw, rows * ch);
    }

    /// Environment for the child; `xsetenv` in `x.rs` does the X11 part.
    pub fn xsetenv(&mut self) {
        std::env::set_var("TERM", config::TERMNAME);
    }

    pub fn xloadcols(&mut self) {
        let len = config::COLORNAME.len().max(DEFAULTFG as usize + 2);
        self.ww.palette = (0..len).map(palette_entry).collect();
    }

    pub fn xgetcolor(&self, x: i32) -> Option<(u8, u8, u8)> {
        self.ww.palette.get(x as usize).copied()
    }

    pub fn xsetcolorname(&mut self, x: i32, name: Option<&[u8]>) -> i32 {
        let Some(slot) = self.ww.palette.get_mut(x as usize) else {
            return 1;
        };
        let parsed = name
            .and_then(|n| std::str::from_utf8(n).ok())
            .and_then(parse_colour)
            .unwrap_or_else(|| palette_entry(x as usize));
        *slot = parsed;
        self.tfulldirt();
        0
    }

    pub fn xstartdraw(&self) -> bool {
        self.win_is_set(MODE_VISIBLE)
    }

    /// Repaint one row segment into the back buffer.
    pub fn xdrawline(&mut self, line: &[Glyph], x1: i32, y1: i32, x2: i32) {
        let start = x1.max(0) as usize;
        let end = (x2 as usize).min(line.len());
        if start >= end || y1 < 0 || y1 >= self.term.row {
            return;
        }
        // Resolve the glyphs first: the selection test borrows all of `self`,
        // which cannot overlap with the back buffer borrow below.
        let mut cells = Vec::with_capacity(end - start);
        for x in start..end {
            let mut glyph = line[x];
            if self.selected(x as i32, y1) {
                glyph.mode ^= ATTR_REVERSE;
            }
            cells.push(cell_of(&glyph, &self.ww.palette));
        }
        let Some(fonts) = self.ww.fonts.take() else {
            return;
        };
        if let Some(back) = self.ww.back.as_mut() {
            render::draw_row(back, &fonts, y1, start, &cells);
        }
        self.ww.fonts = Some(fonts);
    }

    pub fn xfinishdraw(&mut self) {
        self.ww.present();
    }

    pub fn xdrawglyph(&mut self, g: Glyph, x: i32, y: i32) {
        self.xdrawline(&[g], x, y, x + 1);
    }

    pub fn xdrawcursor(&mut self, cx: i32, cy: i32, g: Glyph, _ox: i32, _oy: i32, og: Glyph) {
        let Some(fonts) = self.ww.fonts.take() else {
            return;
        };
        let palette = &self.ww.palette;
        let cell = cell_of(&g, palette);
        let colour = resolve(og.fg, palette);
        if let Some(back) = self.ww.back.as_mut() {
            render::draw_cursor(back, &fonts, cy, cx.max(0) as usize, cell, colour);
        }
        self.ww.fonts = Some(fonts);
    }

    pub fn xsetcursor(&mut self, cursor: i32) -> bool {
        if !(0..=8).contains(&cursor) {
            return true;
        }
        self.win.cursor = if cursor > 0 {
            cursor as u32
        } else {
            config::CURSORSTYLE
        };
        self.cursorblinks = matches!(self.win.cursor, 0 | 1 | 3 | 5 | 7);
        false
    }

    pub fn xsetmode(&mut self, set: bool, flags: u32) {
        modbit_u(&mut self.win.mode, set, flags);
    }

    pub fn xsettitle(&mut self, p: Option<&[u8]>) {
        let title = p
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("st")
            .to_string();
        if self.ww.hwnd != 0 {
            let wide = sys::wide(&title);
            unsafe { sys::SetWindowTextW(self.ww.hwnd, wide.as_ptr()) };
        }
    }

    pub fn xseticontitle(&mut self, p: Option<&[u8]>) {
        self.xsettitle(p);
    }

    pub fn xsetpointermotion(&mut self, _set: bool) {}

    pub fn xbell(&mut self) {
        if config::BELLVOLUME != 0 {
            unsafe { MessageBeep(0xFFFF_FFFF) };
        }
    }

    pub fn xximspot(&mut self, _x: i32, _y: i32) {}

    pub fn xsetsel(&mut self, s: Vec<u8>) {
        self.ww.clipboard = Some(s.clone());
        clipboard_set(&s);
    }

    pub fn xclipcopy(&mut self) {
        if let Some(text) = self.getsel() {
            self.ww.clipboard = Some(text.clone());
            clipboard_set(&text);
        }
    }

    // ---------------------------------------------------------------------
    // Key tables: the same lookups as `x.rs`, keyed on the keysym derived
    // from the virtual key.
    // ---------------------------------------------------------------------

    pub fn match_mask(&self, mask: u32, state: u32) -> bool {
        // Same rule as `x.rs`: XK_ANY_MOD is "no modifier required", not a bit
        // test, and the ignored modifiers never take part.
        mask == config::XK_ANY_MOD || mask == (state & !config::IGNOREMOD)
    }

    pub fn hotkey(&self, k: u64, state: u32) -> Option<&'static [u8]> {
        let state = state & !(config::IGNOREMOD | LockMask);
        config::HOTKEYS
            .iter()
            .find(|hk| hk.keysym == k && (hk.mask == config::XK_ANY_MOD || hk.mask == state))
            .map(|hk| hk.seq)
    }

    pub fn kmap(&self, k: u64, state: u32) -> Option<&'static [u8]> {
        let mut i = 0usize;
        while i < config::MAPPEDKEYS.len() {
            if config::MAPPEDKEYS[i] == k {
                break;
            }
            i += 1;
        }
        if i == config::MAPPEDKEYS.len() && (k & 0xFFFF) < 0xFD00 {
            return None;
        }
        for kp in config::KEY {
            if kp.k != k || !self.match_mask(kp.mask, state) {
                continue;
            }
            if if self.win_is_set(MODE_APPKEYPAD) {
                kp.appkey < 0
            } else {
                kp.appkey > 0
            } {
                continue;
            }
            if self.win_is_set(MODE_NUMLOCK) && kp.appkey == 2 {
                continue;
            }
            if if self.win_is_set(MODE_APPCURSOR) {
                kp.appcursor < 0
            } else {
                kp.appcursor > 0
            } {
                continue;
            }
            return Some(kp.s);
        }
        None
    }

    fn on_key(&mut self, vk: u32) {
        let mask = modifier_mask();
        let Some(keysym) = keysym_of(vk, mask) else {
            return;
        };
        if let Some(seq) = self.hotkey(keysym, mask) {
            self.ttywrite(&seq.to_vec(), true);
            return;
        }
        if let Some(seq) = self.kmap(keysym, mask) {
            self.ttywrite(&seq.to_vec(), true);
            return;
        }
        // Ctrl+<letter> and the control keys the key table leaves out.
        let ctrl = mask & ControlMask != 0;
        let shift = mask & ShiftMask != 0;
        if ctrl && shift && keysym == 0x76 {
            // Ctrl+Shift+V pastes.
            if let Some(text) = clipboard_get() {
                self.ttywrite(&text, true);
            }
            return;
        }
        if ctrl {
            if let Some(c) = char::from_u32(keysym as u32) {
                if c.is_ascii_alphabetic() {
                    let b = [(c.to_ascii_lowercase() as u8) - b'a' + 1];
                    self.ttywrite(&b, true);
                }
            }
        }
    }

    /// One Win32 mouse message, in the shared state machine's terms.
    fn on_mouse(&mut self, msg: sys::UINT, wparam: sys::WPARAM, lparam: sys::LPARAM) {
        let state = modifier_mask()
            | match wparam as u32 {
                0x0001 => Button1Mask,
                0x0002 => Button2Mask,
                0x0010 => Button3Mask,
                _ => 0,
            };
        let (kind, button) = match msg {
            WM_LBUTTONDOWN => (Kind::Press, Button1),
            WM_LBUTTONUP => (Kind::Release, Button1),
            WM_MBUTTONDOWN => (Kind::Press, Button2),
            WM_MBUTTONUP => (Kind::Release, Button2),
            WM_RBUTTONDOWN => (Kind::Press, Button3),
            WM_RBUTTONUP => (Kind::Release, Button3),
            _ => (Kind::Motion, 0),
        };
        let m = Mouse {
            x: (lparam as i32) & 0xffff,
            y: ((lparam as i32) >> 16) & 0xffff,
            button,
            state,
            kind,
            time: 0,
        };
        if self.ww.selftest.is_some() {
            println!(
                "selftest: mouse msg {msg:#06x} -> kind {:?} button {} at ({}, {}) state {state:#x}",
                kind, button, m.x, m.y
            );
        }
        self.mouse(&m);
        if self.ww.selftest.is_some() {
            println!(
                "selftest:   selection mode {} ob ({}, {}) oe ({}, {}) buttons {}",
                self.sel.mode, self.sel.ob.x, self.sel.ob.y, self.sel.oe.x, self.sel.oe.y, self.buttons
            );
        }
        if kind != Kind::Press {
            self.tfulldirt();
            self.redraw();
        }
    }

    /// The wheel is buttons 4 and 5 in X11 terms, so it goes through the same
    /// press/release pair: the application gets it when it asked for mouse
    /// reporting, otherwise it scrolls the history.
    fn on_wheel(&mut self, delta: i16, lparam: sys::LPARAM) {
        let clicks = (delta / 120).clamp(-5, 5);
        if clicks == 0 {
            return;
        }
        let mut point = sys::POINT {
            x: (lparam as i32) & 0xffff,
            y: ((lparam as i32) >> 16) & 0xffff,
        };
        unsafe { ScreenToClient(self.ww.hwnd, &mut point) };
        let button = if clicks > 0 { Button4 } else { Button5 };
        for _ in 0..clicks.abs() {
            let press = Mouse {
                x: point.x,
                y: point.y,
                button,
                state: modifier_mask(),
                kind: Kind::Press,
                time: 0,
            };
            self.mouse(&press);
            let release = Mouse {
                kind: Kind::Release,
                ..press
            };
            self.mouse(&release);
        }
        self.tfulldirt();
        self.redraw();
    }

    // ---------------------------------------------------------------------
    // Shell / pty (ConPTY)
    // ---------------------------------------------------------------------

    pub fn ttynew(
        &mut self,
        line: Option<&CString>,
        cmd: &str,
        out: Option<&CString>,
        args: Option<&[CString]>,
    ) -> i32 {
        if line.is_some() {
            die("attaching a serial line is not supported on Windows\n");
        }
        if let Some(o) = out {
            if o.as_bytes() != b"-" {
                let path = String::from_utf8_lossy(o.as_bytes()).into_owned();
                let _ = std::fs::File::create(&path);
                self.term.mode |= MODE_PRINT;
            }
        }

        let command = match args {
            Some(a) if !a.is_empty() => a
                .iter()
                .map(|s| String::from_utf8_lossy(s.as_bytes()).into_owned())
                .collect::<Vec<_>>()
                .join(" "),
            _ => {
                let shell = std::env::var("COMSPEC")
                    .unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_string());
                if cmd.is_empty() {
                    shell
                } else {
                    cmd.to_string()
                }
            }
        };

        let cols = self.term.col.max(1) as u16;
        let rows = self.term.row.max(1) as u16;
        match Pty::spawn(&command, cols, rows) {
            Ok(pty) => {
                self.ww.pty = Some(pty);
                1
            }
            Err(e) => die(&format!("could not start '{command}': {e}\n")),
        }
    }

    /// Read whatever the console produced and hand it to the parser.
    pub fn ttyread(&mut self) -> usize {
        let cap = self.ttybuf.len();
        let Some(pty) = self.ww.pty.as_mut() else {
            return 0;
        };
        if self.ttybuflen >= cap {
            return 0;
        }
        let room = cap - self.ttybuflen;
        let n = match pty.read(
            &mut self.ttybuf[self.ttybuflen..self.ttybuflen + room],
            Some(Duration::from_millis(0)),
        ) {
            Ok(0) => {
                self.ww.closing = true;
                return 0;
            }
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return 0,
            Err(_) => {
                self.ww.closing = true;
                return 0;
            }
        };
        self.ttybuflen += n;
        let data = self.ttybuf[..self.ttybuflen].to_vec();
        let written = self.twrite(&data, self.ttybuflen as i32, false) as usize;
        self.ttybuflen -= written;
        if self.ttybuflen > 0 {
            self.ttybuf
                .copy_within(written..written + self.ttybuflen, 0);
        }
        n
    }

    pub fn ttywrite(&mut self, s: &[u8], may_echo: bool) {
        if self.term.scr != 0 {
            self.kscrolldown(&Arg::i(i32::MAX));
        }
        if may_echo && self.is_set(MODE_ECHO) {
            self.twrite(s, s.len() as i32, true);
        }
        self.ww.write_pty(s);
    }

    pub fn ttyresize(&mut self, tw: i32, th: i32) {
        if let Some(pty) = self.ww.pty.as_mut() {
            let cols = self.term.col.max(1) as u16;
            let rows = self.term.row.max(1) as u16;
            let _ = pty.resize(cols, rows);
        }
        let _ = (tw, th);
    }

    pub fn ttyhangup(&mut self) {
        if let Some(pty) = self.ww.pty.as_mut() {
            pty.hangup();
        }
    }

    // ---------------------------------------------------------------------
    // Event loop
    // ---------------------------------------------------------------------

    pub fn run(&mut self) {
        let mut painted = false;
        loop {
            if !pump_messages() || self.ww.closing {
                break;
            }

            let mut produced = 0usize;
            loop {
                let n = self.ttyread();
                if n == 0 {
                    break;
                }
                produced += n;
            }
            if produced > 0 {
                self.redraw();
                self.ww.present();
                painted = true;
            } else if !painted {
                self.redraw();
                self.ww.present();
                painted = true;
            }

            if self.drive_selftest() {
                break;
            }

            idle();
        }
        self.ttyhangup();
    }
}

fn pump_messages() -> bool {
    unsafe {
        let mut msg: sys::MSG = std::mem::zeroed();
        while sys::PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                return false;
            }
            sys::TranslateMessage(&msg);
            sys::DispatchMessageW(&msg);
        }
    }
    true
}

fn idle() {
    unsafe {
        MsgWaitForMultipleObjectsEx(0, ptr::null(), POLL_MS, QS_ALLINPUT, 0);
    }
}

// ---------------------------------------------------------------------------
// Actions that `config.rs` binds to keys and mouse buttons
// ---------------------------------------------------------------------------

impl App {
    /// Paste the Windows clipboard into the terminal.
    pub fn selpaste(&mut self, _arg: &Arg) {
        if let Some(text) = clipboard_get() {
            self.ttywrite(&text, true);
        }
    }

    /// The clipboard and the primary selection are the same thing here.
    pub fn clippaste(&mut self, arg: &Arg) {
        self.selpaste(arg);
    }

    pub fn numlock(&mut self, _dummy: &Arg) {
        self.win.mode ^= MODE_NUMLOCK;
    }

    pub fn ttysend(&mut self, arg: &Arg) {
        if let ArgVal::S(s) = arg.0 {
            self.ttywrite(s, true);
        }
    }

    pub fn zoom(&mut self, arg: &Arg) {
        if let ArgVal::F(f) = arg.0 {
            let target = (self.usedfontsize + config::FONT_SIZE_STEP as f64 * f as f64)
                .clamp(config::FONT_SIZE_MIN as f64, config::FONT_SIZE_MAX as f64);
            self.zoomabs(target);
        }
    }

    pub fn zoomreset(&mut self, _arg: &Arg) {
        if self.defaultfontsize > 0.0 {
            self.zoomabs(self.defaultfontsize);
        }
    }

    /// Recompute the grid from the configured geometry and the cell size.
    pub fn cresize(&mut self, tw: i32, th: i32) {
        let (cols, rows) = if tw > 0 && th > 0 {
            let (cw, ch) = (self.win.cw.max(1), self.win.ch.max(1));
            let border = 2 * config::BORDERPX;
            (((tw - border) / cw).max(1), ((th - border) / ch).max(1))
        } else {
            (self.term.col, self.term.row)
        };
        self.tresize(cols, rows);
        self.ttyresize(cols * self.win.cw, rows * self.win.ch);

        let width = cols * self.win.cw + 2 * config::BORDERPX;
        let height = rows * self.win.ch + 2 * config::BORDERPX;
        self.win.w = width;
        self.win.h = height;
        self.win.tw = cols * self.win.cw;
        self.win.th = rows * self.win.ch;
        if let Some(back) = self.ww.back.as_mut() {
            let _ = back.resize(width, height);
        } else if let Ok(d) = Dib::new(width, height) {
            self.ww.back = Some(d);
        }
        self.tfulldirt();
    }

    /// Recreate the fonts at `fontsize` and let the grid follow.
    pub fn zoomabs(&mut self, fontsize: f64) {
        if fontsize <= 0.0 || (fontsize - self.usedfontsize).abs() < f64::EPSILON {
            return;
        }
        let (family, _) = parse_font(config::FONT);
        let fonts = match FontSet::new(&family, fontsize.round() as i32) {
            Ok(f) => f,
            Err(_) => return,
        };
        let (cw, ch) = (fonts.cell_width(), fonts.cell_height());
        self.ww.cell = (cw, ch);
        self.ww.fonts = Some(fonts);
        self.win.cw = cw;
        self.win.ch = ch;
        self.usedfontsize = fontsize;
        self.cresize(0, 0);
        self.tfulldirt();
        self.redraw();
    }

    /// Open another terminal in the same directory.
    pub fn newterm(&mut self, _arg: &Arg) {
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(_) => return,
        };
        let dir = self
            .cwd
            .as_ref()
            .map(|d| String::from_utf8_lossy(d).into_owned());
        let mut cmd = std::process::Command::new(exe);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        let _ = cmd.spawn();
    }

    /// Clickable URLs: the X11 build spawns the configured handler.
    pub fn followurl(&mut self, _row: i32, _col: i32) {}

    /// Directory for a new terminal, from the shell's OSC 7 report.
    pub fn newterm_dir(&self) -> Option<std::path::PathBuf> {
        self.cwd
            .as_ref()
            .map(|d| std::path::PathBuf::from(String::from_utf8_lossy(d).into_owned()))
    }

    /// Copy the selection to the clipboard.
    pub fn clipcopy(&mut self, _dummy: &Arg) {
        self.xclipcopy();
    }

    /// Own the selection: on Windows that means writing the clipboard.
    pub fn setsel(&mut self, s: Option<Vec<u8>>, _t: u64) {
        if let Some(text) = s {
            self.ww.clipboard = Some(text.clone());
            clipboard_set(&text);
        }
    }
}

// ---------------------------------------------------------------------------
// Scripted self test
// ---------------------------------------------------------------------------

impl App {
    /// Drive the self test one step. Returns true when it finished.
    ///
    /// The script posts real window messages, so it exercises the same path a
    /// user does: `WM_CHAR`/`WM_KEYDOWN` to the pty, the shell, the parser, the
    /// renderer, and Win32 mouse messages into the selection state machine.
    fn drive_selftest(&mut self) -> bool {
        let Some(mut test) = self.ww.selftest.take() else {
            return false;
        };
        let hwnd = self.ww.hwnd;

        match test.phase {
            0 => {
                for ch in format!("echo {SELFTEST_TEXT}").chars() {
                    unsafe { PostMessageW(hwnd, sys::WM_CHAR, ch as sys::WPARAM, 1) };
                }
                unsafe { PostMessageW(hwnd, sys::WM_KEYDOWN, 0x0d, 0) };
                println!("selftest: typed 'echo {SELFTEST_TEXT}' and Return");
                test.phase = 1;
                test.phase_started = Instant::now();
            }
            1 => {
                if let Some((row, col)) = self.find_in_buffer(SELFTEST_TEXT) {
                    println!("selftest: the shell echoed it at row {row}, column {col}");
                    self.drag_select(row, col, SELFTEST_TEXT.len() as i32);
                    test.phase = 2;
                    test.phase_started = Instant::now();
                } else if test.phase_started.elapsed() > Duration::from_secs(30) {
                    println!("selftest: FAIL: the typed command never came back from the shell");
                    let _ = self.ww.screenshot(&test.path);
                    std::process::exit(1);
                }
            }
            _ => {
                let selected = self.getsel().unwrap_or_default();
                let text = String::from_utf8_lossy(&selected).into_owned();
                let ok = text.contains(SELFTEST_TEXT);
                match self.ww.screenshot(&test.path) {
                    Ok(()) => println!("selftest: wrote {}", test.path.display()),
                    Err(e) => println!("selftest: could not capture: {e}"),
                }
                println!("selftest: selection {text:?}");
                if !ok {
                    println!("selftest: FAIL: the mouse drag did not select the text");
                    std::process::exit(1);
                }
                println!("selftest: PASS: keyboard reached the shell, mouse selected the text");
                return true;
            }
        }

        self.ww.selftest = Some(test);
        false
    }

    /// Where a piece of text sits on the visible screen.
    fn find_in_buffer(&self, needle: &str) -> Option<(i32, i32)> {
        let needle: Vec<char> = needle.chars().collect();
        for row in 0..self.term.row as usize {
            let line = &self.term.line[row];
            let text: Vec<char> = line
                .iter()
                .filter(|g| g.mode & ATTR_WDUMMY == 0)
                .map(|g| char::from_u32(g.u).unwrap_or(' '))
                .collect();
            if text.len() < needle.len() {
                continue;
            }
            for start in 0..=(text.len() - needle.len()) {
                if text[start..start + needle.len()] == needle[..] {
                    return Some((row as i32, start as i32));
                }
            }
        }
        None
    }

    /// Press on the first character, drag past the last one, release.
    fn drag_select(&mut self, row: i32, col: i32, len: i32) {
        let (cw, ch) = (self.win.cw.max(1), self.win.ch.max(1));
        let border = config::BORDERPX;
        let x0 = col * cw + border + 1;
        let y0 = row * ch + border + ch / 2;
        let x1 = (col + len) * cw + border - 1;
        let hwnd = self.ww.hwnd;
        unsafe {
            let a = PostMessageW(hwnd, WM_LBUTTONDOWN, 1, lparam(x0, y0));
            let b = PostMessageW(hwnd, WM_MOUSEMOVE, 1, lparam(x1, y0));
            let c = PostMessageW(hwnd, WM_LBUTTONUP, 0, lparam(x1, y0));
            if a == 0 || b == 0 || c == 0 {
                println!(
                    "selftest: posting failed: {a}/{b}/{c}: {}",
                    sys::last_error()
                );
            }
        }
        println!("selftest: dragged from ({x0},{y0}) to ({x1},{y0})");
    }
}
