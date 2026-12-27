//! Audio backends for Zonus, behind `zonus-io-api`.
//!
//! [`backends`] lists the ones this OS has, the preferred first. Each implements
//! [`zonus_io_api::AudioBackend`]; nothing above this crate names a concrete one except the
//! `zonus` binary, which wires them in.
//!
//! | OS | backend | state |
//! |---|---|---|
//! | macOS | CoreAudio, a HAL IOProc per stream | P3 |
//! | Linux | native PipeWire, JACK (jackd or PipeWire's shim), ALSA (shared PCMs and cards) | P3, ALSA 2026-10-25, PipeWire 2026-11-15 |
//! | Windows | ASIO, WASAPI shared and exclusive | 2026-12-20 |

// Used by CoreAudio; idle on the other platforms.
#[allow(dead_code)]
mod interleaved;
mod platform;

pub use platform::*;
