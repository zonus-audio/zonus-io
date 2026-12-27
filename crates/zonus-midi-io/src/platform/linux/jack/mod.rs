//! JACK MIDI: every port JACK has that carries MIDI and is not ours.
//!
//! Each open input or output is a JACK client of its own with one port, so its process callback
//! owns everything it touches and nothing is handed to a real-time thread later. Inputs are
//! delivered from that callback (a real-time thread, which `MidiInputHandler`'s contract allows);
//! outputs pass through a lock-free byte ring into the callback, which places each event at its
//! frame in the cycle its time falls in.
//!
//! Ids are full JACK port names; names are the port's first alias (what a2jmidid and PipeWire
//! call the hardware) or its full name. A JACK MIDI buffer holds one cycle, so a SysEx larger than
//! the server's MIDI buffer cannot pass here (it is dropped and counted); the ALSA sequencer
//! carries those.
//!
//! # Measured (Docker on a Mac, jackd2 1.9.21, dummy driver, 2026-10-20; `tests/jack_midi.rs`)
//!
//! | what | figure |
//! |---|---|
//! | a note, a 1000-byte SysEx and a note 50 ms ahead through a virtual output, looped back | in order; the late note 72 µs and 7.2 ms from its time in two runs (the container's wake-ups) |
//! | a 70000-byte SysEx | larger than a cycle's MIDI buffer: dropped and counted |
//! | another client's port coming and going | `ListChanged`, then `Removed` |

mod ports;

pub use ports::JackMidiOutput;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use jack::{Client, ClientOptions, NotificationHandler, PortFlags, PortId};
use zonus_io_api::{
    IoError, IoResult, MidiBackend, MidiDeviceEvent, MidiDirection, MidiEventHandler, MidiInput,
    MidiInputHandler, MidiOutput, MidiPortId, MidiPortInfo,
};

pub(crate) const MIDI: &str = "midi";

/// What a backend's clients share: the handler and the names of our own clients.
#[derive(Default)]
pub(crate) struct Shared {
    handler: Mutex<Option<Arc<MidiEventHandler>>>,
    pub ours: Mutex<HashSet<String>>,
    /// Full names of our virtual output ports: listed as ours, openable as inputs (a loopback).
    pub virtuals: Mutex<HashSet<String>>,
}

impl Shared {
    pub fn emit(&self, event: MidiDeviceEvent) {
        let handler = self.handler.lock().unwrap().clone();
        if let Some(h) = handler {
            h(event);
        }
    }

    fn is_ours(&self, port: &str) -> bool {
        let client = port.split(':').next().unwrap_or_default();
        self.ours.lock().unwrap().contains(client)
    }

    fn is_virtual(&self, port: &str) -> bool {
        self.virtuals.lock().unwrap().contains(port)
    }
}

pub(crate) fn jack_error(what: &str, e: jack::Error) -> IoError {
    match e {
        jack::Error::LibraryError(m) => IoError::NotFound(format!("{what}: no JACK library: {m}")),
        jack::Error::ClientError(s) => IoError::NotFound(format!("{what}: no JACK server ({s:?})")),
        e => IoError::Backend(format!("{what}: {e}")),
    }
}

struct Monitor {
    shared: Arc<Shared>,
}

impl NotificationHandler for Monitor {
    fn port_registration(&mut self, client: &Client, id: PortId, registered: bool) {
        let midi = client
            .port_by_id(id)
            .is_none_or(|p| p.port_type().is_ok_and(|t| t.contains(MIDI)));
        if midi || !registered {
            self.shared.emit(MidiDeviceEvent::ListChanged);
        }
    }
}

/// The JACK MIDI backend; it exists while a JACK server runs.
pub struct JackMidiBackend {
    monitor: jack::AsyncClient<Monitor, ()>,
    shared: Arc<Shared>,
}

