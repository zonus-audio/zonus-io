//! One JACK client per open MIDI port.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use jack::{
    AsyncClient, Client, ClientOptions, Control, MidiIn, MidiOut, NotificationHandler, Port,
    PortId, ProcessHandler, ProcessScope, RawMidi,
};
use zonus_io_api::{
    IoError, IoResult, MidiDeviceEvent, MidiEvent, MidiInput, MidiInputHandler, MidiOutput,
    MidiPortId, MidiPortInfo,
};

use super::super::clock::host_ns;
use super::{Shared, jack_error};

/// Bytes of queued output between the sender thread and the process callback.
const RING_BYTES: usize = 256 * 1024;
/// `[host time ns: u64][length: u32]` before each queued message.
const HEADER: usize = 12;
/// The largest message the process callback copies out of the ring.
const MAX_MESSAGE: usize = 64 * 1024;

/// Notices that the port we are wired to has gone (a device unplugged, a client closed). jackd2
/// drops the connection before it unregisters the port, so a dropped connection alone cannot tell
/// a departure from a person disconnecting; the port's unregistration and its client's departure
/// can, and either one is reported once.
struct Notify {
    target: Option<String>,
    shared: Arc<Shared>,
    removed: AtomicBool,
}

impl Notify {
    fn gone(&self) {
        if let Some(target) = &self.target
            && !self.removed.swap(true, Ordering::AcqRel)
        {
            self.shared
                .emit(MidiDeviceEvent::Removed(MidiPortId(target.clone())));
        }
    }

    fn owner(&self) -> Option<&str> {
        self.target.as_deref().and_then(|t| t.split(':').next())
    }
}

impl NotificationHandler for Notify {
    fn port_registration(&mut self, client: &Client, id: PortId, registered: bool) {
        let ours = client
            .port_by_id(id)
            .and_then(|p| p.name().ok())
            .is_some_and(|n| Some(n.as_str()) == self.target.as_deref());
        if !registered && ours {
            self.gone();
        }
    }

    fn client_registration(&mut self, _: &Client, name: &str, registered: bool) {
        if !registered && Some(name) == self.owner() {
            self.gone();
        }
    }

    fn ports_connected(&mut self, client: &Client, _: PortId, _: PortId, connected: bool) {
        if let Some(target) = &self.target
            && !connected
            && client.port_by_name(target).is_none()
        {
            self.gone();
        }
    }
}

fn new_client(base: &str, shared: &Shared) -> IoResult<Client> {
    let (client, _) =
        Client::new(base, ClientOptions::NO_START_SERVER).map_err(|e| jack_error("JACK", e))?;
    shared
        .ours
        .lock()
        .unwrap()
        .insert(client.name().to_string());
    Ok(client)
}

fn forget(shared: &Shared, name: &str) {
    shared.ours.lock().unwrap().remove(name);
}

// ------------------------------------------------------------------------------------- input

struct InProcess {
    port: Port<MidiIn>,
    handler: Box<dyn MidiInputHandler>,
    ns_per_frame: f64,
}

impl ProcessHandler for InProcess {
    fn process(&mut self, _: &Client, ps: &ProcessScope) -> Control {
        // When this cycle's callback began, on the host clock; an event's frame adds to it.
        let base = host_ns();
        for ev in self.port.iter(ps) {
            self.handler.receive(MidiEvent {
                host_time_ns: base + (f64::from(ev.time) * self.ns_per_frame) as u64,
                bytes: ev.bytes,
            });
        }
        Control::Continue
    }
}

pub(crate) struct JackMidiInput {
    info: MidiPortInfo,
    client: Option<AsyncClient<Notify, InProcess>>,
    name: String,
    shared: Arc<Shared>,
}

impl MidiInput for JackMidiInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

impl Drop for JackMidiInput {
    fn drop(&mut self) {
        drop(self.client.take());
        forget(&self.shared, &self.name);
    }
}

pub(crate) fn open_input(
    info: MidiPortInfo,
    handler: Box<dyn MidiInputHandler>,
    shared: Arc<Shared>,
) -> IoResult<JackMidiInput> {
    let client = new_client("Zonus MIDI in", &shared)?;
    let name = client.name().to_string();
    let port = client
        .register_port("in", MidiIn::default())
        .map_err(|e| jack_error("register a MIDI port", e))?;
    let process = InProcess {
        port,
        handler,
        ns_per_frame: 1.0e9 / f64::from(client.sample_rate()),
    };
    let notify = Notify {
        target: Some(info.id.0.clone()),
        shared: shared.clone(),
        removed: AtomicBool::new(false),
    };
    let active = client
        .activate_async(notify, process)
        .map_err(|e| jack_error("activate a MIDI input", e))?;
    active
        .as_client()
        .connect_ports_by_name(&info.id.0, &format!("{name}:in"))
        .map_err(|e| jack_error(&format!("connect {}", info.id.0), e))?;
    Ok(JackMidiInput {
        info,
        client: Some(active),
        name,
        shared,
    })
}

// ------------------------------------------------------------------------------------ output

struct OutProcess {
    port: Port<MidiOut>,
    ring: rtrb::Consumer<u8>,
    scratch: Vec<u8>,
    rate: f64,
    dropped: Arc<AtomicU64>,
}

