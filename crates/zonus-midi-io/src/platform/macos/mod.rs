//! CoreMIDI, through its MIDI 1.0 UMP event lists (`MIDIInputPortCreateWithProtocol`,
//! `MIDISendEventList`): the packet-list calls are deprecated since macOS 11.
//!
//! - **Ids** are CoreMIDI unique ids; **names** are the C++ app's (see `names.rs`), so a session's
//!   port names resolve the same way.
//! - **Time** is host time in nanoseconds, the clock CoreAudio's `ProcessContext::host_time_ns`
//!   uses too. Input carries the driver's receive time; output is scheduled by CoreMIDI.
//! - **Hot-plug:** `kMIDIMsgSetupChanged` becomes `ListChanged`; `kMIDIMsgObjectRemoved` of an
//!   endpoint this backend has open becomes `Removed`.
//! - **Virtual outputs** are CoreMIDI sources this process created. They are listed as our
//!   outputs and not offered as inputs (that would loop the app into itself), though
//!   `open_input` accepts their id, which is how the tests hear what we send.
//!
//! # Measured (MacBook Pro, macOS 26, no MIDI hardware, 2026-10-20; `tests/coremidi.rs`)
//!
//! | what | figure |
//! |---|---|
//! | a note sent now through a virtual output, looped back | 33–98 µs |
//! | a note 20 ms ahead | its timestamp back within one host tick (41 ns); delivered at once (CoreMIDI does not schedule for a virtual source's listeners) |
//! | a 512-byte SysEx | 58–189 µs |
//! | a 70000-byte SysEx | 3–7 ms in a running process; in one just started, everything after 960 bytes lost in a third to a half of the runs (CoreMIDI keeps ~160 packets for a stalled receiver) |
//! | a client refused for a moment | OSStatus -304 in about one of twenty processes started back to back; retried |

mod client;
mod eventlist;
mod names;
mod ports;

use std::sync::Arc;

use objc2_core_foundation::CFString;
use objc2_core_midi::{
    MIDIEndpointRef, MIDIGetDestination, MIDIGetNumberOfDestinations, MIDIGetNumberOfSources,
    MIDIGetSource, MIDIObjectFindByUniqueID, MIDIObjectType, MIDIProtocolID,
    MIDISourceCreateWithProtocol,
};
use zonus_io_api::{
    IoError, IoResult, MidiBackend, MidiDirection, MidiEventHandler, MidiInput, MidiInputHandler,
    MidiOutput, MidiPortId, MidiPortInfo,
};

use client::{Client, Listeners, status};
use ports::{CoreMidiOutput, Target, port_id};

/// The CoreMIDI backend.
pub struct CoreMidiBackend {
    client: &'static Client,
    listeners: Arc<Listeners>,
}

impl CoreMidiBackend {
    pub fn new() -> IoResult<Self> {
        let client = Client::get()?;
        let listeners = Arc::new(Listeners::default());
        client.register(&listeners);
        Ok(Self { client, listeners })
    }

    fn info(&self, endpoint: MIDIEndpointRef, direction: MidiDirection) -> Option<MidiPortInfo> {
        let id = names::unique_id(endpoint)?;
        Some(MidiPortInfo {
            id: port_id(id),
            name: names::port_name(endpoint),
            direction,
            is_virtual: self.client.ours.lock().unwrap().contains(&endpoint),
        })
    }

    /// The endpoint behind a port id, if it is the kind asked for.
    fn find(&self, port: &MidiPortId, direction: MidiDirection) -> IoResult<MIDIEndpointRef> {
        let not_found = || IoError::NotFound(port.0.clone());
        let id: i32 = port.0.parse().map_err(|_| not_found())?;
        let mut object = 0;
        let mut kind = MIDIObjectType(0);
        if unsafe { MIDIObjectFindByUniqueID(id, &mut object, &mut kind) } != 0 {
            return Err(not_found());
        }
        let wanted = match direction {
            MidiDirection::Input => MIDIObjectType::Source,
            MidiDirection::Output => MIDIObjectType::Destination,
        };
        (kind == wanted).then_some(object).ok_or_else(not_found)
    }
}

impl MidiBackend for CoreMidiBackend {
    fn ports(&self) -> IoResult<Vec<MidiPortInfo>> {
        let ours = self.client.ours.lock().unwrap().clone();
        let mut ports = Vec::new();
        for i in 0..unsafe { MIDIGetNumberOfSources() } {
            let source = unsafe { MIDIGetSource(i) };
            let direction = if ours.contains(&source) {
                MidiDirection::Output
            } else {
                MidiDirection::Input
            };
            ports.extend(self.info(source, direction));
        }
        for i in 0..unsafe { MIDIGetNumberOfDestinations() } {
            ports.extend(self.info(unsafe { MIDIGetDestination(i) }, MidiDirection::Output));
        }
        Ok(ports)
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> IoResult<Box<dyn MidiInput>> {
        let source = self.find(port, MidiDirection::Input)?;
        let info = self
            .info(source, MidiDirection::Input)
            .ok_or_else(|| IoError::NotFound(port.0.clone()))?;
        Ok(Box::new(ports::open_input(
            self.client,
            source,
            info,
            handler,
            self.listeners.clone(),
        )?))
    }

    fn open_output(&self, port: &MidiPortId) -> IoResult<Box<dyn MidiOutput>> {
        let destination = self.find(port, MidiDirection::Output)?;
        let info = self
            .info(destination, MidiDirection::Output)
            .ok_or_else(|| IoError::NotFound(port.0.clone()))?;
        Ok(Box::new(CoreMidiOutput::new(
            info,
            Target::Destination(destination),
            self.client.output_port,
            self.listeners.clone(),
        )))
    }

    fn create_virtual_output(&self, name: &str) -> IoResult<Box<dyn MidiOutput>> {
        let mut source: MIDIEndpointRef = 0;
        let made = unsafe {
            MIDISourceCreateWithProtocol(
                self.client.client,
                &CFString::from_str(name),
                MIDIProtocolID::Protocol_1_0,
                std::ptr::NonNull::from(&mut source),
            )
        };
        status(made, "MIDISourceCreateWithProtocol")?;
        self.client.ours.lock().unwrap().insert(source);
        let info = self
            .info(source, MidiDirection::Output)
            .ok_or_else(|| IoError::Backend(format!("virtual output {name:?} has no unique id")))?;
        Ok(Box::new(CoreMidiOutput::new(
            info,
            Target::Virtual(source),
            self.client.output_port,
            self.listeners.clone(),
        )))
    }

    fn set_event_handler(&self, handler: MidiEventHandler) {
        *self.listeners.handler.lock().unwrap() = Some(Arc::new(handler));
    }

    fn host_time_ns(&self) -> u64 {
        ports::now_ns()
    }
}

/// The MIDI backends of this OS, the preferred first.
pub fn backends() -> Vec<Box<dyn MidiBackend>> {
    CoreMidiBackend::new()
        .into_iter()
        .map(|b| Box::new(b) as Box<dyn MidiBackend>)
        .collect()
}
