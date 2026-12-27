//! The fake audio backend: devices, streams pumped by hand, hot-plug.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use crate::audio::*;
use crate::{IoError, IoResult};

/// What a fake device's inputs carry.
pub enum InputSignal {
    Silence,
    /// `f(input_index, sample_time) -> sample`.
    Generator(Box<dyn FnMut(usize, u64) -> f32 + Send>),
    /// Stream output `from_output` arrives at stream input `to_input` after `delay_frames`.
    Loopback {
        from_output: usize,
        to_input: usize,
        delay_frames: usize,
    },
}

/// A fake device to put in a [`FakeAudioBackend`].
pub struct FakeDevice {
    pub info: DeviceInfo,
    pub latency: Latency,
    pub input: InputSignal,
}

impl FakeDevice {
    /// A duplex interface with `inputs` × `outputs` channels at 44.1/48/96 kHz, 32–2048 frames.
    pub fn interface(id: &str, inputs: usize, outputs: usize) -> Self {
        Self {
            info: DeviceInfo {
                id: DeviceId(id.into()),
                name: id.into(),
                backend: BackendKind::Fake,
                inputs: (0..inputs)
                    .map(|i| ChannelInfo {
                        name: Some(format!("In {}", i + 1)),
                    })
                    .collect(),
                outputs: (0..outputs)
                    .map(|i| ChannelInfo {
                        name: Some(format!("Out {}", i + 1)),
                    })
                    .collect(),
                sample_rates: vec![44_100, 48_000, 96_000],
                buffer_sizes: BufferSizes::Range { min: 32, max: 2048 },
                default_sample_rate: 48_000,
                default_buffer_frames: 256,
                is_default_input: false,
                is_default_output: false,
                supports_duplex: true,
            },
            latency: Latency {
                input_frames: 0,
                output_frames: 0,
            },
            input: InputSignal::Silence,
        }
    }

    pub fn with_latency(mut self, input_frames: u32, output_frames: u32) -> Self {
        self.latency = Latency {
            input_frames,
            output_frames,
        };
        self
    }

    pub fn with_input(mut self, input: InputSignal) -> Self {
        self.input = input;
        self
    }
}

struct StreamCore {
    config: ActiveConfig,
    callback: Box<dyn AudioCallback>,
    running: bool,
    sample_time: u64,
    xrun_pending: bool,
    /// Per stream output channel, every frame produced while running.
    captured: Vec<Vec<f32>>,
    /// Delay line for a loopback input.
    loop_line: VecDeque<f32>,
}

struct DeviceSlot {
    device: FakeDevice,
    present: bool,
    stream: Weak<Mutex<StreamCore>>,
}

#[derive(Default)]
struct Inner {
    slots: Vec<DeviceSlot>,
    handler: Option<Arc<DeviceEventHandler>>,
}

/// A backend with hand-driven fake devices. Cheap to clone; clones share state.
#[derive(Clone, Default)]
pub struct FakeAudioBackend {
    inner: Arc<Mutex<Inner>>,
    realtime: Arc<FakeRealtime>,
}

/// The fake streams' real-time context: it changes nothing about a thread and counts who joined.
#[derive(Default)]
struct FakeRealtime {
    joined: std::sync::atomic::AtomicUsize,
    members: Arc<std::sync::atomic::AtomicUsize>,
}

impl RealtimeContext for FakeRealtime {
    fn join_current_thread(&self) -> Result<RealtimeMembership, String> {
        use std::sync::atomic::Ordering;
        self.joined.fetch_add(1, Ordering::SeqCst);
        self.members.fetch_add(1, Ordering::SeqCst);
        let members = Arc::clone(&self.members);
        Ok(RealtimeMembership::new(move || {
            members.fetch_sub(1, Ordering::SeqCst);
        }))
    }
}

impl FakeAudioBackend {
    pub fn new(devices: Vec<FakeDevice>) -> Self {
        let slots = devices
            .into_iter()
            .map(|device| DeviceSlot {
                device,
                present: true,
                stream: Weak::new(),
            })
            .collect();
        Self {
            inner: Arc::new(Mutex::new(Inner {
                slots,
                handler: None,
            })),
            realtime: Arc::default(),
        }
    }

    /// How many threads joined a stream's real-time context so far, and how many are members now
    /// (joined and not yet left), over every stream of this backend.
    pub fn realtime_threads(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering;
        (
            self.realtime.joined.load(Ordering::SeqCst),
            self.realtime.members.load(Ordering::SeqCst),
        )
    }

