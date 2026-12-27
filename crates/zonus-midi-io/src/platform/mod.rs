//! Everything that differs between operating systems. Nothing outside `platform/` may test
//! `target_os` (`zonus-audio-io`'s `tests/platform_rule.rs` checks every crate). Every platform has
//! its module, and none may be missing.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(all(unix, not(target_os = "macos")))]
pub use linux::*;
