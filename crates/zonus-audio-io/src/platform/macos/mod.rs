//! CoreAudio: the HAL directly, one IOProc per stream.
//!
//! A HAL IOProc (not AUHAL) is what gives one callback for both sides of a device on one clock
//! (requirement A1). The device id is the HAL's persistent UID (`kAudioDevicePropertyDeviceUID`),
//! which survives a restart and a re-plug into another port.
//!
//! # What it does
//!
//! - **Channels:** the device's streams are interleaved Float32 buffers (anything else is refused
//!   at open); a stream's channel subset is mapped in and out of them per block. Channel names are
//!   the HAL's element names, where the driver gives any.
//! - **Rates and sizes:** opening sets the nominal rate (waiting up to 3 s for the device to
//!   settle) and the buffer frame size, which is a per-process setting of the device. The size
//!   is read back into `ActiveConfig::max_frames`.
//! - **Latency:** per side, `kAudioDevicePropertyLatency` + `kAudioDevicePropertySafetyOffset` +
//!   the first stream's `kAudioStreamPropertyLatency`. It is the driver's figure; calibration
//!   corrects it in the engine.
//! - **Events:** the device list and the two defaults from the system object; per stream,
//!   `DeviceIsAlive` (`Removed`), the nominal rate (`RateChanged`, the IOProc stopped first), the
//!   processor overload (the next block's `xrun`), and the buffer size and latencies
//!   (`ConfigChanged`, the callback prepared again with the IOProc stopped). A jump in the
//!   device's sample time between cycles is an xrun too.
//! - **Real time:** the IOProc allocates and locks nothing; its slice tables are on the stack,
//!   bounded at 256 channels a side. It asks to join the device's workgroup on its first cycle.
//!
//! # Measured (MacBook Pro, macOS 26, 2026-10-20; `tests/coreaudio.rs`)
//!
//! | what | figure |
//! |---|---|
//! | buffer sizes opened and run | 32, 64, 128, 256, 512 frames on the built-in headphone output; 0 xruns; no call after `stop` |
//! | reported latency, built-in headphones | out 170 frames (latency + safety offset + stream) |
//! | reported latency, built-in speakers / microphone | out 834 / in 2449 frames |
//! | workgroup | the IO thread's join returns `EALREADY` (the HAL put it in one); a plain thread joins the device's with 0 |
//! | another client moving the rate 48 → 44.1 kHz | `RateChanged` delivered, the IOProc stopped at once |

mod enumerate;
mod ioproc;
mod listen;
mod property;
mod realtime;
mod stream;
mod workgroup;

use std::sync::{Arc, Mutex};

use objc2_core_audio::{
    kAudioHardwarePropertyDefaultInputDevice, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyDevices,
};
use zonus_io_api::{
    AudioBackend, AudioCallback, AudioStream, BackendKind, DeviceEvent, DeviceEventHandler,
    DeviceId, DeviceInfo, IoResult, StreamConfig,
};

pub use stream::{CoreAudioStream, WorkgroupJoin};

use enumerate::SYSTEM;
use listen::Listener;
use property::global;

/// Where a backend's event handler lives; shared with its streams.
pub(crate) type Events = Arc<Mutex<Option<Arc<DeviceEventHandler>>>>;

pub(crate) fn emit(events: &Events, event: DeviceEvent) {
    let handler = events.lock().unwrap().clone();
    if let Some(h) = handler {
        h(event);
    }
}

/// The CoreAudio backend.
pub struct CoreAudioBackend {
    events: Events,
    _system: Listener,
}

impl CoreAudioBackend {
    /// Listens to the HAL's device list and default devices from here on (requirement A6).
    pub fn new() -> IoResult<Self> {
        let events: Events = Arc::default();
        let sink = events.clone();
        let system = Listener::new(
            SYSTEM,
            &[
                global(kAudioHardwarePropertyDevices),
                global(kAudioHardwarePropertyDefaultInputDevice),
                global(kAudioHardwarePropertyDefaultOutputDevice),
            ],
            move |_, changed| {
                for addr in changed {
                    let event = match addr.mSelector {
                        s if s == kAudioHardwarePropertyDevices => DeviceEvent::ListChanged,
                        s if s == kAudioHardwarePropertyDefaultInputDevice => {
                            DeviceEvent::DefaultChanged { input: true }
                        }
                        _ => DeviceEvent::DefaultChanged { input: false },
                    };
                    emit(&sink, event);
                }
            },
        )?;
        Ok(Self {
            events,
            _system: system,
        })
    }

    /// [`AudioBackend::open`] with the concrete stream, for what only CoreAudio has (the
    /// workgroup).
    pub fn open_stream(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<CoreAudioStream> {
        stream::open(device, config, callback, self.events.clone())
    }

    /// The driver's own latency of a device, both sides, without opening it: the device, safety
    /// offset and stream figures, **not** the buffer (an open stream's `config().latency` adds
    /// that).
    pub fn reported_latency(&self, device: &DeviceId) -> IoResult<zonus_io_api::Latency> {
        let d = enumerate::find(device)?;
        Ok(zonus_io_api::Latency {
            input_frames: stream::latency(d, enumerate::Side::Input),
            output_frames: stream::latency(d, enumerate::Side::Output),
        })
    }
}

impl AudioBackend for CoreAudioBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::CoreAudio
    }

    /// Every device the HAL lists. A device that cannot answer (one going away mid-enumeration)
    /// is left out rather than failing the list.
    fn devices(&self) -> IoResult<Vec<DeviceInfo>> {
        Ok(enumerate::device_ids()?
            .into_iter()
            .filter_map(|d| enumerate::info(d).ok())
            .collect())
    }

    fn open(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<Box<dyn AudioStream>> {
        Ok(Box::new(self.open_stream(device, config, callback)?))
    }

    fn set_event_handler(&self, handler: DeviceEventHandler) {
        *self.events.lock().unwrap() = Some(Arc::new(handler));
    }
}

/// The audio backends of this OS, the preferred first.
pub fn backends() -> Vec<Box<dyn AudioBackend>> {
    CoreAudioBackend::new()
        .into_iter()
        .map(|b| Box::new(b) as Box<dyn AudioBackend>)
        .collect()
}