    fn core(&self, id: &DeviceId) -> Option<Arc<Mutex<StreamCore>>> {
        let inner = self.inner.lock().unwrap();
        inner
            .slots
            .iter()
            .find(|s| &s.device.info.id == id)
            .and_then(|s| s.stream.upgrade())
    }

    /// Runs `blocks` callbacks of the stream's full block size on the open, started stream of
    /// `device`. Returns how many blocks ran (0 if nothing is open or started).
    pub fn pump(&self, device: &DeviceId, blocks: usize) -> usize {
        let Some(core) = self.core(device) else {
            return 0;
        };
        let mut input_signal = {
            let mut inner = self.inner.lock().unwrap();
            let slot = inner
                .slots
                .iter_mut()
                .find(|s| &s.device.info.id == device)
                .unwrap();
            std::mem::replace(&mut slot.device.input, InputSignal::Silence)
        };
        let mut core = core.lock().unwrap();
        let mut ran = 0;
        if core.running {
            let frames = core.config.max_frames as usize;
            let rate = core.config.sample_rate as u64;
            let n_in = core.config.input_channels.len();
            let n_out = core.config.output_channels.len();
            let mut in_bufs = vec![vec![0.0f32; frames]; n_in];
            let mut out_bufs = vec![vec![0.0f32; frames]; n_out];
            for _ in 0..blocks {
                let t0 = core.sample_time;
                match &mut input_signal {
                    InputSignal::Silence => in_bufs.iter_mut().for_each(|b| b.fill(0.0)),
                    InputSignal::Generator(f) => {
                        for (ch, buf) in in_bufs.iter_mut().enumerate() {
                            for (i, s) in buf.iter_mut().enumerate() {
                                *s = f(ch, t0 + i as u64);
                            }
                        }
                    }
                    InputSignal::Loopback { to_input, .. } => {
                        in_bufs.iter_mut().for_each(|b| b.fill(0.0));
                        if let Some(buf) = in_bufs.get_mut(*to_input) {
                            for s in buf.iter_mut() {
                                *s = core.loop_line.pop_front().unwrap_or(0.0);
                            }
                        }
                    }
                }
                let xrun = std::mem::take(&mut core.xrun_pending);
                {
                    let ins: Vec<&[f32]> = in_bufs.iter().map(|b| b.as_slice()).collect();
                    let mut outs: Vec<&mut [f32]> =
                        out_bufs.iter_mut().map(|b| b.as_mut_slice()).collect();
                    let host_time_ns = t0 * 1_000_000_000 / rate;
                    let mut ctx =
                        ProcessContext::new(&ins, &mut outs, frames, t0, host_time_ns, xrun);
                    core.callback.process(&mut ctx);
                }
                if let InputSignal::Loopback { from_output, .. } = &input_signal
                    && let Some(buf) = out_bufs.get(*from_output)
                {
                    core.loop_line.extend(buf.iter().copied());
                }
                for (ch, buf) in out_bufs.iter().enumerate() {
                    core.captured[ch].extend_from_slice(buf);
                }
                core.sample_time += frames as u64;
                ran += 1;
            }
        }
        drop(core);
        let mut inner = self.inner.lock().unwrap();
        let slot = inner
            .slots
            .iter_mut()
            .find(|s| &s.device.info.id == device)
            .unwrap();
        slot.device.input = input_signal;
        ran
    }

    /// Everything the stream's output channel `channel` produced so far, and clears it.
    pub fn take_output(&self, device: &DeviceId, channel: usize) -> Vec<f32> {
        self.core(device)
            .map(|c| std::mem::take(&mut c.lock().unwrap().captured[channel]))
            .unwrap_or_default()
    }

    /// The next pumped block reports an xrun.
    pub fn inject_xrun(&self, device: &DeviceId) {
        if let Some(c) = self.core(device) {
            c.lock().unwrap().xrun_pending = true;
        }
    }

    /// The device's buffer size and latency change under a running stream, as a JACK server's do:
    /// the callback is prepared again at the new size, the stream keeps running and its clock, and
    /// `ConfigChanged` is delivered.
    pub fn reconfigure(&self, device: &DeviceId, buffer_frames: u32, latency: Latency) {
        let handler = {
            let mut inner = self.inner.lock().unwrap();
            let Some(slot) = inner.slots.iter_mut().find(|s| &s.device.info.id == device) else {
                return;
            };
            slot.device.latency = latency;
            if let Some(c) = slot.stream.upgrade() {
                let mut core = c.lock().unwrap();
                core.config.max_frames = buffer_frames;
                core.config.latency = latency;
                let StreamCore {
                    config, callback, ..
                } = &mut *core;
                callback.prepare(config);
            }
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(DeviceEvent::ConfigChanged(device.clone()));
        }
    }

