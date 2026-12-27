//! One ASIO stream: the driver loaded on a thread of its own, its buffers, and the callbacks the
//! driver calls.
//!
//! Several streams can be open, each on a device of its own, and each has a slot whose callbacks
//! find its real-time state ([`super::engine`]). That state is touched by the driver's thread while
//! the stream runs and by the stream's own thread only while it is stopped (`running` false and no
//! callback inside, `busy` false): no lock in the callback.
//!
//! The stream's thread is a single-threaded apartment with a message-only window, as drivers
//! expect; it pumps messages between commands. Driver messages (`asioMessage`,
//! `sampleRateDidChange`) may come on any thread, so they only set flags the stream's thread acts
//! on: a reset request rebuilds the buffers (a buffer size changed in the driver's panel) and
//! reports `ConfigChanged`, a latency change re-reads the latencies and reports `ConfigChanged`, a
//! rate another program set reports `RateChanged` and ends the stream.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::GUID;
use zonus_io_api::{
    ActiveConfig, AudioCallback, AudioStream, DeviceEvent, DeviceInfo, IoError, IoResult, Latency,
    RealtimeContext, StreamConfig, validate,
};

use super::super::realtime::ProAudio;
use super::super::stream::MAX_CHANNELS;
use super::super::{Events, emit};
use super::convert::Sample;
use super::driver::{self, Apartment, Driver, Window, buffer_sizes, pump, sample_of};
use super::engine::{Engine, LATENCY, Port, RATE, RESET, Rt, Slot};
use super::sys::*;

/// How often the stream's thread looks at its commands, flags and window messages.
const POLL: Duration = Duration::from_millis(5);

/// What the stream handle and its thread share.
struct Shared {
    config: Mutex<ActiveConfig>,
}

enum Command {
    Start,
    Stop,
    Quit,
}

enum Reply {
    Started(IoResult<()>),
    Stopped,
}

/// Loads the driver on the stream's own thread; it answers once the callback is prepared.
pub(crate) fn open(
    info: &DeviceInfo,
    config: &StreamConfig,
    callback: Box<dyn AudioCallback>,
    events: Events,
) -> IoResult<AsioStream> {
    validate(info, config)?;
    let (n_in, n_out) = (config.input_channels.len(), config.output_channels.len());
    if n_in > MAX_CHANNELS || n_out > MAX_CHANNELS {
        return Err(IoError::Unsupported(format!(
            "{}: more than {MAX_CHANNELS} channels",
            info.name
        )));
    }
    if n_in + n_out == 0 {
        return Err(IoError::Unsupported(format!("{}: no channel", info.name)));
    }
    let clsid = driver::parse_clsid(&info.id.0)?;
    let claimed = Slot::claim(info)?;
    let (opened_tx, opened_rx) = sync_channel::<IoResult<ActiveConfig>>(1);
    let (command_tx, command_rx) = sync_channel::<Command>(1);
    let (reply_tx, reply_rx) = sync_channel::<Reply>(1);
    let shared_slot: Arc<Mutex<Option<Arc<Shared>>>> = Arc::default();
    let slot = shared_slot.clone();
    let (info, config) = (info.clone(), config.clone());
    let thread = std::thread::Builder::new()
        .name("zonus-asio".into())
        .spawn(move || {
            let ctx = Thread {
                claimed,
                clsid,
                info,
                config,
                events,
                commands: command_rx,
                replies: reply_tx,
            };
            ctx.run(callback, opened_tx, slot);
        })
        .map_err(|e| IoError::Backend(format!("the ASIO thread: {e}")))?;
    match opened_rx.recv() {
        Ok(Ok(_)) => {
            let shared = shared_slot
                .lock()
                .unwrap()
                .take()
                .expect("set before the answer");
            Ok(AsioStream {
                shared,
                commands: command_tx,
                replies: reply_rx,
                thread: Some(thread),
            })
        }
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(IoError::Backend(
                "the ASIO thread ended while opening".into(),
            ))
        }
    }
}

/// The stream's thread and what it was started with.
struct Thread {
    /// Dropped with the rest of this once the driver is unloaded.
    claimed: Slot,
    clsid: GUID,
    info: DeviceInfo,
    config: StreamConfig,
    events: Events,
    commands: Receiver<Command>,
    replies: SyncSender<Reply>,
}

