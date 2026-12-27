//! "Zonus in": the client whose ports receive, and the thread that reads it.
//!
//! The handle is non-blocking and sits behind a mutex. The reader waits in `poll()` on its file
//! descriptors without holding the lock, then takes it to drain what arrived; opening and closing
//! ports take it briefly. An `eventfd` wakes the reader to stop.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use alsa::Direction;
use alsa::poll::Descriptors;
use alsa::seq::{Addr, EventType, MidiEvent as Decoder, PortCap, PortSubscribe, PortType, Seq};
use zonus_io_api::{
    IoResult, MidiDeviceEvent, MidiEvent, MidiInput, MidiInputHandler, MidiPortInfo,
};

use super::{QueueClock, Shared, alsa_error, cstr};

struct Port {
    handler: Box<dyn MidiInputHandler>,
    /// A SysEx arrives in pieces (one event per piece); it is delivered whole.
    sysex: Vec<u8>,
}

pub(crate) struct InputClient {
    seq: Mutex<Seq>,
    client_id: i32,
    clock: QueueClock,
    announce_port: i32,
    /// The input pool the kernel granted, in cells.
    pool: u32,
    /// How often the kernel reported dropping input.
    overruns: std::sync::atomic::AtomicU64,
    ports: Mutex<HashMap<i32, Port>>,
    shared: Arc<Shared>,
    wake: i32,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl InputClient {
    pub fn new(shared: Arc<Shared>) -> IoResult<Arc<Self>> {
        // No direction: duplex (it receives, and it sends the queue's start).
        let seq =
            Seq::open(None, None, true).map_err(|e| alsa_error("open the ALSA sequencer", e))?;
        seq.set_client_name(&cstr("Zonus in"))
            .map_err(|e| alsa_error("name the client", e))?;
        let client_id = seq.client_id().map_err(|e| alsa_error("client id", e))?;
        // The kernel holds a receiver's events in a pool of cells; when a sender bursts (a large
        // SysEx from another program) faster than this thread wakes, an overfull pool drops
        // them. Ask for the largest pool the kernel grants, and a large read buffer.
        let pool = [2000u32, 1000, 500]
            .into_iter()
            .find(|&n| seq.set_client_pool_input(n).is_ok())
            .unwrap_or(0);
        let _ = seq.input().set_input_buffer_size(64 * 1024);
        let clock = QueueClock::start(&seq, "Zonus in")?;
        // The system announce port tells every client about clients and ports coming and going.
        let announce_port = seq
            .create_simple_port(
                &cstr("announce"),
                PortCap::WRITE | PortCap::NO_EXPORT,
                PortType::APPLICATION,
            )
            .map_err(|e| alsa_error("create the announce port", e))?;
        let sub = PortSubscribe::empty().map_err(|e| alsa_error("subscribe", e))?;
        sub.set_sender(Addr::system_announce());
        sub.set_dest(Addr {
            client: client_id,
            port: announce_port,
        });
        seq.subscribe_port(&sub)
            .map_err(|e| alsa_error("subscribe to announcements", e))?;
        // SAFETY: plain syscall; the descriptor is closed in Drop.
        let wake = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        let client = Arc::new(Self {
            seq: Mutex::new(seq),
            client_id,
            clock,
            announce_port,
            pool,
            overruns: Default::default(),
            ports: Mutex::default(),
            shared,
            wake,
            thread: Mutex::new(None),
        });
        let reader = Arc::downgrade(&client);
        let handle = std::thread::Builder::new()
            .name("zonus-alsa-seq-in".into())
            .spawn(move || read_loop(reader))
            .map_err(|e| zonus_io_api::IoError::Backend(format!("reader thread: {e}")))?;
        *client.thread.lock().unwrap() = Some(handle);
        Ok(client)
    }

    pub fn client_id(&self) -> i32 {
        self.client_id
    }

    /// The input pool the kernel granted (cells) and how often it reported dropping input.
    pub fn input_health(&self) -> (u32, u64) {
        (
            self.pool,
            self.overruns.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn seq(&self) -> MutexGuard<'_, Seq> {
        self.seq.lock().unwrap()
    }

    /// Drains what arrived. Returns false when the handle failed for good.
    fn drain(&self) -> bool {
        let seq = self.seq.lock().unwrap();
        let _ = self.clock.resync(&seq);
        let mut input = seq.input();
        let mut decoder = Decoder::new(256).ok();
        let mut bytes = [0u8; 256];
        loop {
            match input.event_input_pending(true) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
            let mut ev = match input.event_input() {
                Ok(ev) => ev,
                // The kernel dropped events (an overrun): say so once in a while and read on.
                Err(e) if e.errno() == libc::ENOSPC => {
                    self.overruns
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                // EAGAIN: nothing after all.
                Err(_) => return true,
            };
            let dest = ev.get_dest().port;
            if dest == self.announce_port {
                self.announced(&ev);
                continue;
            }
            let host_time_ns = ev
                .get_time()
                .map_or_else(super::super::clock::host_ns, |t| self.clock.to_host(t));
            let mut ports = self.ports.lock().unwrap();
            let Some(port) = ports.get_mut(&dest) else {
                continue;
            };
            if ev.get_type() == EventType::Sysex {
                let piece = ev.get_ext().unwrap_or_default();
                if piece.first() == Some(&0xF0) {
                    port.sysex.clear();
                }
                port.sysex.extend_from_slice(piece);
                if port.sysex.first() == Some(&0xF0) && port.sysex.last() == Some(&0xF7) {
                    port.handler.receive(MidiEvent {
                        host_time_ns,
                        bytes: &port.sysex,
                    });
                    port.sysex.clear();
                }
                continue;
            }
            if let Some(d) = decoder.as_mut()
                && let Ok(n) = d.decode(&mut bytes, &mut ev)
                && n > 0
            {
                port.handler.receive(MidiEvent {
                    host_time_ns,
                    bytes: &bytes[..n],
                });
            }
        }
    }

    fn announced(&self, ev: &alsa::seq::Event<'_>) {
        match ev.get_type() {
            EventType::PortExit => {
                if let Some(a) = ev.get_data::<Addr>() {
                    self.shared.gone(a.client, Some(a.port));
                }
            }
            EventType::ClientExit => {
                if let Some(a) = ev.get_data::<Addr>() {
                    self.shared.gone(a.client, None);
                }
            }
            EventType::PortStart | EventType::ClientStart | EventType::PortChange => {}
            _ => return,
        }
        self.shared.emit(MidiDeviceEvent::ListChanged);
    }
}

fn read_loop(client: std::sync::Weak<InputClient>) {
    let Some(c) = client.upgrade() else { return };
    let mut fds = {
        let seq = c.seq.lock().unwrap();
        (&*seq, Some(Direction::Capture)).get().unwrap_or_default()
    };
    fds.push(libc::pollfd {
        fd: c.wake,
        events: libc::POLLIN,
        revents: 0,
    });
    drop(c);
    loop {
        fds.iter_mut().for_each(|f| f.revents = 0);
        // SAFETY: a valid array of pollfds.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if n < 0 {
            continue; // EINTR
        }
        if fds.last().is_some_and(|f| f.revents != 0) {
            return;
        }
        let Some(c) = client.upgrade() else { return };
        if !c.drain() {
            return;
        }
    }
}

impl Drop for InputClient {
    fn drop(&mut self) {
        let one: u64 = 1;
        // SAFETY: writing 8 bytes to our eventfd wakes the reader, which then exits.
        unsafe { libc::write(self.wake, (&one as *const u64).cast(), 8) };
        if let Some(t) = self.thread.lock().unwrap().take()
            && t.thread().id() != std::thread::current().id()
        {
            let _ = t.join();
        }
        unsafe { libc::close(self.wake) };
    }
}

pub(crate) struct AlsaMidiInput {
    info: MidiPortInfo,
    client: Arc<InputClient>,
    port: i32,
    token: u64,
}

impl MidiInput for AlsaMidiInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

impl Drop for AlsaMidiInput {
    fn drop(&mut self) {
        self.client.shared.untrack(self.token);
        let seq = self.client.seq.lock().unwrap();
        let _ = seq.delete_port(self.port);
        self.client.ports.lock().unwrap().remove(&self.port);
    }
}

/// A port of ours subscribed to `source`, stamped by our queue in real time.
pub(crate) fn open(
    client: &Arc<InputClient>,
    source: Addr,
    info: MidiPortInfo,
    handler: Box<dyn MidiInputHandler>,
) -> IoResult<AlsaMidiInput> {
    let seq = client.seq.lock().unwrap();
    let port = seq
        .create_simple_port(
            &cstr(&format!("in {}", info.name)),
            PortCap::WRITE | PortCap::SUBS_WRITE | PortCap::NO_EXPORT,
            PortType::MIDI_GENERIC | PortType::APPLICATION,
        )
        .map_err(|e| alsa_error("create an input port", e))?;
    client.ports.lock().unwrap().insert(
        port,
        Port {
            handler,
            sysex: Vec::with_capacity(64 * 1024),
        },
    );
    let sub = PortSubscribe::empty().map_err(|e| alsa_error("subscribe", e))?;
    sub.set_sender(source);
    sub.set_dest(Addr {
        client: client.client_id,
        port,
    });
    sub.set_queue(client.clock.queue);
    sub.set_time_real(true);
    sub.set_time_update(true);
    if let Err(e) = seq.subscribe_port(&sub) {
        client.ports.lock().unwrap().remove(&port);
        let _ = seq.delete_port(port);
        return Err(alsa_error(&format!("subscribe to {}", info.id.0), e));
    }
    drop(seq);
    let token = client.shared.track(source, &info.id);
    Ok(AlsaMidiInput {
        info,
        client: client.clone(),
        port,
        token,
    })
}
