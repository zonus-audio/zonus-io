//! One ALSA stream: a card's capture and playback sides, opened in the format and width the card
//! takes, and the thread that moves a period through the callback at a time.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use alsa::pcm::{Access, HwParams, PCM};
use alsa::{Direction, ValueOr};
use zonus_io_api::{
    ActiveConfig, AudioCallback, AudioStream, DeviceEvent, DeviceId, DeviceInfo, IoError, IoResult,
    Latency, ProcessContext, StreamConfig, validate,
};

use super::super::clock::host_ns;
use super::format::{self, SampleFormat};
use super::{Events, PERIODS, SHARED_RING, alsa_error, emit, exact_rate, is_direct, primed_frames};

/// The most channels a stream opens on one side; the block's slice tables live on the stack.
/// Equal to the JACK and CoreAudio bound.
pub(crate) const MAX_CHANNELS: usize = 256;

/// One direction of the card, opened.
struct Side {
    pcm: PCM,
    /// Channels in an interleaved frame: what the card was opened with, at least what is used.
    width: usize,
    format: SampleFormat,
    /// One period of interleaved bytes.
    bytes: Vec<u8>,
}

fn open_side(
    name: &str,
    dir: Direction,
    width: u32,
    rate: u32,
    period: u32,
) -> IoResult<(Side, u32)> {
    let pcm = PCM::new(name, dir, false).map_err(|e| alsa_error(name, e))?;
    let (format, width, period) = {
        let hw = HwParams::any(&pcm).map_err(|e| alsa_error(name, e))?;
        hw.set_access(Access::RWInterleaved)
            .map_err(|e| alsa_error(name, e))?;
        let format = *format::PREFERRED
            .iter()
            .find(|f| hw.test_format(f.alsa()).is_ok())
            .ok_or_else(|| IoError::Unsupported(format!("{name}: no sample format Zonus reads")))?;
        hw.set_format(format.alsa())
            .map_err(|e| alsa_error(name, e))?;
        let got = hw
            .set_channels_near(width)
            .map_err(|e| alsa_error(name, e))?;
        if got < width {
            return Err(IoError::Unsupported(format!(
                "{name}: {width} channels asked, {got} given"
            )));
        }
        exact_rate(&hw, rate, name)?;
        let period = hw
            .set_period_size_near(i64::from(period), ValueOr::Nearest)
            .map_err(|e| alsa_error(name, e))? as u32;
        if is_direct(name) {
            hw.set_periods_near(PERIODS, ValueOr::Nearest)
                .map_err(|e| alsa_error(name, e))?;
        } else {
            // A server's cycle, not a period, at a time (the module docs).
            let ring = SHARED_RING.max(2 * primed_frames(name, period));
            hw.set_buffer_size_near(i64::from(ring))
                .map_err(|e| alsa_error(name, e))?;
        }
        pcm.hw_params(&hw).map_err(|e| alsa_error(name, e))?;
        (format, got as usize, period)
    };
    if dir == Direction::Playback {
        // It starts by itself once the ring is full: the silence it is primed with.
        let sw = pcm.sw_params_current().map_err(|e| alsa_error(name, e))?;
        sw.set_start_threshold(i64::from(primed_frames(name, period)))
            .map_err(|e| alsa_error(name, e))?;
        pcm.sw_params(&sw).map_err(|e| alsa_error(name, e))?;
    }
    let bytes = vec![0; period as usize * width * format.bytes()];
    Ok((
        Side {
            pcm,
            width,
            format,
            bytes,
        },
        period,
    ))
}

/// What the control side and the stream's thread share.
struct Shared {
    id: DeviceId,
    config: Mutex<ActiveConfig>,
    running: AtomicBool,
    events: Events,
}

/// Everything the thread runs with; it goes to the thread on `start` and comes back on `stop`.
struct Io {
    capture: Option<Side>,
    playback: Option<Side>,
    callback: Box<dyn AudioCallback>,
    period: usize,
    /// Periods of silence the playback side starts with.
    primed: usize,
    input_channels: Vec<u32>,
    output_channels: Vec<u32>,
    ins: Vec<Vec<f32>>,
    outs: Vec<Vec<f32>>,
    sample_time: u64,
}

