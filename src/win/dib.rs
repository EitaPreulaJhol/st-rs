//! A 32-bit device independent bitmap used as the back buffer.
//!
//! Everything is drawn into this bitmap and then blitted to the window in one
//! `BitBlt`, which is the GDI equivalent of the pixmap that the X11 frontend
//! renders into. Keeping the frame in a DIB also means a frame can be written
//! to a PNG without a window at all, which is how the renderer is tested.

use std::ffi::c_void;
use std::io;
use std::ptr;

use super::sys;

/// A memory DC with a 32-bit top-down DIB selected into it.
///
/// Pixels are `0xXXRRGGBB` in memory as `B, G, R, X`, which is the byte order
/// GDI expects and also what `png` wants once the channels are swapped.
pub struct Dib {
    dc: sys::HDC,
    bitmap: isize,
    previous: isize,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl Dib {
    pub fn new(width: i32, height: i32) -> io::Result<Dib> {
        if width <= 0 || height <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the back buffer needs a positive size",
            ));
        }
        unsafe {
            let dc = sys::CreateCompatibleDC(0);
            if dc == 0 {
                return Err(sys::last_error());
            }
            let info = sys::BITMAPINFO {
                header: sys::BITMAPINFOHEADER {
                    bi_size: std::mem::size_of::<sys::BITMAPINFOHEADER>() as u32,
                    bi_width: width,
                    // Negative height: a top-down bitmap, so the first pixel in
                    // memory is the top-left one and rows can be walked forward.
                    bi_height: -height,
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: sys::BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                colors: [0],
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let bitmap = sys::CreateDIBSection(dc, &info, sys::DIB_RGB_COLORS, &mut bits, 0, 0);
            if bitmap == 0 || bits.is_null() {
                sys::DeleteDC(dc);
                return Err(sys::last_error());
            }
            let previous = sys::SelectObject(dc, bitmap);
            Ok(Dib {
                dc,
                bitmap,
                previous,
                bits: bits as *mut u32,
                width,
                height,
            })
        }
    }

    pub fn dc(&self) -> sys::HDC {
        self.dc
    }

    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    /// Resize in place, keeping the DC identity that fonts are selected into.
    pub fn resize(&mut self, width: i32, height: i32) -> io::Result<()> {
        if width == self.width && height == self.height {
            return Ok(());
        }
        let fresh = Dib::new(width, height)?;
        self.release();
        *self = fresh;
        Ok(())
    }

    /// Overwrite every pixel with `color`, given as `0xRRGGBB`.
    ///
    /// A 32-bit `BI_RGB` DIB stores `0x00RRGGBB` per pixel, which is also what
    /// GDI writes, so writing the value straight into the buffer matches what a
    /// `FillRect` would have produced.
    pub fn clear(&mut self, color: u32) {
        let pixel = color & 0x00ff_ffff;
        let count = (self.width * self.height) as usize;
        unsafe {
            for i in 0..count {
                *self.bits.add(i) = pixel;
            }
        }
    }

    /// The frame as RGBA bytes, ready for a PNG encoder.
    ///
    /// The buffer holds `0x00RRGGBB` per pixel; a PNG row is `R, G, B, A`.
    pub fn to_rgba(&self) -> Vec<u8> {
        let count = (self.width * self.height) as usize;
        let mut out = Vec::with_capacity(count * 4);
        unsafe {
            for i in 0..count {
                let p = *self.bits.add(i);
                out.push(((p >> 16) & 0xff) as u8);
                out.push(((p >> 8) & 0xff) as u8);
                out.push((p & 0xff) as u8);
                out.push(0xff);
            }
        }
        out
    }

    /// Write the frame to a PNG file, for tests and for bug reports.
    pub fn save_png(&self, path: &std::path::Path) -> io::Result<()> {
        let file = std::fs::File::create(path)?;
        let writer = std::io::BufWriter::new(file);
        let mut encoder = png::Encoder::new(writer, self.width as u32, self.height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.to_rgba())?;
        Ok(())
    }

    fn release(&mut self) {
        unsafe {
            if self.previous != 0 {
                sys::SelectObject(self.dc, self.previous);
            }
            if self.bitmap != 0 {
                sys::DeleteObject(self.bitmap);
            }
            if self.dc != 0 {
                sys::DeleteDC(self.dc);
            }
        }
        self.dc = 0;
        self.bitmap = 0;
        self.previous = 0;
        self.bits = ptr::null_mut();
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        self.release();
    }
}
