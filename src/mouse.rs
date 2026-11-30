//! Mouse handling: selection and reporting to the application.
//!
//! The logic is the same for both frontends, only the event source differs
//! (X11 button events versus Win32 window messages), so it lives here with a
//! plain input instead of an `XEvent`:
//!
//! * a press either goes to the application (`MODE_MOUSE`), or runs a
//!   configured shortcut, or starts or snaps a selection
//! * motion extends the selection, or reports motion to the application
//! * a release ends the drag and hands the selection to the frontend
//!
//! Button numbers follow X11: 1 left, 2 middle, 3 right, 4/5 wheel.

use std::time::Instant;

use crate::app::*;
use crate::config;
use crate::keysym::*;

/// What produced the event.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Press,
    Release,
    Motion,
}

/// A mouse event in the form both frontends can produce.
#[derive(Clone, Copy)]
pub struct Mouse {
    /// X of the pointer in window pixels, border included.
    pub x: i32,
    /// Y of the pointer in window pixels, border included.
    pub y: i32,
    /// X11 button number; ignored for motion.
    pub button: u32,
    /// Modifier mask, in X11 numbering.
    pub state: u32,
    pub kind: Kind,
    /// Event time, used as the selection timestamp on X11; 0 is fine elsewhere.
    pub time: u64,
}

impl App {
    fn evcol_xy(&self, x: i32) -> i32 {
        let x = x - config::BORDERPX;
        limit(x, 0, self.win.tw - 1) / self.win.cw
    }

    fn evrow_xy(&self, y: i32) -> i32 {
        let y = y - config::BORDERPX;
        limit(y, 0, self.win.th - 1) / self.win.ch
    }

    /// Dispatch one event.
    pub fn mouse(&mut self, m: &Mouse) {
        match m.kind {
            Kind::Press => self.bpress_at(m),
            Kind::Release => self.brelease_at(m),
            Kind::Motion => self.bmotion_at(m),
        }
    }

    /// Extend the selection to the pointer and, when the drag ends, tell the
    /// frontend which text it holds.
    fn mousesel(&mut self, m: &Mouse, done: bool) {
        let mut seltype = SEL_REGULAR;
        let state = m.state & !(Button1Mask | config::FORCEMOUSEMOD);

        for type_ in 1..config::SELMASKS.len() {
            if self.match_mask(config::SELMASKS[type_], state) {
                seltype = type_ as i32;
                break;
            }
        }

        let col = self.evcol_xy(m.x);
        let row = self.evrow_xy(m.y);
        self.selextend(col, row, seltype, done);
        if done {
            let s = self.getsel();
            self.setsel(s, m.time);
        }
    }

    /// Send the event to the application when it asked for mouse reporting.
    fn mousereport(&mut self, m: &Mouse) {
        let x = self.evcol_xy(m.x);
        let y = self.evrow_xy(m.y);
        let state = m.state;

        let (btn, mut code): (i32, i32);

        if m.kind == Kind::Motion {
            if x == self.mouse_ox && y == self.mouse_oy {
                return;
            }
            if !self.win_is_set(MODE_MOUSEMOTION) && !self.win_is_set(MODE_MOUSEMANY) {
                return;
            }
            if self.win_is_set(MODE_MOUSEMOTION) && self.buttons == 0 {
                return;
            }
            let mut b = 1i32;
            while b <= 11 && self.buttons & (1 << (b - 1)) == 0 {
                b += 1;
            }
            btn = b; // 12 if none pressed
            code = 32;
        } else {
            let b = m.button as i32;
            if !(1..=11).contains(&b) {
                return;
            }
            if m.kind == Kind::Release {
                if self.win_is_set(MODE_MOUSEX10) {
                    return;
                }
                if b == 4 || b == 5 {
                    return;
                }
            }
            btn = b;
            code = 0;
        }

        self.mouse_ox = x;
        self.mouse_oy = y;

        if (!self.win_is_set(MODE_MOUSESGR) && m.kind == Kind::Release) || btn == 12 {
            code += 3;
        } else if btn >= 8 {
            code += 128 + btn - 8;
        } else if btn >= 4 {
            code += 64 + btn - 4;
        } else {
            code += btn - 1;
        }

        if !self.win_is_set(MODE_MOUSEX10) {
            code += if state & ShiftMask != 0 { 4 } else { 0 }
                + if state & Mod1Mask != 0 { 8 } else { 0 }
                + if state & ControlMask != 0 { 16 } else { 0 };
        }

        if self.win_is_set(MODE_MOUSESGR) {
            let buf = format!(
                "\x1b[<{};{};{}{}",
                code,
                x + 1,
                y + 1,
                if m.kind == Kind::Release { 'm' } else { 'M' }
            );
            self.ttywrite(buf.as_bytes(), false);
        } else if x < 223 && y < 223 {
            let mut out = Vec::with_capacity(6);
            out.extend_from_slice(b"\x1b[M");
            out.push((32 + code) as u8);
            out.push((32 + x + 1) as u8);
            out.push((32 + y + 1) as u8);
            self.ttywrite(&out, false);
        }
    }

