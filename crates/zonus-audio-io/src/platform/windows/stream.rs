//! One WASAPI stream: an endpoint's client opened shared or exclusive, event-driven, and the
//! thread that owns it.
//!
//! WASAPI's interfaces are not agile, so everything COM lives on the stream's own thread, from
//! `open` to the drop: the thread opens the client, prepares the callback and answers `open`, then
//! runs while started. A cycle waits for the endpoint's event, then
//!
//! - playback: asks how much room the endpoint has (shared) or takes its whole buffer
//!   (exclusive), runs the callback in blocks of at most `max_frames` over it and writes it;
//! - capture: takes every packet waiting (shared) or the buffer (exclusive) and runs the callback
//!   over it in the same blocks.
//!
//! Playback starts primed with a buffer of silence, which is its output latency. A discontinuity
//! the endpoint reports, or a cycle that found the playback buffer empty, is an xrun. The thread
//! runs in MMCSS "Pro Audio". A device that goes away gives `Removed`; a shared device whose rate
//! the user changed gives `RateChanged`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use wasapi::{
    AudioCaptureClient, AudioClient, AudioRenderClient, DeviceEnumerator, Direction, Handle,
    StreamMode, WasapiError,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_E_UNSUPPORTED_FORMAT,
};
use zonus_io_api::{
    ActiveConfig, AudioCallback, AudioStream, DeviceEvent, DeviceId, DeviceInfo, IoError, IoResult,
    Latency, ProcessContext, RealtimeContext, StreamConfig, validate,
};

use super::enumerate::{self, Mode, frames_to_hns, hns_to_frames};
use super::format::{self, SampleFormat};
use super::realtime::{ProAudio, host_ns, join_pro_audio};
use super::{Events, emit};

/// The most channels a stream opens; the block's slice tables live on the stack. Equal to the other
/// backends' bound.
pub(crate) const MAX_CHANNELS: usize = 256;
/// How long a cycle waits for the endpoint, in ms, before it looks whether it was stopped.
const WAIT_MS: u32 = 100;
/// Waits in a row without an event before a started stream is given up (2 s).
const MAX_SILENT_WAITS: u32 = 20;

pub(crate) fn backend_error(what: &str, e: WasapiError) -> IoError {
    if let WasapiError::Windows(w) = &e {
        let code = w.code();
        if code == AUDCLNT_E_DEVICE_IN_USE || code == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
            return IoError::Busy(format!("{what}: {e}"));
        }
        if code == AUDCLNT_E_UNSUPPORTED_FORMAT {
            return IoError::Unsupported(format!("{what}: {e}"));
        }
        if code == AUDCLNT_E_DEVICE_INVALIDATED {
            return IoError::NotFound(format!("{what}: {e}"));
        }
    }
    IoError::Backend(format!("{what}: {e}"))
}

fn invalidated(e: &WasapiError) -> bool {
    matches!(e, WasapiError::Windows(w) if w.code() == AUDCLNT_E_DEVICE_INVALIDATED)
}

/// The endpoint's side of the stream.
enum Side {
    Render(AudioRenderClient),
    Capture(AudioCaptureClient),
}

/// Everything COM, and the buffers; it never leaves the stream's thread.
struct Io {
    client: AudioClient,
    side: Side,
    event: Handle,
    exclusive: bool,
    format: SampleFormat,
    /// Channels in an endpoint frame.
    width: usize,
    /// The endpoint's buffer, in frames.
    buffer_frames: usize,
    /// The largest block the callback sees.
    block: usize,
    channels: Vec<u32>,
    /// One block per stream channel.
    bufs: Vec<Vec<f32>>,
    /// The endpoint's buffer, interleaved.
    bytes: Vec<u8>,
    callback: Box<dyn AudioCallback>,
    sample_time: u64,
}

/// What the control side and the thread share.
struct Shared {
    id: DeviceId,
    endpoint: String,
    rate: u32,
    config: Mutex<ActiveConfig>,
    running: AtomicBool,
    events: Events,
}

enum Command {
    Start,
    Quit,
}

enum Reply {
    Started(IoResult<()>),
    Stopped,
}

