//! Linux: the ALSA sequencer for hardware (hot-plug, scheduled output, SysEx of any size), and
//! JACK MIDI for what lives in a JACK graph.

mod alsa;
mod clock;
mod jack;

pub use alsa::AlsaMidiBackend;
pub use jack::{JackMidiBackend, JackMidiOutput};
use zonus_io_api::MidiBackend;

/// The MIDI backends of this OS, the preferred first.
pub fn backends() -> Vec<Box<dyn MidiBackend>> {
    let mut all: Vec<Box<dyn MidiBackend>> = Vec::new();
    if let Ok(a) = AlsaMidiBackend::new() {
        all.push(Box::new(a));
    }
    if let Ok(j) = JackMidiBackend::new() {
        all.push(Box::new(j));
    }
    all
}