    fn bpress_at(&mut self, m: &Mouse) {
        let btn = m.button;

        if (1..=11).contains(&(btn as i32)) {
            self.buttons |= 1 << (btn - 1);
        }

        // On the alternate screen the wheel belongs to the application:
        // scrollback can only show the hidden main screen there.  Even the
        // force-mouse modifier must not take the wheel away from full-screen
        // programs (they use it to scroll their own transcript).
        let wheel = btn == Button4 || btn == Button5;
        let forced = m.state & config::FORCEMOUSEMOD != 0;
        if self.win_is_set(MODE_MOUSE) && (!forced || (wheel && self.is_set(MODE_ALTSCREEN))) {
            self.mousereport(m);
            return;
        }

        if self.mouseaction(m, false) {
            return;
        }

        if btn == Button1 {
            let now = Instant::now();
            let snap = if now
                .saturating_duration_since(self.clicks.previous)
                .as_millis()
                <= config::TRIPLECLICKTIMEOUT as u128
            {
                SNAP_LINE
            } else if now
                .saturating_duration_since(self.clicks.last)
                .as_millis()
                <= config::DOUBLECLICKTIMEOUT as u128
            {
                SNAP_WORD
            } else {
                0
            };
            self.clicks.previous = self.clicks.last;
            self.clicks.last = now;

            let col = self.evcol_xy(m.x);
            let row = self.evrow_xy(m.y);
            self.selstart(col, row, snap);
        }
    }

    fn brelease_at(&mut self, m: &Mouse) {
        let btn = m.button;

        if (1..=11).contains(&(btn as i32)) {
            self.buttons &= !(1 << (btn - 1));
        }

        let wheel = btn == Button4 || btn == Button5;
        let forced = m.state & config::FORCEMOUSEMOD != 0;
        if self.win_is_set(MODE_MOUSE) && (!forced || (wheel && self.is_set(MODE_ALTSCREEN))) {
            self.mousereport(m);
            return;
        }

        if self.mouseaction(m, true) {
            return;
        }
        if btn == Button1 {
            self.mousesel(m, true);
        }
    }

    fn bmotion_at(&mut self, m: &Mouse) {
        if self.win_is_set(MODE_MOUSE) && m.state & config::FORCEMOUSEMOD == 0 {
            self.mousereport(m);
            return;
        }
        self.mousesel(m, false);
    }

    fn buttonmask(button: u32) -> u32 {
        match button {
            Button1 => Button1Mask,
            Button2 => Button2Mask,
            Button3 => Button3Mask,
            Button4 => Button4Mask,
            Button5 => Button5Mask,
            _ => 0,
        }
    }

    /// Run the action bound to this button, if any.
    fn mouseaction(&mut self, m: &Mouse, release: bool) -> bool {
        let state = m.state & !Self::buttonmask(m.button);

        // Ctrl+Click on a URL opens it (Ctrl-hover underlines URLs).
        if !release
            && m.button == Button1
            && (self.match_mask(ControlMask, state)
                || self.match_mask(ControlMask, state & !config::FORCEMOUSEMOD))
        {
            let row = self.evrow_xy(m.y);
            let col = self.evcol_xy(m.x);
            self.followurl(row, col);
            return true;
        }

        let altscreen = self.is_set(MODE_ALTSCREEN);
        for ms in config::MSHORTCUTS {
            if ms.release == release
                && ms.button == m.button
                && (ms.altscrn == 0
                    || (ms.altscrn > 0 && altscreen)
                    || (ms.altscrn < 0 && !altscreen))
                && (self.match_mask(ms.mask, state)
                    || self.match_mask(ms.mask, state & !config::FORCEMOUSEMOD))
            {
                (ms.func)(self, &ms.arg);
                return true;
            }
        }
        false
    }
}