/// Opens the client on the stream's own thread; it answers once the callback is prepared.
pub(crate) fn open(
    info: &DeviceInfo,
    config: &StreamConfig,
    callback: Box<dyn AudioCallback>,
    events: Events,
) -> IoResult<WasapiStream> {
    validate(info, config)?;
    if config.input_channels.len() > MAX_CHANNELS || config.output_channels.len() > MAX_CHANNELS {
        return Err(IoError::Unsupported(format!(
            "{}: more than {MAX_CHANNELS} channels",
            info.name
        )));
    }
    let (endpoint, mode) = enumerate::parse(&info.id);
    let endpoint = endpoint.to_string();
    let (opened_tx, opened_rx) = sync_channel::<IoResult<ActiveConfig>>(1);
    let (command_tx, command_rx) = sync_channel::<Command>(1);
    let (reply_tx, reply_rx) = sync_channel::<Reply>(1);
    let (info, config) = (info.clone(), config.clone());
    let events_thread = events.clone();
    let shared_slot: Arc<Mutex<Option<Arc<Shared>>>> = Arc::default();
    let slot = shared_slot.clone();
    let thread = std::thread::Builder::new()
        .name("zonus-wasapi".into())
        .spawn(move || {
            let _ = wasapi::initialize_mta();
            let io = match setup(&endpoint, mode, &info, &config, callback) {
                Ok(io) => io,
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                    return;
                }
            };
            let (io, active) = io;
            let shared = Arc::new(Shared {
                id: info.id.clone(),
                endpoint,
                rate: config.sample_rate,
                config: Mutex::new(active.clone()),
                running: AtomicBool::new(false),
                events: events_thread,
            });
            *slot.lock().unwrap() = Some(shared.clone());
            let _ = opened_tx.send(Ok(active));
            serve(io, &shared, &command_rx, &reply_tx);
        })
        .map_err(|e| IoError::Backend(format!("the WASAPI thread: {e}")))?;
    let opened = opened_rx
        .recv()
        .unwrap_or_else(|_| Err(IoError::Backend("the WASAPI thread ended".into())));
    if let Err(e) = opened {
        let _ = thread.join();
        return Err(e);
    }
    let shared = shared_slot
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| IoError::Backend("the WASAPI thread ended".into()))?;
    Ok(WasapiStream {
        shared,
        commands: command_tx,
        replies: reply_rx,
        started: false,
        thread: Some(thread),
    })
}

