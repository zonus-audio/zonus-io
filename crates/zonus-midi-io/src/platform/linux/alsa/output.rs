//! "Zonus": the client whose ports send. Events are scheduled on its queue at their host time
//! (the kernel delivers them then); a time already past goes out directly.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use alsa::Direction;
use alsa::seq::{
    Addr, Event, EventType, MidiEvent as Encoder, PortCap, PortSubscribe, PortType, Seq,
};
use zonus_io_api::{IoError, IoResult, MidiOutput, MidiPortInfo};

use super::super::clock::host_ns;
use super::{QueueClock, Shared, alsa_error, cstr, port_id};

/// SysEx goes out in pieces of this many bytes, one event each, as amidi and the kernel's
/// rawmidi bridge do; receivers (ours included) join them.
const SYSEX_PIECE: usize = 256;

struct Inner {
    seq: Seq,
    encoder: Encoder,
}

// SAFETY: `snd_midi_event` is a plain encoder state with no thread affinity; it is only touched
// under the mutex that owns `Inner`, as the sequencer handle is.
unsafe impl Send for Inner {}

pub(crate) struct OutputClient {
    inner: Arc<Mutex<Inner>>,
    client_id: i32,
    clock: Arc<QueueClock>,
    virtuals: Arc<Mutex<HashSet<i32>>>,
}

impl OutputClient {
    pub fn new() -> IoResult<Self> {
        let seq = Seq::open(None, Some(Direction::Playback), false)
            .map_err(|e| alsa_error("open the ALSA sequencer", e))?;
        seq.set_client_name(&cstr("Zonus"))
            .map_err(|e| alsa_error("name the client", e))?;
        let client_id = seq.client_id().map_err(|e| alsa_error("client id", e))?;
        let clock = QueueClock::start(&seq, "Zonus out")?;
        let encoder =
            Encoder::new(SYSEX_PIECE as u32).map_err(|e| alsa_error("MIDI encoder", e))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner { seq, encoder })),
            client_id,
            clock: Arc::new(clock),
            virtuals: Arc::default(),
        })
    }

    pub fn client_id(&self) -> i32 {
        self.client_id
    }

    pub fn is_virtual(&self, port: i32) -> bool {
        self.virtuals.lock().unwrap().contains(&port)
    }
}

pub(crate) struct AlsaMidiOutput {
    info: MidiPortInfo,
    inner: Arc<Mutex<Inner>>,
    clock: Arc<QueueClock>,
    port: i32,
    virtuals: Arc<Mutex<HashSet<i32>>>,
    shared: Arc<Shared>,
    token: Option<u64>,
}

/// Addresses an event from `port` to its subscribers, at `host_time_ns` on the queue, or at once
/// when that time has passed.
fn address(ev: &mut Event<'_>, port: i32, clock: &QueueClock, host_time_ns: u64) {
    ev.set_source(port);
    ev.set_subs();
    if host_time_ns > host_ns() {
        ev.schedule_real(clock.queue, false, clock.to_queue(host_time_ns));
    } else {
        ev.set_direct();
    }
}

impl MidiOutput for AlsaMidiOutput {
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
        let fail = |e| alsa_error(&format!("{}: send", self.info.id.0), e);
        let mut inner = self.inner.lock().unwrap();
        let Inner { seq, encoder } = &mut *inner;
        self.clock.resync(seq)?;
        if bytes[0] == 0xF0 {
            for piece in bytes.chunks(SYSEX_PIECE) {
                let mut ev = Event::new_ext(EventType::Sysex, piece);
                address(&mut ev, self.port, &self.clock, host_time_ns);
                seq.event_output(&mut ev).map_err(fail)?;
            }
        } else {
            let mut at = 0;
            while at < bytes.len() {
                let (used, ev) = encoder
                    .encode(&bytes[at..])
                    .map_err(|e| alsa_error("encode MIDI", e))?;
                if let Some(mut ev) = ev {
                    address(&mut ev, self.port, &self.clock, host_time_ns);
                    seq.event_output(&mut ev).map_err(fail)?;
                }
                if used == 0 {
                    break;
                }
                at += used;
            }
        }
        seq.drain_output().map(|_| ()).map_err(fail)
    }
}

impl Drop for AlsaMidiOutput {
    fn drop(&mut self) {
        if let Some(t) = self.token {
            self.shared.untrack(t);
        }
        self.virtuals.lock().unwrap().remove(&self.port);
        let _ = self.inner.lock().unwrap().seq.delete_port(self.port);
    }
}

/// A port of ours wired to `dest`, or a virtual one (`dest` none) others subscribe to.
pub(crate) fn open(
    client: &OutputClient,
    dest: Option<Addr>,
    mut info: MidiPortInfo,
    shared: &Arc<Shared>,
) -> IoResult<AlsaMidiOutput> {
    let inner = client.inner.lock().unwrap();
    let (name, caps) = match dest {
        Some(_) => (
            format!("out {}", info.name),
            PortCap::READ | PortCap::NO_EXPORT,
        ),
        None => (info.name.clone(), PortCap::READ | PortCap::SUBS_READ),
    };
    let port = inner
        .seq
        .create_simple_port(
            &cstr(&name),
            caps,
            PortType::MIDI_GENERIC | PortType::APPLICATION,
        )
        .map_err(|e| alsa_error("create an output port", e))?;
    if let Some(dest) = dest {
        let sub = PortSubscribe::empty().map_err(|e| alsa_error("subscribe", e))?;
        sub.set_sender(Addr {
            client: client.client_id,
            port,
        });
        sub.set_dest(dest);
        if let Err(e) = inner.seq.subscribe_port(&sub) {
            let _ = inner.seq.delete_port(port);
            return Err(alsa_error(&format!("connect to {}", info.id.0), e));
        }
    } else {
        info.id = port_id(Addr {
            client: client.client_id,
            port,
        });
        client.virtuals.lock().unwrap().insert(port);
    }
    drop(inner);
    let token = dest.map(|d| shared.track(d, &info.id));
    Ok(AlsaMidiOutput {
        info,
        inner: client.inner.clone(),
        clock: client.clock.clone(),
        port,
        virtuals: client.virtuals.clone(),
        shared: shared.clone(),
        token,
    })
}
