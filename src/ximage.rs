//! Drawing kitty graphics protocol images with XRender.
//!
//! Every frame that is displayed is uploaded once to a 32-bit pixmap and
//! composited onto the back buffer, scaled with a picture transform.  While
//! any image is placed the whole screen is redrawn in layers, as kitty does:
//!
//! 1. the default background,
//! 2. images with a z-index below `INT32_MIN / 2`,
//! 3. cell backgrounds,
//! 4. other images with a negative z-index,
//! 5. text,
//! 6. images with z-index 0 or more.
//!
//! Unicode placeholder cells are drawn as the matching slice of the image of
//! their virtual placement, in the layer of its z-index.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::os::raw::{c_char, c_int, c_uint, c_ulong};
use std::ptr;

use x11::xft::{XftColor, XftDrawPicture, XftDrawRect};
use x11::xlib::*;
use x11::xrender::*;

use crate::app::*;
use crate::config;
use crate::config::{DEFAULTBG, DEFAULTFG};
use crate::graphics::{self, Geom, Z_BELOW_BG};

struct Upload {
    pix: Pixmap,
    pic: c_ulong,
    /// Palette signature an indexed image was converted with.
    palsig: u64,
}

/// X resources for images, and what was drawn last.
#[derive(Default)]
pub struct XImages {
    /// Uploaded frames by `Frame::uid`.
    cache: HashMap<u64, Upload>,
    /// `Graphics::gen` of the last frame drawn.
    pub gen: u64,
    /// The last frame was drawn in layers, with images.
    pub layered: bool,
}

/// One composite operation: destination and source rectangles (pixels from
/// the corner of the text area, and in the image) and a clip rectangle.
#[derive(Clone, Copy)]
struct Draw {
    img: usize,
    z: i32,
    order: (i32, u32, u64),
    dst: Geom,
    src: Geom,
    clip: (i32, i32, i32, i32),
}

fn fixed(v: f64) -> c_int {
    (v * 65536.0).round() as c_int
}

/// Premultiplied ARGB pixels of a frame.
fn argb(data: &[u8], indexed: bool, palette: &[u32; 256]) -> Vec<u32> {
    let pm = |c: u32, a: u32| (c * a + 127) / 255;
    if indexed {
        data.chunks_exact(2)
            .map(|p| {
                let c = palette[p[0] as usize];
                let a = p[1] as u32;
                a << 24 | pm(c >> 16 & 0xff, a) << 16 | pm(c >> 8 & 0xff, a) << 8 | pm(c & 0xff, a)
            })
            .collect()
    } else {
        data.chunks_exact(4)
            .map(|p| {
                let a = p[3] as u32;
                a << 24 | pm(p[0] as u32, a) << 16 | pm(p[1] as u32, a) << 8 | pm(p[2] as u32, a)
            })
            .collect()
    }
}

/// Upload premultiplied ARGB pixels to a new 32-bit pixmap with a picture.
unsafe fn upload(dpy: *mut Display, win: Window, vis: *mut Visual, w: u32, h: u32, mut px: Vec<u32>) -> Upload {
    let pix = XCreatePixmap(dpy, win, w, h, 32);
    let gc = XCreateGC(dpy, pix, 0, ptr::null_mut());
    let img = XCreateImage(
        dpy,
        vis,
        32,
        ZPixmap,
        0,
        px.as_mut_ptr() as *mut c_char,
        w,
        h,
        32,
        (w * 4) as c_int,
    );
    if !img.is_null() {
        // The pixels are in this machine's byte order; Xlib converts.
        (*img).byte_order = if cfg!(target_endian = "little") {
            LSBFirst
        } else {
            MSBFirst
        };
        XPutImage(dpy, pix, gc, img, 0, 0, 0, 0, w, h);
        (*img).data = ptr::null_mut();
        if let Some(destroy) = (*img).funcs.destroy_image {
            destroy(img);
        }
    }
    XFreeGC(dpy, gc);
    let fmt = XRenderFindStandardFormat(dpy, PictStandardARGB32);
    let mut attrs: XRenderPictureAttributes = std::mem::zeroed();
    // Scaled edges sample the border pixels instead of transparency.
    attrs.repeat = RepeatPad;
    let pic = XRenderCreatePicture(dpy, pix, fmt, CPRepeat as c_ulong, &attrs);
    Upload { pix, pic, palsig: 0 }
}

unsafe fn free_upload(dpy: *mut Display, u: Upload) {
    XRenderFreePicture(dpy, u.pic);
    XFreePixmap(dpy, u.pix);
}