/// The next queued message's time and length, without taking it (an uncommitted `ReadChunk`
/// consumes nothing).
fn peek(ring: &mut rtrb::Consumer<u8>) -> Option<(u64, usize)> {
    {
        let chunk = ring.read_chunk(HEADER).ok()?;
        let (a, b) = chunk.as_slices();
        let mut h = [0u8; HEADER];
        h[..a.len()].copy_from_slice(a);
        h[a.len()..].copy_from_slice(b);
        let time = u64::from_le_bytes(h[..8].try_into().unwrap());
        let len = u32::from_le_bytes(h[8..].try_into().unwrap()) as usize;
        Some((time, len))
    }
}

impl ProcessHandler for OutProcess {
    /// Writes every queued message whose time falls before the next cycle, at its frame.
    fn process(&mut self, _: &Client, ps: &ProcessScope) -> Control {
        // This cycle covers the host times from its start for as long as its frames last.
        let start = host_ns();
        let frames = ps.n_frames();
        let mut writer = self.port.writer(ps);
        let mut last = 0u32;
        while let Some((time_ns, len)) = peek(&mut self.ring) {
            let end = start + (f64::from(frames) * 1.0e9 / self.rate) as u64;
            if time_ns >= end {
                break;
            }
            let Ok(chunk) = self.ring.read_chunk(HEADER + len) else {
                break;
            };
            let at = time_ns.saturating_sub(start) as f64 * self.rate / 1.0e9;
            // JACK wants events in time order within the cycle.
            let offset = (at as u32).min(frames.saturating_sub(1)).max(last);
            let (a, b) = chunk.as_slices();
            let n = len.min(MAX_MESSAGE);
            self.scratch.clear();
            self.scratch
                .extend(a.iter().chain(b.iter()).skip(HEADER).take(n).copied());
            let fits = len <= MAX_MESSAGE
                && writer
                    .write(&RawMidi {
                        time: offset,
                        bytes: &self.scratch,
                    })
                    .is_ok();
            if !fits {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            chunk.commit_all();
            last = offset;
        }
        Control::Continue
    }
}

/// An open JACK MIDI output.
pub struct JackMidiOutput {
    info: MidiPortInfo,
    client: Option<AsyncClient<Notify, OutProcess>>,
    ring: rtrb::Producer<u8>,
    dropped: Arc<AtomicU64>,
    name: String,
    shared: Arc<Shared>,
}

impl JackMidiOutput {
    /// Messages the JACK buffer had no room for (a SysEx larger than a cycle's MIDI buffer).
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl MidiOutput for JackMidiOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    fn send_at(&mut self, host_time_ns: u64, bytes: &[u8]) -> IoResult<()> {
        if bytes.first().is_none_or(|&b| b < 0x80) {
            return Err(IoError::Unsupported(format!(
                "{}: not a MIDI message: {bytes:02X?}",
                self.info.name
            )));
        }
        let total = HEADER + bytes.len();
        let chunk = self.ring.write_chunk_uninit(total).map_err(|_| {
            IoError::Busy(format!("{}: the MIDI output queue is full", self.info.name))
        })?;
        let header = host_time_ns
            .to_le_bytes()
            .into_iter()
            .chain((bytes.len() as u32).to_le_bytes());
        chunk.fill_from_iter(header.chain(bytes.iter().copied()));
        Ok(())
    }
}

impl Drop for JackMidiOutput {
    fn drop(&mut self) {
        drop(self.client.take());
        self.shared.virtuals.lock().unwrap().remove(&self.info.id.0);
        forget(&self.shared, &self.name);
    }
}

/// An output wired to `target`, or a virtual one (`target` none) others connect to.
pub(crate) fn open_output(
    mut info: MidiPortInfo,
    target: Option<String>,
    shared: Arc<Shared>,
) -> IoResult<JackMidiOutput> {
    let client = new_client("Zonus MIDI out", &shared)?;
    let name = client.name().to_string();
    let short = if info.is_virtual {
        info.name.replace(':', "_")
    } else {
        "out".to_string()
    };
    let port = client
        .register_port(&short, MidiOut::default())
        .map_err(|e| jack_error("register a MIDI port", e))?;
    if info.is_virtual {
        info.id = MidiPortId(format!("{name}:{short}"));
        shared.virtuals.lock().unwrap().insert(info.id.0.clone());
    }
    let (producer, consumer) = rtrb::RingBuffer::new(RING_BYTES);
    let dropped = Arc::new(AtomicU64::new(0));
    let process = OutProcess {
        port,
        ring: consumer,
        scratch: Vec::with_capacity(MAX_MESSAGE),
        rate: f64::from(client.sample_rate()),
        dropped: dropped.clone(),
    };
    let notify = Notify {
        target: target.clone(),
        shared: shared.clone(),
        removed: AtomicBool::new(false),
    };
    let active = client
        .activate_async(notify, process)
        .map_err(|e| jack_error("activate a MIDI output", e))?;
    if let Some(target) = &target {
        active
            .as_client()
            .connect_ports_by_name(&format!("{name}:{short}"), target)
            .map_err(|e| jack_error(&format!("connect {target}"), e))?;
    }
    Ok(JackMidiOutput {
        info,
        client: Some(active),
        ring: producer,
        dropped,
        name,
        shared,
    })
}
