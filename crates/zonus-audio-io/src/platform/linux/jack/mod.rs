//! JACK: the server's clock, its buffer size, its ports.
//!
//! A *device* is a JACK client, by its name, which is what settings hold. Of all the clients with ports,
//! other applications among them, only those that own physical audio ports are devices (`system` under jackd; each card under PipeWire's JACK
//! shim). Its capture ports are the inputs and its playback ports the outputs, named as JACK names
//! them. The rate and the buffer size are the server's: one rate, and `min == max` sizes.
//!
//! Every stream is a JACK client of its own, named "Zonus" (JACK numbers a second one). `open`
//! registers its ports and prepares the callback; `start` activates it and connects the ports;
//! `stop` deactivates it.
//!
//! # Measured (Docker on a Mac, Ubuntu 24.04, jackd2 1.9.21, dummy driver, 2026-10-20; `tests/jack.rs`)
//!
//! | what | figure |
//! |---|---|
//! | a duplex stream fed back into itself in the JACK graph | the impulse returns exactly 256 frames (one period) later |
//! | block time against the host clock read in the callback | 0–5 µs |
//! | `jack_get_time` against CLOCK_MONOTONIC_RAW / CLOCK_MONOTONIC | 0 µs / 173 s (hence the host clock) |
//! | the server's buffer size changed to 128 under a running stream | `ConfigChanged`, prepared again, still running |
//! | wake-ups of the dummy driver without real-time scheduling | 0.4–27 ms apart for a nominal 5.33 ms (the container's, not a real server's) |
//! | `rtsan` on the process callback | clean; an allocating callback aborts with `unsafe-library-call` |
//!
//! Not measured yet: a real server or PipeWire's shim with a sound card.

mod stream;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use jack::{Client, ClientOptions, NotificationHandler, PortFlags, PortId};
use zonus_io_api::{
    AudioBackend, AudioCallback, AudioStream, BackendKind, BufferSizes, ChannelInfo, DeviceEvent,
    DeviceEventHandler, DeviceId, DeviceInfo, IoError, IoResult, StreamConfig,
};

pub use stream::JackStream;

use super::watch::{Signal, Watch};

pub(crate) type Events = Arc<Mutex<Option<Arc<DeviceEventHandler>>>>;

pub(crate) fn emit(events: &Events, event: DeviceEvent) {
    let handler = events.lock().unwrap().clone();
    if let Some(h) = handler {
        h(event);
    }
}

pub(crate) fn jack_error(what: &str, e: jack::Error) -> IoError {
    match e {
        jack::Error::LibraryError(m) => IoError::NotFound(format!("{what}: no JACK library: {m}")),
        jack::Error::ClientError(s) => IoError::NotFound(format!("{what}: no JACK server ({s:?})")),
        e => IoError::Backend(format!("{what}: {e}")),
    }
}

pub(crate) const AUDIO: &str = "audio";

/// The physical audio ports, grouped by the client that owns them, in the server's order.
/// Capture ports are JACK *outputs* (they produce what the card captured).
pub(crate) struct Physical {
    pub devices: BTreeMap<String, (Vec<String>, Vec<String>)>,
    pub order: Vec<String>,
}

pub(crate) fn physical(client: &Client) -> Physical {
    let mut devices: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    let mut order = Vec::new();
    let mut add = |port: String, capture: bool| {
        let owner = port.split(':').next().unwrap_or_default().to_string();
        if !devices.contains_key(&owner) {
            order.push(owner.clone());
        }
        let entry = devices.entry(owner).or_default();
        if capture {
            entry.0.push(port);
        } else {
            entry.1.push(port);
        }
    };
    for p in client.ports(
        None,
        Some(AUDIO),
        PortFlags::IS_PHYSICAL | PortFlags::IS_OUTPUT,
    ) {
        add(p, true);
    }
    for p in client.ports(
        None,
        Some(AUDIO),
        PortFlags::IS_PHYSICAL | PortFlags::IS_INPUT,
    ) {
        add(p, false);
    }
    Physical { devices, order }
}

