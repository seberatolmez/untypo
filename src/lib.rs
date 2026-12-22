//! `untypo` core library.
//!
//! Pure parsing, suggestion matching, terminal protocol, and line-buffer logic
//! are platform-independent so they compile and test cleanly on any host OS.
//! Unix-specific PTY, `termios`, `poll`, and signal code (Linux & macOS) is
//! isolated behind `#[cfg(unix)]`.

pub mod cli;
pub mod editor;
pub mod engine;
pub mod fs_cache;
pub mod parser;
pub mod protocol;
pub mod uninstall;

#[cfg(unix)]
pub mod pty;