    /// Another client moves the device to `sample_rate`: its stream stops, the device enumerates at
    /// the new rate, and `RateChanged` is delivered.
    pub fn change_rate(&self, device: &DeviceId, sample_rate: u32) {
        let handler = {
            let mut inner = self.inner.lock().unwrap();
            let Some(slot) = inner.slots.iter_mut().find(|s| &s.device.info.id == device) else {
                return;
            };
            slot.device.info.default_sample_rate = sample_rate;
            if let Some(c) = slot.stream.upgrade() {
                c.lock().unwrap().running = false;
            }
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(DeviceEvent::RateChanged {
                device: device.clone(),
                sample_rate,
            });
        }
    }

    /// Unplugs a device: its stream stops, and `Removed` then `ListChanged` are delivered.
    pub fn unplug(&self, device: &DeviceId) {
        let handler = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(slot) = inner.slots.iter_mut().find(|s| &s.device.info.id == device) {
                slot.present = false;
                if let Some(c) = slot.stream.upgrade() {
                    c.lock().unwrap().running = false;
                }
            }
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(DeviceEvent::Removed(device.clone()));
            h(DeviceEvent::ListChanged);
        }
    }

    /// Plugs a device back in (or a new one) and delivers `ListChanged`.
    pub fn plug(&self, device: FakeDevice) {
        let handler = {
            let mut inner = self.inner.lock().unwrap();
            let id = device.info.id.clone();
            match inner.slots.iter_mut().find(|s| s.device.info.id == id) {
                Some(slot) => {
                    slot.present = true;
                    slot.device = device;
                }
                None => inner.slots.push(DeviceSlot {
                    device,
                    present: true,
                    stream: Weak::new(),
                }),
            }
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(DeviceEvent::ListChanged);
        }
    }
}

struct FakeStream {
    core: Arc<Mutex<StreamCore>>,
    realtime: Arc<FakeRealtime>,
}

impl AudioStream for FakeStream {
    fn config(&self) -> ActiveConfig {
        self.core.lock().unwrap().config.clone()
    }

    fn start(&mut self) -> IoResult<()> {
        self.core.lock().unwrap().running = true;
        Ok(())
    }

    fn stop(&mut self) {
        self.core.lock().unwrap().running = false;
    }

    fn realtime_context(&self) -> Option<Arc<dyn RealtimeContext>> {
        Some(Arc::clone(&self.realtime) as Arc<dyn RealtimeContext>)
    }
}

impl AudioBackend for FakeAudioBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Fake
    }

    fn devices(&self) -> IoResult<Vec<DeviceInfo>> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .slots
            .iter()
            .filter(|s| s.present)
            .map(|s| s.device.info.clone())
            .collect())
    }

    fn open(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        mut callback: Box<dyn AudioCallback>,
    ) -> IoResult<Box<dyn AudioStream>> {
        let mut inner = self.inner.lock().unwrap();
        let slot = inner
            .slots
            .iter_mut()
            .find(|s| &s.device.info.id == device && s.present)
            .ok_or_else(|| IoError::NotFound(device.0.clone()))?;
        validate(&slot.device.info, config)?;
        if slot.stream.upgrade().is_some() {
            return Err(IoError::Busy(format!(
                "{} already has an open stream",
                device.0
            )));
        }
        let active = ActiveConfig {
            device: device.clone(),
            sample_rate: config.sample_rate,
            max_frames: config.buffer_frames,
            input_channels: config.input_channels.clone(),
            output_channels: config.output_channels.clone(),
            latency: slot.device.latency,
        };
        callback.prepare(&active);
        let delay = match slot.device.input {
            InputSignal::Loopback { delay_frames, .. } => delay_frames,
            _ => 0,
        };
        let core = Arc::new(Mutex::new(StreamCore {
            config: active,
            callback,
            running: false,
            sample_time: 0,
            xrun_pending: false,
            captured: vec![Vec::new(); config.output_channels.len()],
            loop_line: std::iter::repeat_n(0.0, delay).collect(),
        }));
        slot.stream = Arc::downgrade(&core);
        Ok(Box::new(FakeStream {
            core,
            realtime: Arc::clone(&self.realtime),
        }))
    }

    fn set_event_handler(&self, handler: DeviceEventHandler) {
        self.inner.lock().unwrap().handler = Some(Arc::new(handler));
    }
}
