//! Windows: WinMM, the MIDI calls every supported version has. On Windows 11 the system routes them
//! through Windows MIDI Services, which lets several programs share a port; before that a port
//! belongs to the program that opened it, and a second one gets [`IoError::Busy`].
//!
//! - **Ids** are the device's interface path, **names** the driver's, which Windows cuts at 31
//!   characters (see `naming.rs`).
//! - **Time** is QueryPerformanceCounter in nanoseconds, the clock WASAPI's and ASIO's
//!   `ProcessContext::host_time_ns` uses too. Input is placed by the callback's time and the
//!   driver's millisecond stamp together (`stamps.rs`). WinMM cannot schedule output, so each open
//!   output has a thread that waits for the time.
//! - **Hot-plug:** WinMM announces nothing. The device notifications of Windows say when to look,
//!   and the list is compared with the last one.
//! - **Virtual outputs** do not exist in WinMM.
//!
//! # Measured
//!
//! Nothing yet: `tests/winmm.rs` needs a loop from an output to an input, a cable or a virtual one.

mod clock;
mod input;
mod output;
mod ports;
mod sys;
mod watch;

use std::sync::{Arc, Mutex};

use zonus_io_api::{
    IoResult, MidiBackend, MidiDirection, MidiEventHandler, MidiInput, MidiInputHandler,
    MidiOutput, MidiPortId, MidiPortInfo,
};

use watch::{Listeners, Watcher};

/// The WinMM backend. Always there on Windows, though a machine may have no port.
#[derive(Default)]
pub struct WinMmBackend {
    listeners: Arc<Listeners>,
    watcher: Mutex<Option<Watcher>>,
}

impl WinMmBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MidiBackend for WinMmBackend {
    fn ports(&self) -> IoResult<Vec<MidiPortInfo>> {
        Ok(ports::all())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> IoResult<Box<dyn MidiInput>> {
        let (index, info) = ports::find(port, MidiDirection::Input)?;
        let open = self.listeners.track(&info.id);
        Ok(Box::new(input::open(index, info, handler, open)?))
    }

    fn open_output(&self, port: &MidiPortId) -> IoResult<Box<dyn MidiOutput>> {
        let (index, info) = ports::find(port, MidiDirection::Output)?;
        let open = self.listeners.track(&info.id);
        Ok(Box::new(output::open(index, info, open)?))
    }

    /// Hot-plug from the first handler on.
    fn set_event_handler(&self, handler: MidiEventHandler) {
        self.listeners.set_handler(handler);
        let mut watcher = self.watcher.lock().unwrap();
        if watcher.is_none() {
            *watcher = watch::start(self.listeners.clone());
        }
    }

    fn host_time_ns(&self) -> u64 {
        clock::host_ns()
    }
}

/// The MIDI backends of this OS, the preferred first.
pub fn backends() -> Vec<Box<dyn MidiBackend>> {
    vec![Box::new(WinMmBackend::new())]
}