/// The client initialised, the callback prepared.
fn setup(
    endpoint: &str,
    mode: Mode,
    info: &DeviceInfo,
    config: &StreamConfig,
    mut callback: Box<dyn AudioCallback>,
) -> IoResult<(Io, ActiveConfig)> {
    let name = info.name.as_str();
    let enumerator = DeviceEnumerator::new().map_err(|e| backend_error(name, e))?;
    let device = enumerator
        .get_device(endpoint)
        .map_err(|e| IoError::NotFound(format!("{name}: {e}")))?;
    let direction = device.get_direction();
    let rate = config.sample_rate;
    let mut client = device
        .get_iaudioclient()
        .map_err(|e| backend_error(name, e))?;
    let (format, width, block) = match mode {
        Mode::Shared => {
            let mix = client.get_mixformat().map_err(|e| backend_error(name, e))?;
            let width = mix.get_nchannels() as usize;
            let wave = SampleFormat::F32.wave(rate, width, Some(mix.get_dwchannelmask()));
            let (default_period, _) = client
                .get_device_period()
                .map_err(|e| backend_error(name, e))?;
            // A period and a half stays queued after a cycle that leaves up to a block of room
            // (`whole_blocks`): the engine takes a period at a time, and the thread may be late.
            let block = frames_to_hns(config.buffer_frames, rate);
            let wanted = (block * 2).max(block + default_period + default_period / 2);
            let stream_mode = StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: wanted.max(default_period),
            };
            client
                .initialize_client(&wave, &direction, &stream_mode)
                .map_err(|e| backend_error(name, e))?;
            (SampleFormat::F32, width, config.buffer_frames as usize)
        }
        Mode::Exclusive => {
            let width = info.inputs.len().max(info.outputs.len());
            let mask = device
                .get_device_format()
                .map(|f| f.get_dwchannelmask())
                .unwrap_or(0);
            let (format, wave) = enumerate::exclusive_format(&client, rate, width, mask)
                .ok_or_else(|| {
                    IoError::Unsupported(format!("{name}: no format opens at {rate} Hz"))
                })?;
            // Intel HDA hardware wants buffers in multiples of 128 bytes; the period is aligned so.
            let period = client
                .calculate_aligned_period_near(
                    frames_to_hns(config.buffer_frames, rate),
                    Some(128),
                    &wave,
                )
                .map_err(|e| backend_error(name, e))?;
            match client.initialize_client(
                &wave,
                &direction,
                &StreamMode::EventsExclusive { period_hns: period },
            ) {
                Ok(()) => {}
                Err(WasapiError::Windows(w)) if w.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                    // The size the driver wants, on a client of its own (one never initialises
                    // twice).
                    let frames = client
                        .get_buffer_size()
                        .map_err(|e| backend_error(name, e))?;
                    client = device
                        .get_iaudioclient()
                        .map_err(|e| backend_error(name, e))?;
                    client
                        .initialize_client(
                            &wave,
                            &direction,
                            &StreamMode::EventsExclusive {
                                period_hns: frames_to_hns(frames, rate),
                            },
                        )
                        .map_err(|e| backend_error(name, e))?;
                }
                Err(e) => return Err(backend_error(name, e)),
            }
            let frames = client
                .get_buffer_size()
                .map_err(|e| backend_error(name, e))?;
            (format, width, frames as usize)
        }
    };
    let event = client
        .set_get_eventhandle()
        .map_err(|e| backend_error(name, e))?;
    let buffer_frames = client
        .get_buffer_size()
        .map_err(|e| backend_error(name, e))? as usize;
    let (side, channels, latency) = match direction {
        Direction::Render => (
            Side::Render(
                client
                    .get_audiorenderclient()
                    .map_err(|e| backend_error(name, e))?,
            ),
            config.output_channels.clone(),
            Latency {
                input_frames: 0,
                output_frames: buffer_frames as u32,
            },
        ),
        Direction::Capture => {
            let (period, _) = client
                .get_device_period()
                .map_err(|e| backend_error(name, e))?;
            let input = if mode == Mode::Exclusive {
                buffer_frames as u32
            } else {
                hns_to_frames(period, rate)
            };
            (
                Side::Capture(
                    client
                        .get_audiocaptureclient()
                        .map_err(|e| backend_error(name, e))?,
                ),
                config.input_channels.clone(),
                Latency {
                    input_frames: input,
                    output_frames: 0,
                },
            )
        }
    };
    let active = ActiveConfig {
        device: info.id.clone(),
        sample_rate: rate,
        max_frames: block as u32,
        input_channels: config.input_channels.clone(),
        output_channels: config.output_channels.clone(),
        latency,
    };
    callback.prepare(&active);
    let bufs = vec![vec![0.0; block.max(buffer_frames)]; channels.len()];
    let bytes = vec![0; buffer_frames * width * format.bytes()];
    let io = Io {
        client,
        side,
        event,
        exclusive: mode == Mode::Exclusive,
        format,
        width,
        buffer_frames,
        block,
        channels,
        bufs,
        bytes,
        callback,
        sample_time: 0,
    };
    Ok((io, active))
}

/// The thread's life after `open`: started and stopped on command until told to quit.
fn serve(mut io: Io, shared: &Shared, commands: &Receiver<Command>, replies: &SyncSender<Reply>) {
    while let Ok(Command::Start) = commands.recv() {
        let started = begin(&mut io);
        let ok = started.is_ok();
        let _ = replies.send(Reply::Started(started));
        if ok {
            run(&mut io, shared);
            let _ = io.client.stop_stream();
            let _ = io.client.reset_stream();
        }
        let _ = replies.send(Reply::Stopped);
    }
}

