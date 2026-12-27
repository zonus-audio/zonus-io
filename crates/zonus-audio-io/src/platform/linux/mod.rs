//! Linux: native PipeWire when its server runs, JACK (jackd, or PipeWire's JACK shim) when a
//! server answers, and ALSA: its shared PCMs (`default`, `pipewire`, `pulse`) and a card's PCM
//! device driven directly.

mod alsa_pcm;
mod clock;
mod jack;
#[cfg(feature = "pipewire")]
mod pipewire;
mod watch;

pub use alsa_pcm::{AlsaBackend, AlsaStream};
pub use jack::{JackBackend, JackStream};
#[cfg(feature = "pipewire")]
pub use pipewire::{PipeWireBackend, PipeWireStream};
use zonus_io_api::AudioBackend;

/// The audio backends of this OS, the preferred first: native PipeWire when its server runs (it
/// owns the cards then), JACK when a server answers (jackd, or PipeWire's shim beside the native
/// backend), then ALSA.
pub fn backends() -> Vec<Box<dyn AudioBackend>> {
    let mut out: Vec<Box<dyn AudioBackend>> = Vec::new();
    #[cfg(feature = "pipewire")]
    if let Some(b) = PipeWireBackend::new() {
        out.push(Box::new(b));
    }
    if let Ok(b) = JackBackend::new() {
        out.push(Box::new(b));
    }
    out.push(Box::new(AlsaBackend::new()));
    out
}
