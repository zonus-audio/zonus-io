//! The ALSA sequencer: every sequencer port that exports MIDI, with hot-plug from the system
//! announce port, input stamped by a queue, output scheduled on a queue, SysEx of any size.
//!
//! Two sequencer clients, because an alsa-lib handle is not thread-safe: "Zonus in" (its ports
//! receive; a thread reads it) and "Zonus" (its ports send, scheduled on its queue; our virtual
//! outputs are ports of it). Ids are `client:port` as ALSA numbers them; names are the port's name.
//!
//! # Measured (Docker on a Mac, the host's kernel sequencer, 2026-10-20; `tests/alsa_seq.rs`)
//!
//! | what | figure |
//! |---|---|
//! | input pool granted | 2000 cells (the 70000-byte SysEx was lost with the default) |
//! | a note scheduled 50 ms ahead, looped back | 1.9–2.6 ms late (no real-time scheduling in the container) |
//! | a 70000-byte SysEx, looped back | whole |
//! | another program's port appearing and leaving | `ListChanged`, then `Removed` |

mod input;
mod output;

use std::ffi::CString;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alsa::seq::{Addr, ClientIter, PortCap, PortIter, Seq};
use zonus_io_api::{
    IoError, IoResult, MidiBackend, MidiDeviceEvent, MidiDirection, MidiEventHandler, MidiInput,
    MidiInputHandler, MidiOutput, MidiPortId, MidiPortInfo,
};

use super::clock::host_ns;
use input::InputClient;
use output::OutputClient;

pub(crate) fn alsa_error(what: &str, e: alsa::Error) -> IoError {
    IoError::Backend(format!("{what}: {e}"))
}

pub(crate) fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).expect("no NUL left")
}

pub(crate) fn port_id(a: Addr) -> MidiPortId {
    MidiPortId(format!("{}:{}", a.client, a.port))
}

fn parse_id(id: &MidiPortId) -> Option<Addr> {
    let (c, p) = id.0.split_once(':')?;
    Some(Addr {
        client: c.parse().ok()?,
        port: p.parse().ok()?,
    })
}

/// A started queue and where its real time sits on the host clock. The queue runs on the kernel's
/// system timer, which NTP may slew against CLOCK_MONOTONIC_RAW, so the offset is measured again
/// whenever the sequencer is used (every send, every batch received).
pub(crate) struct QueueClock {
    pub queue: i32,
    offset_ns: AtomicI64,
}

impl QueueClock {
    pub fn start(seq: &Seq, name: &str) -> IoResult<Self> {
        let queue = seq
            .alloc_named_queue(&cstr(name))
            .map_err(|e| alsa_error("allocate a queue", e))?;
        seq.control_queue(queue, alsa::seq::EventType::Start, 0, None)
            .and_then(|_| seq.drain_output())
            .map_err(|e| alsa_error("start the queue", e))?;
        let clock = Self {
            queue,
            offset_ns: AtomicI64::new(0),
        };
        clock.resync(seq)?;
        Ok(clock)
    }

    /// Reads the queue's time between two readings of the host clock.
    pub fn resync(&self, seq: &Seq) -> IoResult<()> {
        let before = host_ns();
        let real = seq
            .get_queue_status(self.queue)
            .map_err(|e| alsa_error("read the queue", e))?
            .get_real_time();
        let after = host_ns();
        let mid = (before / 2 + after / 2) as i128;
        self.offset_ns
            .store((mid - real.as_nanos() as i128) as i64, Ordering::Relaxed);
        Ok(())
    }

    pub fn to_host(&self, real: Duration) -> u64 {
        (real.as_nanos() as i64 + self.offset_ns.load(Ordering::Relaxed)).max(0) as u64
    }

    pub fn to_queue(&self, host_ns: u64) -> Duration {
        Duration::from_nanos(
            (host_ns as i64 - self.offset_ns.load(Ordering::Relaxed)).max(0) as u64,
        )
    }
}

/// Something open on a sequencer address, for `Removed`.
struct Open {
    token: u64,
    target: Addr,
    id: MidiPortId,
}

/// What both clients share.
#[derive(Default)]
pub(crate) struct Shared {
    handler: Mutex<Option<Arc<MidiEventHandler>>>,
    open: Mutex<Vec<Open>>,
    next: AtomicU64,
}

impl Shared {
    pub fn emit(&self, event: MidiDeviceEvent) {
        let handler = self.handler.lock().unwrap().clone();
        if let Some(h) = handler {
            h(event);
        }
    }

    pub fn track(&self, target: Addr, id: &MidiPortId) -> u64 {
        let token = self.next.fetch_add(1, Ordering::Relaxed);
        self.open.lock().unwrap().push(Open {
            token,
            target,
            id: id.clone(),
        });
        token
    }

    pub fn untrack(&self, token: u64) {
        self.open.lock().unwrap().retain(|o| o.token != token);
    }

