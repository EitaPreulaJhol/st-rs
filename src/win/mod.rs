//! Native Windows frontend, in pieces.
//!
//! The port is being built bottom-up so that each piece can be tested on its
//! own, without an X server, a Cygwin runtime or a user:
//!
//! * `sys`    the Win32/GDI entry points, declared by hand
//! * `dib`    the frame buffer: a 32-bit DIB with a memory DC, and PNG export
//! * `font`   one `HFONT` per style plus the cell metrics they share
//! * `render` painting a cell grid, one GDI call per attribute run
//!
//! Rendering into a DIB instead of straight into the window is what makes the
//! renderer testable: a frame can be written to a PNG and inspected in CI,
//! which is what `src/bin/win_render_probe.rs` does.

pub mod dib;
pub mod font;
pub mod render;
pub mod sys;
