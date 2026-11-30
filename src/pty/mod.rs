//! Pseudo-terminal backends.
//!
//! The terminal core only needs a duplex byte stream with a window size, plus
//! the ability to hang up.  On Unix that is a pty from `posix_openpt(3)` with a
//! forked shell on the slave side; on Windows it is ConPTY, the console host
//! API introduced in Windows 10 1809, with a child process attached to the
//! pseudoconsole.
//!
//! The Unix backend is the code that lives in `term.rs` today (see
//! `App::ttynew`/`App::ttyread`/`App::ttywrite`); it moves here when the
//! frontend becomes portable, because that is the point at which both backends
//! have to share one interface.  Until then only the Windows backend exists on
//! this side, and the X11 build keeps its own copy.

#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use win::{Pty, SpawnConfig};