impl App {
    /// The colours of indexed images (`f=8`, `f=16`) and a signature of
    /// them, so conversions are redone when the palette changes.
    fn image_palette(&self) -> ([u32; 256], u64) {
        let col = |i: u32| -> u32 {
            match self.dc.col.get(i as usize) {
                Some(c) => {
                    let c = c.color;
                    ((c.red as u32 >> 8) << 16) | ((c.green as u32 >> 8) << 8) | (c.blue as u32 >> 8)
                }
                None => 0,
            }
        };
        let mut p = [0u32; 256];
        for (i, v) in p.iter_mut().enumerate().take(248) {
            *v = col(i as u32);
        }
        // Default background and foreground, selection (reverse video in
        // st), cursor and cursor text, URL highlight, reserved.
        p[248] = col(DEFAULTBG);
        p[249] = col(DEFAULTFG);
        p[250] = col(DEFAULTFG);
        p[251] = col(DEFAULTBG);
        p[252] = col(config::DEFAULTCS);
        p[253] = col(config::DEFAULTRCS);
        p[254] = col(DEFAULTFG);
        p[255] = col(DEFAULTFG);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        p.hash(&mut h);
        (p, h.finish() | 1)
    }

    /// The picture for the current frame of image `ii`, uploading it if
    /// needed.
    fn image_picture(&mut self, ii: usize, palette: &[u32; 256], palsig: u64) -> Option<c_ulong> {
        let img = self.gfx.images.get(ii)?;
        let frame = img.frames.get(img.current)?;
        let sig = if img.indexed { palsig } else { 0 };
        let dpy = self.xw.dpy;
        if let Some(u) = self.ximg.cache.get(&frame.uid) {
            if u.palsig == sig {
                return Some(u.pic);
            }
            if let Some(old) = self.ximg.cache.remove(&frame.uid) {
                unsafe { free_upload(dpy, old) };
            }
        }
        let px = argb(&frame.data, img.indexed, palette);
        let mut up = unsafe { upload(dpy, self.xw.win, self.xw.vis, img.width, img.height, px) };
        up.palsig = sig;
        let pic = up.pic;
        self.ximg.cache.insert(frame.uid, up);
        Some(pic)
    }

    /// Free uploads of frames that no longer exist.
    fn image_prune(&mut self) {
        let live: HashSet<u64> = self
            .gfx
            .images
            .iter()
            .chain(self.gfx_alt.images.iter())
            .flat_map(|i| i.frames.iter().map(|f| f.uid))
            .collect();
        let dead: Vec<u64> = self
            .ximg
            .cache
            .keys()
            .filter(|k| !live.contains(k))
            .copied()
            .collect();
        for k in dead {
            if let Some(u) = self.ximg.cache.remove(&k) {
                unsafe { free_upload(self.xw.dpy, u) };
            }
        }
    }

    fn composite(&mut self, d: &Draw, palette: &[u32; 256], palsig: u64) {
        let Some(pic) = self.image_picture(d.img, palette, palsig) else {
            return;
        };
        let b = config::BORDERPX;
        let dx = d.dst.x.round() as i32;
        let dy = d.dst.y.round() as i32;
        let dw = (d.dst.w.round() as i32).max(1);
        let dh = (d.dst.h.round() as i32).max(1);
        let x0 = dx.max(d.clip.0);
        let y0 = dy.max(d.clip.1);
        let x1 = (dx + dw).min(d.clip.2);
        let y1 = (dy + dh).min(d.clip.3);
        if x1 <= x0 || y1 <= y0 || d.src.w <= 0.0 || d.src.h <= 0.0 {
            return;
        }
        // Destination pixel (u, v) of the image rectangle samples the source
        // at (src.x + u * sx, src.y + v * sy).
        let sx = d.src.w / dw as f64;
        let sy = d.src.h / dh as f64;
        let exact = (sx - 1.0).abs() < 1e-9
            && (sy - 1.0).abs() < 1e-9
            && d.src.x.fract() == 0.0
            && d.src.y.fract() == 0.0;
        let mut t = XTransform {
            matrix: [
                [fixed(sx), 0, fixed(d.src.x)],
                [0, fixed(sy), fixed(d.src.y)],
                [0, 0, fixed(1.0)],
            ],
        };
        let filter: &[u8] = if exact { b"nearest\0" } else { b"good\0" };
        unsafe {
            let dpy = self.xw.dpy;
            XRenderSetPictureTransform(dpy, pic, &mut t);
            XRenderSetPictureFilter(dpy, pic, filter.as_ptr() as *const c_char, ptr::null_mut(), 0);
            XRenderComposite(
                dpy,
                PictOpOver,
                pic,
                0,
                XftDrawPicture(self.xw.draw),
                x0 - dx,
                y0 - dy,
                0,
                0,
                b + x0,
                b + y0,
                (x1 - x0) as c_uint,
                (y1 - y0) as c_uint,
            );
        }
    }

