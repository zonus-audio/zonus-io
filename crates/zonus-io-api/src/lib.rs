//! The device interface the Zonus engine programs against.
//!
//! The engine never names CoreAudio, WASAPI, JACK or CoreMIDI. It asks an [`AudioBackend`] for
//! devices, opens an [`AudioStream`] with an [`AudioCallback`], and talks to MIDI ports through a
//! [`MidiBackend`]. Concrete backends live in `zonus-audio-io` and `zonus-midi-io`; the [`fake`]
//! module here is a deterministic implementation for tests, driven by hand rather than by a clock.
//!
//! # Real-time contract
//!
//! [`AudioCallback::process`] runs on the device's real-time thread. Implementations must not
//! allocate, lock, block or touch files there. Backends promise the same of their own code on that
//! path, join the OS's audio workgroup (macOS) or MMCSS class (Windows) before the first call, and
//! report overruns through [`ProcessContext::xrun`] instead of logging.
//!
//! # Shape
//!
//! Buffers are **non-interleaved `f32`**, one slice per channel. A stream opens a **subset** of the
//! device's channels ([`StreamConfig`]); channel indices in the context are positions within that
//! subset, not device channel numbers. Duplex is the norm: one callback sees the inputs and the
//! outputs of one device on one clock. Several devices at once are several streams; aligning their
//! clocks is the engine's job (its multi-clock bridge), not the backend's.

pub mod audio;
pub mod fake;
pub mod midi;

pub use audio::*;
pub use midi::*;

use std::fmt;

/// Errors a backend reports. The message is for people; the variant is for code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoError {
    /// The device or port id is not (or no longer) present.
    NotFound(String),
    /// The device exists but cannot do what was asked (rate, buffer size, channels).
    Unsupported(String),
    /// Another client holds the device exclusively, or the OS refused access.
    Busy(String),
    /// Anything else the OS or driver reported.
    Backend(String),
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IoError::NotFound(m) => write!(f, "not found: {m}"),
            IoError::Unsupported(m) => write!(f, "unsupported: {m}"),
            IoError::Busy(m) => write!(f, "busy: {m}"),
            IoError::Backend(m) => write!(f, "backend error: {m}"),
        }
    }
}

impl std::error::Error for IoError {}

pub type IoResult<T> = Result<T, IoError>;
