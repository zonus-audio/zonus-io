//! One JACK client per stream: its ports, its process callback, and what it does when the server
//! changes under it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use jack::{
    AsyncClient, AudioIn, AudioOut, Client, ClientOptions, ClientStatus, Control, Frames,
    LatencyType, NotificationHandler, Port, ProcessHandler, ProcessScope,
};
use zonus_io_api::{
    ActiveConfig, AudioCallback, AudioStream, DeviceEvent, DeviceId, IoError, IoResult, Latency,
    ProcessContext, StreamConfig, validate,
};

use super::super::clock::host_ns;
use super::super::watch::{Signal, Watch};
use super::{Events, device_infos, emit, jack_error, physical};

/// The most channels a stream opens on one side; the process callback's slice tables live on the
/// stack. Equal to CoreAudio's bound.
pub(crate) const MAX_CHANNELS: usize = 256;

/// What the control side and the JACK threads share.
struct Shared {
    id: DeviceId,
    config: Mutex<ActiveConfig>,
    /// Set by the xrun notification; the next block reports it.
    xrun: AtomicBool,
    /// The rate moved, the device or the server went away: the stream will not run again.
    dead: AtomicBool,
    events: Events,
}

impl Shared {
    fn kill(&self, event: DeviceEvent) {
        if !self.dead.swap(true, Ordering::AcqRel) {
            emit(&self.events, event);
        }
    }
}

struct Process {
    callback: Box<dyn AudioCallback>,
    ins: Vec<Port<AudioIn>>,
    outs: Vec<Port<AudioOut>>,
    prepared: Frames,
    sample_time: u64,
    shared: Arc<Shared>,
}

impl ProcessHandler for Process {
    fn process(&mut self, _: &Client, ps: &ProcessScope) -> Control {
        #[cfg(feature = "rtsan")]
        rtsan_standalone::realtime_enter();
        let frames = ps.n_frames();
        let (n_in, n_out) = (self.ins.len(), self.outs.len());
        let mut outs: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
        for (slot, port) in outs.iter_mut().zip(self.outs.iter_mut()) {
            *slot = port.as_mut_slice(ps);
        }
        if self.shared.dead.load(Ordering::Acquire) || frames > self.prepared {
            outs[..n_out].iter_mut().for_each(|o| o.fill(0.0));
        } else {
            let ins: [&[f32]; MAX_CHANNELS] =
                std::array::from_fn(|i| self.ins.get(i).map_or(&[][..], |p| p.as_slice(ps)));
            // When this cycle's callback began, on the host clock.
            let host_ns = host_ns();
            let xrun = self.shared.xrun.swap(false, Ordering::Relaxed);
            let mut ctx = ProcessContext::new(
                &ins[..n_in],
                &mut outs[..n_out],
                frames as usize,
                self.sample_time,
                host_ns,
                xrun,
            );
            self.callback.process(&mut ctx);
            self.sample_time += u64::from(frames);
        }
        #[cfg(feature = "rtsan")]
        rtsan_standalone::realtime_exit();
        Control::Continue
    }

    /// On the process thread, but allowed to allocate (JACK's own rule). Called once before the
    /// first `process` with the size the stream was prepared for, and again when the server
    /// changes it.
    fn buffer_size(&mut self, client: &Client, size: Frames) -> Control {
        if size != self.prepared {
            let config = {
                let mut c = self.shared.config.lock().unwrap();
                c.max_frames = size;
                c.latency = latency(
                    client,
                    &self.shared.id,
                    &c.input_channels,
                    &c.output_channels,
                );
                c.clone()
            };
            self.callback.prepare(&config);
            self.prepared = size;
            emit(
                &self.shared.events,
                DeviceEvent::ConfigChanged(self.shared.id.clone()),
            );
        }
        Control::Continue
    }
}

struct Notify {
    shared: Arc<Shared>,
    shutdown: Signal,
}

impl NotificationHandler for Notify {
    fn xrun(&mut self, _: &Client) -> Control {
        self.shared.xrun.store(true, Ordering::Relaxed);
        Control::Continue
    }

    fn sample_rate(&mut self, _: &Client, rate: Frames) -> Control {
        let ours = self.shared.config.lock().unwrap().sample_rate;
        if rate != ours {
            self.shared.kill(DeviceEvent::RateChanged {
                device: self.shared.id.clone(),
                sample_rate: rate,
            });
        }
        Control::Continue
    }

    /// The device is a client of physical ports; when it leaves (a card unplugged under
    /// PipeWire), the stream has lost it.
    fn client_registration(&mut self, _: &Client, name: &str, registered: bool) {
        if !registered && name == self.shared.id.0 {
            self.shared
                .kill(DeviceEvent::Removed(self.shared.id.clone()));
        }
    }

    unsafe fn shutdown(&mut self, _: ClientStatus, _: &str) {
        self.shutdown.fire();
    }
}

/// The driver's latency: the worst capture latency of the physical ports the stream reads, and
/// the worst playback latency of those it writes. Calibration corrects it in the engine.
fn latency(client: &Client, id: &DeviceId, inputs: &[u32], outputs: &[u32]) -> Latency {
    let phys = physical(client);
    let Some((capture, playback)) = phys.devices.get(&id.0) else {
        return Latency::default();
    };
    let worst = |ports: &[String], wanted: &[u32], kind| {
        wanted
            .iter()
            .filter_map(|&c| ports.get(c as usize))
            .filter_map(|p| client.port_by_name(p))
            .map(|p| p.get_latency_range(kind).1)
            .max()
            .unwrap_or(0)
    };
    Latency {
        input_frames: worst(capture, inputs, LatencyType::Capture),
        output_frames: worst(playback, outputs, LatencyType::Playback),
    }
}

