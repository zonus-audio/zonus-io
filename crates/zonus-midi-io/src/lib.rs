//! MIDI backends for Zonus, behind `zonus-io-api`.
//!
//! [`backends`] lists the ones this OS has, the preferred first.
//!
//! | OS | backend | state |
//! |---|---|---|
//! | macOS | CoreMIDI, MIDI 1.0 over its UMP event lists | P3 |
//! | Linux | ALSA sequencer; JACK MIDI with the JACK audio backend | P3 |
//! | Windows | WinMM, whose ports Windows MIDI Services shares on Windows 11 | P7, not yet checked with a device |

mod platform;
// Used by CoreMIDI now (and by the UMP path of ALSA later); idle elsewhere.
#[allow(dead_code)]
mod ump;
// What WinMM needs beyond its calls, apart from them so that the tests run on every system.
#[allow(dead_code)]
mod bytes;
#[allow(dead_code)]
mod naming;
#[allow(dead_code)]
mod stamps;

pub use platform::*;
