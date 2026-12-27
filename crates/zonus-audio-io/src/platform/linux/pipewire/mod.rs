//! Native PipeWire: the server's graph, its clock and its devices, without the JACK shim.
//!
//! A *device* is a card (its sinks' channels are the outputs, its sources' the inputs, named by
//! `audio.channel`), a node of no card (a virtual sink, a filter chain's input), or `default`,
//! which follows the system's default sink and source and is the default device. Ids are the
//! card's or node's PipeWire name (`card:alsa_card.pci-0000_00_1b.0`, `node:…`), which survive a
//! restart. The rates are the graph's (`clock.force-rate`, else `clock.allowed-rates`); the
//! buffer sizes run from `clock.min-quantum` to `clock.max-quantum`, the default the quantum the
//! graph runs at.
//!
//! A stream is one filter node ("Zonus") with a DSP port per channel each way, linked to the
//! device's ports (`link-factory`, not left behind). The graph orders it after the sources and
//! before the sinks, so one callback gets this cycle's input and makes this cycle's output -- the
//! duplex A1 asks for, on the device's clock. The node asks for the stream's rate (`node.rate`)
//! and block (`node.latency`); the graph may run another quantum (another client asks for less,
//! or it is forced), and the callback then gets the cycle in blocks of at most the stream's size.
//! The reported latency is one quantum each way, reported again (`ConfigChanged`) when it moves.
//! A graph that keeps another rate stops the stream (`RateChanged`); a linked node leaving stops
//! it (`Removed`); the server leaving fails it (`Failed`).
//!
//! The control thread (`thread`) owns PipeWire's objects; `process` (`filter`) runs on PipeWire's
//! data thread with real-time priority from the server (RTKit or the `audio` group's limits).
//!
//! Built against libpipewire-0.3 (the default `pipewire` feature; `libpipewire-0.3-dev` and
//! libclang to build), and linked to it: the binary needs `libpipewire-0.3.so.0` at run time,
//! which every desktop Linux with PipeWire has. Without the feature PipeWire is reached through
//! the JACK shim and ALSA's `pipewire` PCM.
//!
//! # Measured (Ubuntu 26.04, PipeWire 1.6.2, quantum forced to 1024 at 48 kHz by Ubuntu Studio's
//! settings, HDA Intel PCH, 2026-11-15; `tests/pipewire.rs`)
//!
//! | what | figure |
//! |---|---|
//! | a duplex stream fed back into itself through an `Audio/Duplex` null sink | the impulse returns exactly one quantum (1024 frames) later, the latency reported |
//! | a 64-frame block under the 1024 quantum | 16 blocks a cycle, none larger than 64, every frame run (within 10 % of 750 a second over 2 s) |
//! | stop, then start again | no block while stopped; running again |
//! | the linked node destroyed under a running stream | `Removed`, the stream stopped, the device gone from the list |
//! | the card's own stream (`default`, `card:…`) at 1024 | 45–47 cycles a second, no xrun |

mod filter;
mod graph;
mod stream;
mod thread;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use zonus_io_api::{
    AudioBackend, AudioCallback, AudioStream, BackendKind, DeviceEvent, DeviceEventHandler,
    DeviceId, DeviceInfo, IoError, IoResult, StreamConfig,
};

pub use stream::PipeWireStream;

use thread::{Cmd, Shared};

pub(crate) type Events = Arc<Mutex<Option<Arc<DeviceEventHandler>>>>;

pub(crate) fn emit(events: &Events, event: DeviceEvent) {
    let handler = events.lock().unwrap().clone();
    if let Some(h) = handler {
        h(event);
    }
}

/// How long a handle waits for the control thread to answer.
pub(crate) const ANSWER: Duration = Duration::from_secs(5);

/// The control thread's mailbox, for any thread.
pub(crate) type Mailbox = Arc<Mutex<pipewire::channel::Sender<Cmd>>>;

pub(crate) fn ask<T>(mailbox: &Mailbox, cmd: impl FnOnce(mpsc::Sender<T>) -> Cmd) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    mailbox.lock().unwrap().send(cmd(tx)).ok()?;
    rx.recv_timeout(ANSWER).ok()
}

/// The PipeWire backend: there while a PipeWire server answers.
pub struct PipeWireBackend {
    mailbox: Mailbox,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PipeWireBackend {
    /// Connects; [`None`] where no PipeWire server runs.
    pub fn new() -> Option<Self> {
        Self::connect().ok()
    }

    /// [`PipeWireBackend::new`], with why not.
    pub fn connect() -> IoResult<Self> {
        let shared = Arc::new(Shared {
            graph: Mutex::default(),
            events: Arc::default(),
            connected: AtomicBool::new(false),
        });
        let (tx, thread) = thread::spawn(shared.clone())?;
        Ok(Self {
            mailbox: Arc::new(Mutex::new(tx)),
            shared,
            thread: Some(thread),
        })
    }

    /// [`AudioBackend::open`] with the concrete stream.
    pub fn open_stream(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<PipeWireStream> {
        if !self.shared.connected.load(Ordering::Acquire) {
            return Err(IoError::NotFound("PipeWire: the server is gone".into()));
        }
        let (device, config) = (device.clone(), config.clone());
        let opened = ask(&self.mailbox, |reply| Cmd::Open {
            device,
            config,
            callback,
            reply,
        })
        .ok_or_else(|| IoError::Backend("PipeWire: no answer from the control thread".into()))??;
        Ok(PipeWireStream::new(opened, self.mailbox.clone()))
    }
}

impl AudioBackend for PipeWireBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::PipeWire
    }

    fn devices(&self) -> IoResult<Vec<DeviceInfo>> {
        Ok(self.shared.graph.lock().unwrap().device_infos())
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
        *self.shared.events.lock().unwrap() = Some(Arc::new(handler));
    }
}

impl Drop for PipeWireBackend {
    fn drop(&mut self) {
        let _ = self.mailbox.lock().unwrap().send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