impl JackMidiBackend {
    pub fn new() -> IoResult<Self> {
        let (client, _) = Client::new("Zonus MIDI monitor", ClientOptions::NO_START_SERVER)
            .map_err(|e| jack_error("JACK", e))?;
        let shared = Arc::new(Shared::default());
        shared
            .ours
            .lock()
            .unwrap()
            .insert(client.name().to_string());
        let monitor = client
            .activate_async(
                Monitor {
                    shared: shared.clone(),
                },
                (),
            )
            .map_err(|e| jack_error("activate the MIDI monitor", e))?;
        Ok(Self { monitor, shared })
    }

    /// [`MidiBackend::open_output`] with the concrete output, which counts what JACK dropped.
    pub fn open_output_port(&self, port: &MidiPortId) -> IoResult<JackMidiOutput> {
        let info = self.find(port, MidiDirection::Output)?;
        ports::open_output(info, Some(port.0.clone()), self.shared.clone())
    }

    fn client(&self) -> &Client {
        self.monitor.as_client()
    }

    fn info(&self, port: &str) -> Option<MidiPortInfo> {
        let p = self.client().port_by_name(port)?;
        let flags = p.flags();
        let alias = p.aliases().ok().and_then(|a| a.into_iter().next());
        Some(MidiPortInfo {
            id: MidiPortId(port.to_string()),
            name: alias.unwrap_or_else(|| port.to_string()),
            // A JACK output port produces MIDI: it is an input to us.
            direction: if flags.contains(PortFlags::IS_OUTPUT) {
                MidiDirection::Input
            } else {
                MidiDirection::Output
            },
            is_virtual: false,
        })
    }

    fn find(&self, port: &MidiPortId, direction: MidiDirection) -> IoResult<MidiPortInfo> {
        let usable = |p: &str| !self.shared.is_ours(p) || self.shared.is_virtual(p);
        self.info(&port.0)
            .filter(|i| i.direction == direction && usable(&port.0))
            .ok_or_else(|| IoError::NotFound(port.0.clone()))
    }
}

impl MidiBackend for JackMidiBackend {
    fn ports(&self) -> IoResult<Vec<MidiPortInfo>> {
        Ok(self
            .client()
            .ports(None, Some(MIDI), PortFlags::empty())
            .iter()
            .filter_map(|p| {
                if self.shared.is_virtual(p) {
                    let mut info = self.info(p)?;
                    info.direction = MidiDirection::Output;
                    info.is_virtual = true;
                    Some(info)
                } else if self.shared.is_ours(p) {
                    None
                } else {
                    self.info(p)
                }
            })
            .collect())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> IoResult<Box<dyn MidiInput>> {
        let info = self.find(port, MidiDirection::Input)?;
        Ok(Box::new(ports::open_input(
            info,
            handler,
            self.shared.clone(),
        )?))
    }

    fn open_output(&self, port: &MidiPortId) -> IoResult<Box<dyn MidiOutput>> {
        let info = self.find(port, MidiDirection::Output)?;
        Ok(Box::new(ports::open_output(
            info,
            Some(port.0.clone()),
            self.shared.clone(),
        )?))
    }

    /// A JACK MIDI output port of ours that nothing is connected to yet: anyone can connect to it.
    fn create_virtual_output(&self, name: &str) -> IoResult<Box<dyn MidiOutput>> {
        let info = MidiPortInfo {
            id: MidiPortId(String::new()),
            name: name.to_string(),
            direction: MidiDirection::Output,
            is_virtual: true,
        };
        Ok(Box::new(ports::open_output(
            info,
            None,
            self.shared.clone(),
        )?))
    }

    fn set_event_handler(&self, handler: MidiEventHandler) {
        *self.shared.handler.lock().unwrap() = Some(Arc::new(handler));
    }

    /// The host clock, which JACK audio blocks are stamped on too.
    fn host_time_ns(&self) -> u64 {
        super::clock::host_ns()
    }
}