/// Playback primed with a buffer of silence, then the endpoint started.
fn begin(io: &mut Io) -> IoResult<()> {
    if let Side::Render(render) = &io.side {
        let frames = if io.exclusive {
            io.buffer_frames
        } else {
            io.client
                .get_available_space_in_frames()
                .map_err(|e| backend_error("priming", e))? as usize
        };
        let n = frames * io.width * io.format.bytes();
        io.bytes[..n].fill(0);
        render
            .write_to_device(frames, &io.bytes[..n], None)
            .map_err(|e| backend_error("priming", e))?;
    }
    io.client
        .start_stream()
        .map_err(|e| backend_error("starting", e))
}

/// The callback over `frames` frames of `io.bufs`, from frame 0.
fn process(io: &mut Io, frames: usize, xrun: bool) {
    #[cfg(feature = "rtsan")]
    rtsan_standalone::realtime_enter();
    let n = io.bufs.len();
    let empty: [&[f32]; 0] = [];
    let mut outs: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
    let host = host_ns();
    match io.side {
        Side::Render(_) => {
            for (slot, c) in outs.iter_mut().zip(io.bufs.iter_mut()) {
                *slot = &mut c[..frames];
            }
            let mut ctx =
                ProcessContext::new(&empty, &mut outs[..n], frames, io.sample_time, host, xrun);
            io.callback.process(&mut ctx);
        }
        Side::Capture(_) => {
            let ins: [&[f32]; MAX_CHANNELS] =
                std::array::from_fn(|i| io.bufs.get(i).map_or(&[][..], |c| &c[..frames]));
            let mut ctx = ProcessContext::new(
                &ins[..n],
                &mut outs[..0],
                frames,
                io.sample_time,
                host,
                xrun,
            );
            io.callback.process(&mut ctx);
        }
    }
    #[cfg(feature = "rtsan")]
    rtsan_standalone::realtime_exit();
    io.sample_time += frames as u64;
}

/// How much of `room` a shared cycle fills: whole blocks only, the rest left for the next one.
/// Windows' period (480 frames) is no multiple of most block sizes, and a callback that got the
/// remainder as a short block every 10 ms had what it rendered ahead for the full size thrown away
/// each time: Zonus's tracks with effects fell silent for blocks at 128 and 256 frames.
fn whole_blocks(room: usize, block: usize, buffer: usize) -> usize {
    // An endpoint buffer smaller than a block could never take one.
    if block == 0 || block > buffer {
        return room;
    }
    room - room % block
}

/// One playback cycle: the room the endpoint has, filled block by block.
fn render_cycle(io: &mut Io) -> Result<(), WasapiError> {
    let room = if io.exclusive {
        io.buffer_frames
    } else {
        io.client.get_available_space_in_frames()? as usize
    };
    // Shared: a buffer found empty played silence.
    let mut xrun = !io.exclusive && room == io.buffer_frames;
    let room = if io.exclusive {
        room
    } else {
        whole_blocks(room, io.block, io.buffer_frames)
    };
    if room == 0 {
        return Ok(());
    }
    let frame_bytes = io.width * io.format.bytes();
    let mut done = 0;
    while done < room {
        let n = io.block.min(room - done);
        process(io, n, std::mem::take(&mut xrun));
        format::interleave(
            io.format,
            &io.bufs,
            0,
            &io.channels,
            io.width,
            n,
            &mut io.bytes[done * frame_bytes..],
        );
        done += n;
    }
    if let Side::Render(render) = &io.side {
        render.write_to_device(room, &io.bytes[..room * frame_bytes], None)?;
    }
    Ok(())
}

/// One capture cycle: every packet waiting, block by block.
fn capture_cycle(io: &mut Io) -> Result<(), WasapiError> {
    loop {
        let Side::Capture(capture) = &io.side else {
            return Ok(());
        };
        if !io.exclusive && capture.get_next_packet_size()? == Some(0) {
            return Ok(());
        }
        let (frames, info) = capture.read_from_device(&mut io.bytes)?;
        let frames = frames as usize;
        if frames == 0 {
            return Ok(());
        }
        let frame_bytes = io.width * io.format.bytes();
        if info.flags.silent {
            io.bytes[..frames * frame_bytes].fill(0);
        }
        let mut xrun = info.flags.data_discontinuity;
        let mut done = 0;
        while done < frames {
            let n = io.block.min(frames - done);
            format::deinterleave(
                io.format,
                &io.bytes[done * frame_bytes..],
                io.width,
                n,
                &io.channels,
                &mut io.bufs,
                0,
            );
            process(io, n, std::mem::take(&mut xrun));
            done += n;
        }
        if io.exclusive {
            return Ok(());
        }
    }
}