impl Thread {
    fn run(
        self,
        callback: Box<dyn AudioCallback>,
        opened: SyncSender<IoResult<ActiveConfig>>,
        slot: Arc<Mutex<Option<Arc<Shared>>>>,
    ) {
        let _apartment = Apartment::enter();
        let window = Window::new();
        let driver = match Driver::load(&self.clsid, &window) {
            Ok(d) => d,
            Err(e) => {
                let _ = opened.send(Err(e));
                return;
            }
        };
        let engine = Box::new(Engine {
            callbacks: UnsafeCell::new(self.claimed.callbacks()),
            rt: UnsafeCell::new(Rt {
                callback,
                ins: Vec::new(),
                outs: Vec::new(),
                in_bufs: Vec::new(),
                out_bufs: Vec::new(),
                frames: 0,
                sample_time: 0,
                driver: driver.raw(),
                output_ready: false,
            }),
            running: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            xrun: AtomicBool::new(false),
            flags: AtomicU32::new(0),
            rate: AtomicU64::new(0),
        });
        self.claimed.set(&engine);
        match self.build(&driver, &engine, self.config.buffer_frames) {
            Ok(active) => {
                *slot.lock().unwrap() = Some(Arc::new(Shared {
                    config: Mutex::new(active.clone()),
                }));
                let shared = slot.lock().unwrap().clone().expect("just set");
                let _ = opened.send(Ok(active));
                self.serve(&driver, &engine, &shared);
            }
            Err(e) => {
                let _ = opened.send(Err(e));
            }
        }
        driver.dispose_buffers();
        self.claimed.clear();
        drop(engine);
        drop(driver);
        pump();
    }

    /// The rate, the buffers at `frames` (or the driver's preferred size when it no longer takes
    /// that), the latencies, and the callback prepared. The stream is stopped.
    fn build(&self, driver: &Driver, engine: &Engine, frames: u32) -> IoResult<ActiveConfig> {
        let rate = self.config.sample_rate;
        if driver.rate()?.round() as u32 != rate {
            driver.set_rate(rate)?;
        }
        let (min, max, preferred, granularity) = driver.buffer_size()?;
        let frames = if buffer_sizes(min, max, preferred, granularity).contains(frames) {
            frames
        } else {
            preferred.max(1) as u32
        };
        let ins = self.samples(driver, &self.config.input_channels, true)?;
        let outs = self.samples(driver, &self.config.output_channels, false)?;
        let mut infos: Vec<ASIOBufferInfo> =
            (self.config.input_channels.iter().map(|&c| (c, true)))
                .chain(self.config.output_channels.iter().map(|&c| (c, false)))
                .map(|(c, input)| ASIOBufferInfo {
                    isInput: input as ASIOBool,
                    channelNum: c as ASIOInt32,
                    buffers: [std::ptr::null_mut(); 2],
                })
                .collect();
        // SAFETY: the engine's callbacks stay put until `dispose_buffers`, which comes first in
        // every path that frees the engine.
        unsafe { driver.create_buffers(&mut infos, frames, engine.callbacks.get())? };
        let port = |(sample, info): (Sample, &ASIOBufferInfo)| Port {
            sample,
            buffers: info.buffers,
        };
        let (in_infos, out_infos) = infos.split_at(ins.len());
        // SAFETY: stopped, so no callback is inside `rt`.
        let rt = unsafe { &mut *engine.rt.get() };
        rt.ins = ins.into_iter().zip(in_infos).map(port).collect();
        rt.outs = outs.into_iter().zip(out_infos).map(port).collect();
        rt.in_bufs = vec![vec![0.0; frames as usize]; rt.ins.len()];
        rt.out_bufs = vec![vec![0.0; frames as usize]; rt.outs.len()];
        rt.frames = frames as usize;
        // The SDK asks for outputReady to be probed once the buffers exist.
        rt.output_ready = driver.output_ready();
        let (input_frames, output_frames) = driver.latencies().unwrap_or((frames, frames));
        let active = ActiveConfig {
            device: self.info.id.clone(),
            sample_rate: rate,
            max_frames: frames,
            input_channels: self.config.input_channels.clone(),
            output_channels: self.config.output_channels.clone(),
            latency: Latency {
                input_frames,
                output_frames,
            },
        };
        rt.callback.prepare(&active);
        Ok(active)
    }

    fn samples(&self, driver: &Driver, channels: &[u32], input: bool) -> IoResult<Vec<Sample>> {
        channels
            .iter()
            .map(|&c| sample_of(driver, c, input))
            .collect()
    }

