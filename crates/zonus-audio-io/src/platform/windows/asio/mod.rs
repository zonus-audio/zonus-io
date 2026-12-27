//! ASIO, through our own binding of the Steinberg ASIO SDK (its GPLv3 option), whose headers are in
//! `third_party/asio`.
//!
//! Every installed driver (`HKLM\SOFTWARE\ASIO`) is a device, its id the driver's CLSID. Listing
//! loads each driver in turn on a short-lived thread of its own, except those a stream has open,
//! which are reported as they were opened. Several devices can be open at once, each with a driver
//! of its own and each once (see [`engine`]); two interfaces behind one driver are one device, as
//! that driver presents them. ASIO has no hot-plug notification; a driver that loses its device
//! asks for a reset, which the stream answers (see [`stream`]).
//!
//! # Measured
//!
//! FlexASIO 1.10b (an ASIO driver over WASAPI) on the development machine's Realtek endpoints:
//! listed with 2 in, 2 out, the standard rates and buffers 441 to 44100; duplex at 44.1 kHz and
//! 882 frames, ~19 000 frames in 500 ms in both rounds of stop and start, blocks always whole.
//! Not yet with a hardware interface's own driver, nor with two drivers at once.

// ASIO's constants keep the SDK's names, and are matched as patterns.
#![allow(non_upper_case_globals)]

mod convert;
mod driver;
mod engine;
mod stream;
mod sys;

use std::sync::{Arc, Mutex};

use zonus_io_api::{
    AudioBackend, AudioCallback, AudioStream, BackendKind, DeviceEventHandler, DeviceId,
    DeviceInfo, IoError, IoResult, StreamConfig,
};

pub use stream::AsioStream;

use super::Events;
use driver::{Apartment, Driver, Window};

/// Every installed driver that loads, as a device.
fn device_infos() -> Vec<DeviceInfo> {
    let open = engine::open_devices();
    let _apartment = Apartment::enter();
    let window = Window::new();
    let mut list = Vec::new();
    for entry in driver::installed() {
        if let Some(info) = open.iter().find(|i| i.id.0 == entry.clsid) {
            list.push(info.clone());
            continue;
        }
        // A driver that does not load (its device unplugged, or another program has it) is
        // left out, as an unplugged WASAPI endpoint is.
        let Ok(clsid) = driver::parse_clsid(&entry.clsid) else {
            continue;
        };
        let Ok(d) = Driver::load(&clsid, &window) else {
            continue;
        };
        if let Ok(info) = driver::describe(&entry, &d) {
            list.push(info);
        }
        drop(d);
        driver::pump();
    }
    list
}

/// The ASIO backend. There on every Windows build; it lists nothing where no driver is
/// installed.
pub struct AsioBackend {
    events: Events,
}

impl AsioBackend {
    pub fn new() -> Self {
        Self {
            events: Arc::new(Mutex::new(None)),
        }
    }

    /// [`AudioBackend::open`] with the concrete stream.
    pub fn open_stream(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<AsioStream> {
        let info = self
            .devices()?
            .into_iter()
            .find(|d| d.id == *device)
            .ok_or_else(|| IoError::NotFound(format!("ASIO driver {:?}", device.0)))?;
        stream::open(&info, config, callback, self.events.clone())
    }
}

impl Default for AsioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for AsioBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Asio
    }

    fn devices(&self) -> IoResult<Vec<DeviceInfo>> {
        // Drivers want a single-threaded apartment, which the caller's thread may not be.
        std::thread::Builder::new()
            .name("zonus-asio-list".into())
            .spawn(device_infos)
            .map_err(|e| IoError::Backend(format!("the ASIO list thread: {e}")))?
            .join()
            .map_err(|_| IoError::Backend("a driver panicked while listed".into()))
    }

    fn open(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<Box<dyn AudioStream>> {
        Ok(Box::new(self.open_stream(device, config, callback)?))
    }

    /// A stream's own events (`ConfigChanged`, `RateChanged`, `Failed`); ASIO has no hot-plug.
    fn set_event_handler(&self, handler: DeviceEventHandler) {
        *self.events.lock().unwrap() = Some(Arc::new(handler));
    }
}
