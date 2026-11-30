//! Library side of st.
//!
//! Everything the terminal frontends share lives here. Today that is the
//! pseudo-terminal layer; the Windows port grows in this direction until the
//! binary is a thin shell over this crate.
//!
//! The X11 frontend (`x.rs`, `app.rs`) is still part of the binary target and
//! only builds on Unix, so this crate must not depend on it.

pub mod pty;

#[cfg(windows)]
pub mod win;