    /// A port (or, with `port` none, a whole client) left: what we had open there is gone.
    pub fn gone(&self, client: i32, port: Option<i32>) {
        let mut ids: Vec<MidiPortId> = {
            let mut open = self.open.lock().unwrap();
            let hit =
                |o: &Open| o.target.client == client && port.is_none_or(|p| o.target.port == p);
            let ids = open
                .iter()
                .filter(|o| hit(o))
                .map(|o| o.id.clone())
                .collect();
            open.retain(|o| !hit(o));
            ids
        };
        ids.dedup();
        ids.into_iter()
            .for_each(|id| self.emit(MidiDeviceEvent::Removed(id)));
    }
}

/// The ALSA sequencer backend.
pub struct AlsaMidiBackend {
    input: Arc<InputClient>,
    output: OutputClient,
    shared: Arc<Shared>,
}

impl AlsaMidiBackend {
    pub fn new() -> IoResult<Self> {
        let shared = Arc::new(Shared::default());
        let input = InputClient::new(shared.clone())?;
        let output = OutputClient::new()?;
        Ok(Self {
            input,
            output,
            shared,
        })
    }

    /// The input pool the kernel granted (cells) and how often it reported dropping input.
    pub fn input_health(&self) -> (u32, u64) {
        self.input.input_health()
    }

    fn ours(&self, client: i32) -> bool {
        client == self.input.client_id() || client == self.output.client_id()
    }

    /// Every exported port, as zero, one or two entries (a port can both send and receive).
    fn scan(&self) -> Vec<MidiPortInfo> {
        let seq = self.input.seq();
        let mut found = Vec::new();
        for client in ClientIter::new(&seq) {
            let c = client.get_client();
            // Client 0 is the system (timer and announce); our input client offers nothing.
            if c == 0 || c == self.input.client_id() {
                continue;
            }
            for port in PortIter::new(&seq, c) {
                let caps = port.get_capability();
                if caps.contains(PortCap::NO_EXPORT) {
                    continue;
                }
                let addr = port.addr();
                let name = port.get_name().unwrap_or_default().to_string();
                let virtual_out = self.ours(c) && self.output.is_virtual(addr.port);
                if self.ours(c) && !virtual_out {
                    continue;
                }
                let mut push = |direction| {
                    found.push(MidiPortInfo {
                        id: port_id(addr),
                        name: name.clone(),
                        direction,
                        is_virtual: virtual_out,
                    })
                };
                if virtual_out {
                    push(MidiDirection::Output);
                    continue;
                }
                if caps.contains(PortCap::READ | PortCap::SUBS_READ) {
                    push(MidiDirection::Input);
                }
                if caps.contains(PortCap::WRITE | PortCap::SUBS_WRITE) {
                    push(MidiDirection::Output);
                }
            }
        }
        found
    }

    /// The port behind an id, if it can be used that way. Our virtual outputs can be opened as
    /// inputs: that is how a test hears what we send.
    fn find(&self, id: &MidiPortId, direction: MidiDirection) -> IoResult<(Addr, MidiPortInfo)> {
        let not_found = || IoError::NotFound(id.0.clone());
        let addr = parse_id(id).ok_or_else(not_found)?;
        let port = self
            .input
            .seq()
            .get_any_port_info(addr)
            .map_err(|_| not_found())?;
        let caps = port.get_capability();
        let wanted = match direction {
            MidiDirection::Input => PortCap::READ | PortCap::SUBS_READ,
            MidiDirection::Output => PortCap::WRITE | PortCap::SUBS_WRITE,
        };
        if !caps.contains(wanted) {
            return Err(not_found());
        }
        let info = MidiPortInfo {
            id: id.clone(),
            name: port.get_name().unwrap_or_default().to_string(),
            direction,
            is_virtual: false,
        };
        Ok((addr, info))
    }
}

impl MidiBackend for AlsaMidiBackend {
    fn ports(&self) -> IoResult<Vec<MidiPortInfo>> {
        Ok(self.scan())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> IoResult<Box<dyn MidiInput>> {
        let (source, info) = self.find(port, MidiDirection::Input)?;
        Ok(Box::new(input::open(&self.input, source, info, handler)?))
    }

    fn open_output(&self, port: &MidiPortId) -> IoResult<Box<dyn MidiOutput>> {
        let (dest, info) = self.find(port, MidiDirection::Output)?;
        Ok(Box::new(output::open(
            &self.output,
            Some(dest),
            info,
            &self.shared,
        )?))
    }

    fn create_virtual_output(&self, name: &str) -> IoResult<Box<dyn MidiOutput>> {
        let info = MidiPortInfo {
            id: MidiPortId(String::new()),
            name: name.to_string(),
            direction: MidiDirection::Output,
            is_virtual: true,
        };
        Ok(Box::new(output::open(
            &self.output,
            None,
            info,
            &self.shared,
        )?))
    }

    fn set_event_handler(&self, handler: MidiEventHandler) {
        *self.shared.handler.lock().unwrap() = Some(Arc::new(handler));
    }

    fn host_time_ns(&self) -> u64 {
        host_ns()
    }
}