    /// Draw the whole screen in layers with the images.  Returns false when
    /// there is nothing to draw but text.
    pub fn drawlayered(&mut self) -> bool {
        let rows = self.term.row;
        let cols = self.term.col;
        let (cw, ch) = (self.win.cw.max(1), self.win.ch.max(1));
        let scr = self.term.scr;
        let text_clip = (0, 0, cols * cw, rows * ch);

        let mut lines: Vec<Line> = Vec::with_capacity(rows as usize);
        for y in 0..rows {
            let mut line = self.tline(y).clone();
            if self.search.is_some() {
                self.search_highlight(y, &mut line);
            }
            lines.push(line);
        }

        // Unicode placeholders: slices of the images of virtual placements.
        let mut draws: Vec<Draw> = Vec::new();
        let mut vpos: HashMap<u64, (i32, i32)> = HashMap::new();
        if self.gfx.has_virtual() {
            for (y, line) in lines.iter_mut().enumerate() {
                let y = y as i32;
                for c in graphics::placeholder_cells(line) {
                    // The cell itself shows only its background.
                    line[c.x].u = b' ' as Rune;
                    let Some((ii, pi)) = self.gfx.find_virtual(c.img, c.pid) else {
                        continue;
                    };
                    let img = &self.gfx.images[ii];
                    let pl = &img.placements[pi];
                    let x = c.x as i32;
                    let e = vpos.entry(pl.internal).or_insert((y - scr, x));
                    *e = (e.0.min(y - scr), e.1.min(x));
                    let (_, _, g) = pl.vgeom(cw, ch);
                    let ox = (x - c.col as i32) * cw;
                    let oy = (y - c.row as i32) * ch;
                    let dst = Geom {
                        x: ox as f64 + g.x,
                        y: oy as f64 + g.y,
                        w: g.w,
                        h: g.h,
                    };
                    let clip = (x * cw, y * ch, (x + 1) * cw, (y + 1) * ch);
                    let order = (pl.z, img.id, pl.internal);
                    // Neighbouring cells of the same image join one draw.
                    if let Some(last) = draws.last_mut() {
                        if last.img == ii
                            && last.order == order
                            && last.dst == dst
                            && last.clip.2 == clip.0
                            && last.clip.1 == clip.1
                        {
                            last.clip.2 = clip.2;
                            continue;
                        }
                    }
                    draws.push(Draw {
                        img: ii,
                        z: pl.z,
                        order,
                        dst,
                        src: Geom {
                            x: pl.sx,
                            y: pl.sy,
                            w: pl.sw,
                            h: pl.sh,
                        },
                        clip,
                    });
                }
            }
        }
        for it in self.gfx.items(scr, rows, &vpos) {
            draws.push(Draw {
                img: it.img,
                z: it.z,
                order: it.order,
                dst: it.dst,
                src: it.src,
                clip: text_clip,
            });
        }
        if draws.is_empty() && !self.gfx.has_content() {
            return false;
        }
        draws.sort_by_key(|d| d.order);
        let (palette, palsig) = if draws.iter().any(|d| self.gfx.images[d.img].indexed) {
            self.image_palette()
        } else {
            ([0; 256], 0)
        };

        for d in self.term.dirty.iter_mut() {
            *d = false;
        }
        let below_bg: Vec<Draw> = draws.iter().filter(|d| d.z < Z_BELOW_BG).copied().collect();
        if below_bg.is_empty() {
            self.drawphase = DRAW_BG;
        } else {
            let idx = if self.win_is_set(MODE_REVERSE) {
                DEFAULTFG
            } else {
                DEFAULTBG
            } as usize;
            for y in 0..rows {
                let mut col: XftColor = self.dc.col[idx];
                col.color.alpha = crate::x::gradient_alpha(y, self.win.ch, self.win.h);
                unsafe {
                    XftDrawRect(
                        self.xw.draw,
                        &col,
                        config::BORDERPX,
                        config::BORDERPX + y * ch,
                        (cols * cw) as c_uint,
                        ch as c_uint,
                    );
                }
            }
            for d in &below_bg {
                self.composite(d, &palette, palsig);
            }
            self.drawphase = DRAW_BG_NONDEFAULT;
        }
        for (y, line) in lines.iter().enumerate() {
            self.xdrawline(line, 0, y as i32, cols);
        }
        for d in draws.iter().filter(|d| (Z_BELOW_BG..0).contains(&d.z)) {
            self.composite(d, &palette, palsig);
        }
        self.drawphase = DRAW_FG;
        for (y, line) in lines.iter().enumerate() {
            self.xdrawline(line, 0, y as i32, cols);
        }
        self.drawphase = DRAW_ALL;
        for d in draws.iter().filter(|d| d.z >= 0) {
            self.composite(d, &palette, palsig);
        }
        true
    }

    /// Called after drawing: drop uploads of images that are gone.
    pub fn image_cleanup(&mut self) {
        if self.ximg.cache.is_empty() {
            return;
        }
        self.image_prune();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argb_is_premultiplied() {
        let pal = [0u32; 256];
        assert_eq!(argb(&[255, 128, 0, 255], false, &pal), vec![0xffff8000]);
        assert_eq!(argb(&[255, 255, 255, 128], false, &pal), vec![0x80808080]);
        assert_eq!(argb(&[9, 9, 9, 0], false, &pal), vec![0]);
        let mut pal = [0u32; 256];
        pal[3] = 0x102030;
        assert_eq!(argb(&[3, 255], true, &pal), vec![0xff102030]);
    }
}