fn run(io: &mut Io, shared: &Shared) {
    let _mmcss = join_pro_audio().ok();
    let mut silent_waits = 0;
    while shared.running.load(Ordering::Acquire) {
        if io.event.wait_for_event(WAIT_MS).is_err() {
            silent_waits += 1;
            if silent_waits >= MAX_SILENT_WAITS {
                fail(shared, "the device stopped answering".into());
                return;
            }
            continue;
        }
        silent_waits = 0;
        let cycle = match io.side {
            Side::Render(_) => render_cycle(io),
            Side::Capture(_) => capture_cycle(io),
        };
        if let Err(e) = cycle {
            if invalidated(&e) {
                gone(shared);
            } else {
                fail(shared, e.to_string());
            }
            return;
        }
    }
}

fn fail(shared: &Shared, message: String) {
    shared.running.store(false, Ordering::Release);
    emit(
        &shared.events,
        DeviceEvent::Failed {
            device: shared.id.clone(),
            message,
        },
    );
}

/// The endpoint invalidated the stream: unplugged, disabled, or (shared) its format changed.
fn gone(shared: &Shared) {
    shared.running.store(false, Ordering::Release);
    let event = match enumerate::endpoint_rate(&shared.endpoint) {
        None => DeviceEvent::Removed(shared.id.clone()),
        Some(rate) if rate != shared.rate => DeviceEvent::RateChanged {
            device: shared.id.clone(),
            sample_rate: rate,
        },
        Some(_) => DeviceEvent::Failed {
            device: shared.id.clone(),
            message: "the device invalidated the stream".into(),
        },
    };
    emit(&shared.events, event);
}

/// An open WASAPI stream. Dropping it stops it.
pub struct WasapiStream {
    shared: Arc<Shared>,
    commands: SyncSender<Command>,
    replies: Receiver<Reply>,
    started: bool,
    thread: Option<JoinHandle<()>>,
}

impl AudioStream for WasapiStream {
    fn config(&self) -> ActiveConfig {
        self.shared.config.lock().unwrap().clone()
    }

    fn start(&mut self) -> IoResult<()> {
        if self.started && !self.shared.running.load(Ordering::Acquire) {
            // It ended by itself (the device went away): collect that, then start afresh.
            self.stop();
        }
        if self.started {
            return Ok(());
        }
        self.shared.running.store(true, Ordering::Release);
        self.commands
            .send(Command::Start)
            .map_err(|_| IoError::Backend("the stream lost its device".into()))?;
        match self.replies.recv() {
            Ok(Reply::Started(Ok(()))) => {
                self.started = true;
                Ok(())
            }
            Ok(Reply::Started(Err(e))) => {
                self.shared.running.store(false, Ordering::Release);
                let _ = self.replies.recv(); // its Stopped
                Err(e)
            }
            _ => Err(IoError::Backend("the WASAPI thread ended".into())),
        }
    }

    fn stop(&mut self) {
        if !self.started {
            return;
        }
        self.shared.running.store(false, Ordering::Release);
        let _ = self.replies.recv();
        self.started = false;
    }

    fn realtime_context(&self) -> Option<Arc<dyn RealtimeContext>> {
        Some(Arc::new(ProAudio))
    }
}

impl Drop for WasapiStream {
    fn drop(&mut self) {
        self.stop();
        let _ = self.commands.send(Command::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_cycle_fills_whole_blocks_and_leaves_the_rest() {
        assert_eq!(whole_blocks(480, 32, 1056), 480);
        assert_eq!(whole_blocks(480, 128, 1056), 384);
        assert_eq!(whole_blocks(576, 128, 1056), 512);
        assert_eq!(whole_blocks(480, 512, 1232), 0);
        assert_eq!(
            whole_blocks(480, 1024, 960),
            480,
            "never a buffer too small to fill"
        );
    }
}
