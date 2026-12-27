//! Deterministic fake devices for tests.
//!
//! Nothing here runs on its own: a test **pumps** blocks through an open stream and injects MIDI,
//! xruns and device events by hand, so every run is identical. The fake checks configurations with
//! the same [`validate`](crate::validate) every real backend uses.
//!
//! Input can be silence, a generator, or a **loopback** from an output channel with a fixed delay,
//! which is what the cable-loopback latency measurement needs.

mod audio;
mod midi;
#[cfg(test)]
mod tests;

pub use audio::{FakeAudioBackend, FakeDevice, InputSignal};
pub use midi::FakeMidiBackend;