enum State {
    Inactive(Client, Notify, Process),
    Active(AsyncClient<Notify, Process>),
    Gone,
}

/// An open JACK stream. Dropping it closes its client.
pub struct JackStream {
    state: State,
    shared: Arc<Shared>,
    /// Device port names, by stream channel: what `start` connects to.
    capture: Vec<String>,
    playback: Vec<String>,
    _watch: Watch,
}

pub(crate) fn open(
    monitor: &Client,
    id: &DeviceId,
    config: &StreamConfig,
    mut callback: Box<dyn AudioCallback>,
    events: Events,
) -> IoResult<JackStream> {
    let info = device_infos(monitor)
        .into_iter()
        .find(|d| &d.id == id)
        .ok_or_else(|| IoError::NotFound(id.0.clone()))?;
    validate(&info, config)?;
    for (side, list) in [
        ("input", &config.input_channels),
        ("output", &config.output_channels),
    ] {
        if list.len() > MAX_CHANNELS {
            return Err(IoError::Unsupported(format!(
                "{}: {} {side} channels; a stream opens at most {MAX_CHANNELS}",
                id.0,
                list.len()
            )));
        }
    }
    let phys = physical(monitor);
    let (dev_capture, dev_playback) = &phys.devices[&id.0];
    let capture: Vec<String> = config
        .input_channels
        .iter()
        .map(|&c| dev_capture[c as usize].clone())
        .collect();
    let playback: Vec<String> = config
        .output_channels
        .iter()
        .map(|&c| dev_playback[c as usize].clone())
        .collect();

    let (client, _) =
        Client::new("Zonus", ClientOptions::NO_START_SERVER).map_err(|e| jack_error("JACK", e))?;
    let register = |e| jack_error("register a port", e);
    let ins = (1..=capture.len())
        .map(|i| {
            client
                .register_port(&format!("in_{i}"), AudioIn::default())
                .map_err(register)
        })
        .collect::<IoResult<Vec<_>>>()?;
    let outs = (1..=playback.len())
        .map(|i| {
            client
                .register_port(&format!("out_{i}"), AudioOut::default())
                .map_err(register)
        })
        .collect::<IoResult<Vec<_>>>()?;
    let active = ActiveConfig {
        device: id.clone(),
        sample_rate: client.sample_rate(),
        max_frames: client.buffer_size(),
        input_channels: config.input_channels.clone(),
        output_channels: config.output_channels.clone(),
        latency: latency(&client, id, &config.input_channels, &config.output_channels),
    };
    callback.prepare(&active);
    let shared = Arc::new(Shared {
        id: id.clone(),
        config: Mutex::new(active.clone()),
        xrun: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        events,
    });
    let gone = shared.clone();
    let watch = Watch::new("zonus-jack-stream-watch", move || {
        gone.kill(DeviceEvent::Removed(gone.id.clone()));
    });
    let notify = Notify {
        shared: shared.clone(),
        shutdown: watch.signal(),
    };
    let process = Process {
        callback,
        ins,
        outs,
        prepared: active.max_frames,
        sample_time: 0,
        shared: shared.clone(),
    };
    Ok(JackStream {
        state: State::Inactive(client, notify, process),
        shared,
        capture,
        playback,
        _watch: watch,
    })
}

impl JackStream {
    /// Our JACK client's name (JACK numbers a second "Zonus").
    pub fn client_name(&self) -> Option<String> {
        match &self.state {
            State::Inactive(c, ..) => Some(c.name().to_string()),
            State::Active(a) => Some(a.as_client().name().to_string()),
            State::Gone => None,
        }
    }
}

impl AudioStream for JackStream {
    fn config(&self) -> ActiveConfig {
        self.shared.config.lock().unwrap().clone()
    }

    fn start(&mut self) -> IoResult<()> {
        if self.shared.dead.load(Ordering::Acquire) {
            return Err(IoError::NotFound(format!(
                "{}: the stream was stopped by the server",
                self.shared.id.0
            )));
        }
        match std::mem::replace(&mut self.state, State::Gone) {
            State::Inactive(client, notify, process) => {
                let active = client
                    .activate_async(notify, process)
                    .map_err(|e| jack_error("activate", e))?;
                let c = active.as_client();
                let me = c.name().to_string();
                let connect = |a: &str, b: &str| {
                    c.connect_ports_by_name(a, b)
                        .map_err(|e| jack_error(&format!("connect {a} to {b}"), e))
                };
                let wired = self
                    .capture
                    .iter()
                    .enumerate()
                    .try_for_each(|(i, p)| connect(p, &format!("{me}:in_{}", i + 1)))
                    .and_then(|()| {
                        self.playback
                            .iter()
                            .enumerate()
                            .try_for_each(|(i, p)| connect(&format!("{me}:out_{}", i + 1), p))
                    });
                self.state = State::Active(active);
                wired
            }
            other => {
                self.state = other;
                Ok(())
            }
        }
    }

    /// Deactivation returns once the process callback has finished for good.
    fn stop(&mut self) {
        let state = std::mem::replace(&mut self.state, State::Gone);
        self.state = match state {
            State::Active(active) => match active.deactivate() {
                Ok((client, notify, process)) => State::Inactive(client, notify, process),
                // The server is gone; there is nothing to run again.
                Err(_) => State::Gone,
            },
            other => other,
        };
    }
}