pub(crate) fn open(
    info: &DeviceInfo,
    config: &StreamConfig,
    mut callback: Box<dyn AudioCallback>,
    events: Events,
) -> IoResult<AlsaStream> {
    validate(info, config)?;
    let name = info.id.0.as_str();
    let width = |list: &[u32]| list.iter().max().map(|m| m + 1);
    if config.input_channels.len() > MAX_CHANNELS || config.output_channels.len() > MAX_CHANNELS {
        return Err(IoError::Unsupported(format!(
            "{name}: more than {MAX_CHANNELS} channels on a side"
        )));
    }
    let mut period = config.buffer_frames;
    let capture = match width(&config.input_channels) {
        Some(w) => {
            let (side, p) = open_side(name, Direction::Capture, w, config.sample_rate, period)?;
            period = p;
            Some(side)
        }
        None => None,
    };
    let playback = match width(&config.output_channels) {
        Some(w) => {
            let (side, p) = open_side(name, Direction::Playback, w, config.sample_rate, period)?;
            if capture.is_some() && p != period {
                return Err(IoError::Unsupported(format!(
                    "{name}: capture and playback agree on no period near {}",
                    config.buffer_frames
                )));
            }
            period = p;
            Some(side)
        }
        None => None,
    };
    if let (Some(c), Some(p)) = (&capture, &playback) {
        // One card, one clock: started together. A plug-in that cannot link runs them unlinked.
        let _ = c.pcm.link(&p.pcm);
    }
    let active = ActiveConfig {
        device: info.id.clone(),
        sample_rate: config.sample_rate,
        max_frames: period,
        input_channels: config.input_channels.clone(),
        output_channels: config.output_channels.clone(),
        latency: Latency {
            input_frames: if capture.is_some() { period } else { 0 },
            output_frames: if playback.is_some() {
                primed_frames(name, period)
            } else {
                0
            },
        },
    };
    callback.prepare(&active);
    let block = period as usize;
    let io = Io {
        capture,
        playback,
        callback,
        period: block,
        primed: (primed_frames(name, period) / period) as usize,
        input_channels: config.input_channels.clone(),
        output_channels: config.output_channels.clone(),
        ins: vec![vec![0.0; block]; config.input_channels.len()],
        outs: vec![vec![0.0; block]; config.output_channels.len()],
        sample_time: 0,
    };
    Ok(AlsaStream {
        shared: Arc::new(Shared {
            id: info.id.clone(),
            config: Mutex::new(active),
            running: AtomicBool::new(false),
            events,
        }),
        io: Some(io),
        thread: None,
    })
}

/// Real-time priority for the stream's thread, where the user may have it (`rtprio` in
/// limits.conf, or the `audio` group's); without it the thread runs as it is.
fn ask_realtime() {
    let param = libc::sched_param { sched_priority: 70 };
    // SAFETY: this thread's own handle and a valid parameter.
    unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) };
}