/// A channel is named by its port's short name (what follows the client's name), aliases aside.
fn channel_info(port: &str) -> ChannelInfo {
    ChannelInfo {
        name: port.split_once(':').map(|(_, s)| s.to_string()),
    }
}

pub(crate) fn device_infos(client: &Client) -> Vec<DeviceInfo> {
    let rate = client.sample_rate();
    let frames = client.buffer_size();
    let phys = physical(client);
    let first_in = phys
        .order
        .iter()
        .find(|d| !phys.devices[*d].0.is_empty())
        .cloned();
    let first_out = phys
        .order
        .iter()
        .find(|d| !phys.devices[*d].1.is_empty())
        .cloned();
    phys.order
        .iter()
        .map(|name| {
            let (capture, playback) = &phys.devices[name];
            DeviceInfo {
                id: DeviceId(name.clone()),
                name: name.clone(),
                backend: BackendKind::Jack,
                inputs: capture.iter().map(|p| channel_info(p)).collect(),
                outputs: playback.iter().map(|p| channel_info(p)).collect(),
                sample_rates: vec![rate],
                // The server's size; changing it is the server's business, not a stream's.
                buffer_sizes: BufferSizes::Range {
                    min: frames,
                    max: frames,
                },
                default_sample_rate: rate,
                default_buffer_frames: frames,
                is_default_input: first_in.as_deref() == Some(name.as_str()),
                is_default_output: first_out.as_deref() == Some(name.as_str()),
                // One server, one clock, one process callback for every port.
                supports_duplex: !capture.is_empty() && !playback.is_empty(),
            }
        })
        .collect()
}

/// Watches the port and client lists for the device list (`ListChanged`).
struct Monitor {
    events: Events,
    shutdown: Signal,
}

impl NotificationHandler for Monitor {
    fn client_registration(&mut self, _: &Client, _: &str, _: bool) {
        emit(&self.events, DeviceEvent::ListChanged);
    }

    fn port_registration(&mut self, client: &Client, id: PortId, registered: bool) {
        // A port that is gone cannot be asked whether it was physical; say so either way then.
        let physical = client
            .port_by_id(id)
            .is_none_or(|p| p.flags().contains(PortFlags::IS_PHYSICAL));
        if physical || !registered {
            emit(&self.events, DeviceEvent::ListChanged);
        }
    }

    unsafe fn shutdown(&mut self, _: jack::ClientStatus, _: &str) {
        self.shutdown.fire();
    }
}

/// The JACK backend. It exists only while a server runs: [`JackBackend::new`] connects a monitor
/// client and fails without one (it never starts a server).
pub struct JackBackend {
    monitor: jack::AsyncClient<Monitor, ()>,
    events: Events,
    _watch: Watch,
}

impl JackBackend {
    pub fn new() -> IoResult<Self> {
        let (client, _) = Client::new("Zonus monitor", ClientOptions::NO_START_SERVER)
            .map_err(|e| jack_error("JACK", e))?;
        let events: Events = Arc::default();
        let sink = events.clone();
        let watch = Watch::new("zonus-jack-watch", move || {
            emit(&sink, DeviceEvent::ListChanged);
        });
        let monitor = client
            .activate_async(
                Monitor {
                    events: events.clone(),
                    shutdown: watch.signal(),
                },
                (),
            )
            .map_err(|e| jack_error("activate the monitor client", e))?;
        Ok(Self {
            monitor,
            events,
            _watch: watch,
        })
    }

    /// [`AudioBackend::open`] with the concrete stream.
    pub fn open_stream(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<JackStream> {
        stream::open(
            self.monitor.as_client(),
            device,
            config,
            callback,
            self.events.clone(),
        )
    }
}

impl AudioBackend for JackBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Jack
    }

    fn devices(&self) -> IoResult<Vec<DeviceInfo>> {
        Ok(device_infos(self.monitor.as_client()))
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
