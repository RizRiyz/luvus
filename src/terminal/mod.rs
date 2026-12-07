//! Terminal layer: the PTY actor (`pty`) and the pure-Rust VT engine (`vt`).
//! See docs/05-pty-and-terminal.md.

pub mod appearance;
pub mod backend;
pub mod color_depth;
#[cfg(any(windows, test))]
pub mod host_input;
pub mod host_key;
pub mod keyboard;
pub mod kitty_graphics;
pub mod program_resume;
pub mod program_status;
pub mod pty;
pub mod theme_probe;
pub mod upload;
pub mod vt;