    /// Commands, window messages and the driver's flags, until the handle goes.
    fn serve(&self, driver: &Driver, engine: &Engine, shared: &Shared) {
        let mut running = false;
        let mut ended: Option<String> = None;
        loop {
            pump();
            match self.commands.recv_timeout(POLL) {
                Ok(Command::Start) => {
                    let r = match (&ended, running) {
                        (Some(why), _) => Err(IoError::Backend(why.clone())),
                        (None, true) => Ok(()),
                        (None, false) => start(driver, engine),
                    };
                    running = r.is_ok();
                    let _ = self.replies.send(Reply::Started(r));
                }
                Ok(Command::Stop) => {
                    if running {
                        halt(driver, engine);
                        running = false;
                    }
                    let _ = self.replies.send(Reply::Stopped);
                }
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if ended.is_some() {
                engine.flags.store(0, Ordering::Relaxed);
                continue;
            }
            let flags = engine.flags.swap(0, Ordering::AcqRel);
            let id = &self.info.id;
            if flags & RATE != 0 {
                let rate = f64::from_bits(engine.rate.load(Ordering::Relaxed)).round() as u32;
                // 0 is a clock lost for a moment (external sync); the driver resets if it stays.
                if rate != 0 && rate != self.config.sample_rate {
                    if running {
                        halt(driver, engine);
                        running = false;
                    }
                    ended = Some(format!("{}: the rate changed to {rate}", self.info.name));
                    emit(
                        &self.events,
                        DeviceEvent::RateChanged {
                            device: id.clone(),
                            sample_rate: rate,
                        },
                    );
                    continue;
                }
            }
            if flags & RESET != 0 {
                let was_running = running;
                if running {
                    halt(driver, engine);
                    running = false;
                }
                driver.dispose_buffers();
                let frames = shared.config.lock().unwrap().max_frames;
                let rebuilt = self.build(driver, engine, frames).and_then(|active| {
                    *shared.config.lock().unwrap() = active;
                    if was_running {
                        start(driver, engine)?;
                        running = true;
                    }
                    Ok(())
                });
                match rebuilt {
                    Ok(()) => emit(&self.events, DeviceEvent::ConfigChanged(id.clone())),
                    Err(e) => {
                        let message = format!("{}: reset: {e}", self.info.name);
                        ended = Some(message.clone());
                        emit(
                            &self.events,
                            DeviceEvent::Failed {
                                device: id.clone(),
                                message,
                            },
                        );
                    }
                }
            } else if flags & LATENCY != 0
                && let Ok((input_frames, output_frames)) = driver.latencies()
            {
                shared.config.lock().unwrap().latency = Latency {
                    input_frames,
                    output_frames,
                };
                emit(&self.events, DeviceEvent::ConfigChanged(id.clone()));
            }
        }
        if running {
            halt(driver, engine);
        }
    }
}

fn start(driver: &Driver, engine: &Engine) -> IoResult<()> {
    engine.running.store(true, Ordering::SeqCst);
    let r = driver.start();
    if r.is_err() {
        engine.running.store(false, Ordering::SeqCst);
    }
    r
}

/// Stops the driver and returns once no callback is inside the engine.
fn halt(driver: &Driver, engine: &Engine) {
    engine.running.store(false, Ordering::SeqCst);
    driver.stop();
    while engine.busy.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
}

/// An open ASIO stream; dropping it stops it and unloads the driver.
pub struct AsioStream {
    shared: Arc<Shared>,
    commands: SyncSender<Command>,
    replies: Receiver<Reply>,
    thread: Option<JoinHandle<()>>,
}

impl AudioStream for AsioStream {
    fn config(&self) -> ActiveConfig {
        self.shared.config.lock().unwrap().clone()
    }

    fn start(&mut self) -> IoResult<()> {
        let gone = || IoError::Backend("the ASIO thread has ended".into());
        self.commands.send(Command::Start).map_err(|_| gone())?;
        match self.replies.recv() {
            Ok(Reply::Started(r)) => r,
            _ => Err(gone()),
        }
    }

    fn stop(&mut self) {
        if self.commands.send(Command::Stop).is_ok() {
            let _ = self.replies.recv();
        }
    }

    /// MMCSS "Pro Audio", as WASAPI's: drivers run their own callback thread, and most put it in
    /// that class themselves.
    fn realtime_context(&self) -> Option<Arc<dyn RealtimeContext>> {
        Some(Arc::new(ProAudio))
    }
}

impl Drop for AsioStream {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