/// A whole period read; false when the card overran and had to be recovered (the rest silence).
fn read_period(side: &mut Side, frames: usize) -> Result<bool, alsa::Error> {
    let frame_bytes = side.width * side.format.bytes();
    let mut done = 0;
    while done < frames {
        let io = side.pcm.io_bytes();
        match io.readi(&mut side.bytes[done * frame_bytes..frames * frame_bytes]) {
            Ok(n) => done += n,
            Err(e) => {
                side.pcm.try_recover(e, true)?;
                side.bytes[done * frame_bytes..].fill(0);
                let _ = side.pcm.start();
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// A whole period written; false when the card underran and had to be recovered.
fn write_period(side: &mut Side, frames: usize) -> Result<bool, alsa::Error> {
    let frame_bytes = side.width * side.format.bytes();
    let mut done = 0;
    while done < frames {
        let io = side.pcm.io_bytes();
        match io.writei(&side.bytes[done * frame_bytes..frames * frame_bytes]) {
            Ok(n) => done += n,
            Err(e) => {
                side.pcm.try_recover(e, true)?;
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn run(mut io: Io, shared: Arc<Shared>) -> Io {
    ask_realtime();
    let frames = io.period;
    let fail = |e: alsa::Error| {
        shared.running.store(false, Ordering::Release);
        emit(
            &shared.events,
            DeviceEvent::Failed {
                device: shared.id.clone(),
                message: e.to_string(),
            },
        );
    };
    // From silence: the playback ring primed full (it starts itself then), the capture started.
    if let Some(p) = io.playback.as_mut() {
        let _ = p.pcm.prepare();
        p.bytes.fill(0);
        for _ in 0..io.primed {
            if let Err(e) = write_period(p, frames) {
                fail(e);
                return io;
            }
        }
    }
    if let Some(c) = io.capture.as_mut() {
        if io.playback.is_none() {
            let _ = c.pcm.prepare();
        }
        let _ = c.pcm.start();
    }
    let mut xrun = false;
    while shared.running.load(Ordering::Acquire) {
        if let Some(c) = io.capture.as_mut() {
            match read_period(c, frames) {
                Ok(whole) => xrun |= !whole,
                Err(e) => {
                    fail(e);
                    break;
                }
            }
            format::deinterleave(
                c.format,
                &c.bytes,
                c.width,
                frames,
                &io.input_channels,
                &mut io.ins,
            );
        }
        #[cfg(feature = "rtsan")]
        rtsan_standalone::realtime_enter();
        {
            let (n_in, n_out) = (io.ins.len(), io.outs.len());
            let ins: [&[f32]; MAX_CHANNELS] =
                std::array::from_fn(|i| io.ins.get(i).map_or(&[][..], |c| &c[..]));
            let mut outs: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
            for (slot, c) in outs.iter_mut().zip(io.outs.iter_mut()) {
                *slot = &mut c[..];
            }
            let mut ctx = ProcessContext::new(
                &ins[..n_in],
                &mut outs[..n_out],
                frames,
                io.sample_time,
                host_ns(),
                std::mem::take(&mut xrun),
            );
            io.callback.process(&mut ctx);
        }
        #[cfg(feature = "rtsan")]
        rtsan_standalone::realtime_exit();
        if let Some(p) = io.playback.as_mut() {
            format::interleave(
                p.format,
                &io.outs,
                &io.output_channels,
                p.width,
                frames,
                &mut p.bytes,
            );
            match write_period(p, frames) {
                Ok(whole) => xrun |= !whole,
                Err(e) => {
                    fail(e);
                    break;
                }
            }
        }
        io.sample_time += frames as u64;
    }
    for side in [io.capture.as_ref(), io.playback.as_ref()]
        .into_iter()
        .flatten()
    {
        let _ = side.pcm.drop();
    }
    io
}

/// An open ALSA stream. Dropping it stops it.
pub struct AlsaStream {
    shared: Arc<Shared>,
    /// Here while stopped; on the thread while it runs.
    io: Option<Io>,
    thread: Option<JoinHandle<Io>>,
}

impl AudioStream for AlsaStream {
    fn config(&self) -> ActiveConfig {
        self.shared.config.lock().unwrap().clone()
    }

    fn start(&mut self) -> IoResult<()> {
        if self.thread.is_some() {
            return Ok(());
        }
        let Some(io) = self.io.take() else {
            return Err(IoError::Backend("the stream lost its device".into()));
        };
        self.shared.running.store(true, Ordering::Release);
        let shared = self.shared.clone();
        let handle = std::thread::Builder::new()
            .name("zonus-alsa".into())
            .spawn(move || run(io, shared))
            .map_err(|e| IoError::Backend(format!("the ALSA thread: {e}")))?;
        self.thread = Some(handle);
        Ok(())
    }

    fn stop(&mut self) {
        self.shared.running.store(false, Ordering::Release);
        if let Some(t) = self.thread.take()
            && let Ok(io) = t.join()
        {
            self.io = Some(io);
        }
    }
}

impl Drop for AlsaStream {
    fn drop(&mut self) {
        self.stop();
    }
}
