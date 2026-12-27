//! Opening a device: the configuration, the IOProc, and what the stream does when the HAL tells
//! it something changed.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioObjectID, AudioObjectPropertyAddress, kAudioDeviceProcessorOverload,
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyDeviceIsAlive,
    kAudioDevicePropertyLatency, kAudioDevicePropertyNominalSampleRate,
    kAudioDevicePropertySafetyOffset, kAudioDevicePropertyStreams, kAudioObjectPropertyElementMain,
    kAudioStreamPropertyLatency, kAudioStreamPropertyVirtualFormat,
};
use objc2_core_audio_types::{
    AudioStreamBasicDescription, kAudioFormatFlagIsFloat, kAudioFormatLinearPCM,
};
use zonus_io_api::{
    ActiveConfig, AudioCallback, AudioStream, DeviceEvent, DeviceId, IoError, IoResult, Latency,
    StreamConfig, validate,
};

use super::Events;
use super::enumerate::{self, Side};
use super::ioproc::{IoShared, IoState, MAX_CHANNELS, NO_WORKGROUP, NOT_TRIED, io_proc};
use super::listen::Listener;
use super::property::{self, address, global};
use super::workgroup::Workgroup;
use crate::interleaved::ChannelMap;

/// `EALREADY` in `<sys/errno.h>`.
const EALREADY: i32 = 37;

/// How long a device may take to settle on a new nominal rate before `open` gives up.
const RATE_SETTLE: Duration = Duration::from_secs(3);

/// What the control side owns. Changed only under its mutex, and the IoState only while the
/// IOProc is stopped.
struct Control {
    proc_id: AudioDeviceIOProcID,
    io: Box<IoState>,
    config: ActiveConfig,
    running: bool,
    /// Removed, or moved to another rate: it will not run again.
    dead: bool,
}

// SAFETY: the IOProc id is an opaque HAL handle; the IoState is touched by the IO thread only
// while the IOProc runs, and by the control side only under this mutex while it does not.
unsafe impl Send for Control {}

struct Shared {
    device: AudioObjectID,
    id: DeviceId,
    control: Mutex<Control>,
    io: Arc<IoShared>,
    events: Events,
}

/// An open CoreAudio stream. Dropping it stops it and releases the device.
pub struct CoreAudioStream {
    shared: Arc<Shared>,
    listener: Option<Listener>,
}

/// What became of the IOProc thread's attempt to join the device's audio workgroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkgroupJoin {
    /// The stream has not run a block yet.
    NotTried,
    /// The device offers no workgroup.
    NoWorkgroup,
    /// `os_workgroup_join` returned 0.
    Joined,
    /// `os_workgroup_join` returned `EALREADY`: the HAL had put the IO thread in a workgroup
    /// already, which is what macOS does.
    AlreadyMember,
    /// `os_workgroup_join` returned this errno.
    Refused(i32),
}

impl CoreAudioStream {
    /// What the IO thread's workgroup join returned (requirement A9).
    pub fn workgroup_join(&self) -> WorkgroupJoin {
        match self.shared.io.join_status.load(Ordering::Relaxed) {
            NOT_TRIED => WorkgroupJoin::NotTried,
            NO_WORKGROUP => WorkgroupJoin::NoWorkgroup,
            0 => WorkgroupJoin::Joined,
            EALREADY => WorkgroupJoin::AlreadyMember,
            e => WorkgroupJoin::Refused(e),
        }
    }

    /// Blocks the callback has been given so far.
    pub fn blocks(&self) -> u64 {
        self.shared.io.blocks.load(Ordering::Relaxed)
    }
}

fn os(status: i32, what: &str, device: &DeviceId) -> IoResult<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(IoError::Backend(format!(
            "{what} on {}: OSStatus {status} ({})",
            device.0,
            property::fourcc(status as u32)
        )))
    }
}

fn set_rate(device: AudioObjectID, id: &DeviceId, rate: u32) -> IoResult<()> {
    let current = enumerate::nominal_rate(device)?;
    if (current - f64::from(rate)).abs() < 0.5 {
        return Ok(());
    }
    property::set(
        device,
        global(kAudioDevicePropertyNominalSampleRate),
        f64::from(rate),
    )?;
    // The HAL applies a rate change asynchronously. Waiting here is on the opening thread, once.
    let start = Instant::now();
    while start.elapsed() < RATE_SETTLE {
        if (enumerate::nominal_rate(device)? - f64::from(rate)).abs() < 0.5 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(IoError::Busy(format!(
        "{}: did not settle at {rate} Hz within {RATE_SETTLE:?}",
        id.0
    )))
}

fn streams(device: AudioObjectID, side: Side) -> IoResult<Vec<AudioObjectID>> {
    property::get_array(
        device,
        address(
            kAudioDevicePropertyStreams,
            side.scope(),
            kAudioObjectPropertyElementMain,
        ),
    )
}

/// The IOProc reads and writes Float32; refuse anything else rather than misread it.
fn check_float(device: AudioObjectID, id: &DeviceId, side: Side) -> IoResult<()> {
    for stream in streams(device, side)? {
        let f: AudioStreamBasicDescription =
            property::get(stream, global(kAudioStreamPropertyVirtualFormat))?;
        let float32 = f.mFormatID == kAudioFormatLinearPCM
            && f.mFormatFlags & kAudioFormatFlagIsFloat != 0
            && f.mBitsPerChannel == 32;
        if !float32 {
            return Err(IoError::Unsupported(format!(
                "{}: {side:?} stream {stream} is not Float32 (format {}, flags {:#x}, {} bits)",
                id.0,
                property::fourcc(f.mFormatID),
                f.mFormatFlags,
                f.mBitsPerChannel
            )));
        }
    }
    Ok(())
}

/// The driver's latency on one side, in frames: the device's own, its safety offset, and the
/// latency of its first stream (requirement A5). The figure is the driver's; calibration corrects
/// it in the engine, never here.
pub(crate) fn latency(device: AudioObjectID, side: Side) -> u32 {
    let at = |selector| address(selector, side.scope(), kAudioObjectPropertyElementMain);
    let device_latency = property::get::<u32>(device, at(kAudioDevicePropertyLatency)).unwrap_or(0);
    let safety = property::get::<u32>(device, at(kAudioDevicePropertySafetyOffset)).unwrap_or(0);
    let stream = streams(device, side)
        .ok()
        .and_then(|s| s.first().copied())
        .and_then(|s| property::get::<u32>(s, global(kAudioStreamPropertyLatency)).ok())
        .unwrap_or(0);
    device_latency + safety + stream
}

/// What a stream opened with `config` reports: the driver's latency on each open side plus one
/// block of `frames` (the buffer the device runs at, not the one asked for: the driver may round
/// it). ALSA and WASAPI count the buffer in their figures, so this does too.
fn current_latency(device: AudioObjectID, config: &StreamConfig, frames: u32) -> Latency {
    let side = |channels: &[u32], side| {
        let driver = if channels.is_empty() {
            0
        } else {
            latency(device, side)
        };
        side_latency(channels.is_empty(), driver, frames)
    };
    Latency {
        input_frames: side(&config.input_channels, Side::Input),
        output_frames: side(&config.output_channels, Side::Output),
    }
}

/// One side's figure: nothing for a side that is not open, else the driver's latency and a block.
fn side_latency(closed: bool, driver: u32, frames: u32) -> u32 {
    if closed {
        0
    } else {
        driver.saturating_add(frames)
    }
}

pub(crate) fn open(
    id: &DeviceId,
    config: &StreamConfig,
    callback: Box<dyn AudioCallback>,
    events: Events,
) -> IoResult<CoreAudioStream> {
    let device = enumerate::find(id)?;
    let info = enumerate::info(device)?;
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
    set_rate(device, id, config.sample_rate)?;
    property::set(
        device,
        global(kAudioDevicePropertyBufferFrameSize),
        config.buffer_frames,
    )?;
    let max_frames = enumerate::buffer_frames(device)?;
    if !config.input_channels.is_empty() {
        check_float(device, id, Side::Input)?;
    }
    if !config.output_channels.is_empty() {
        check_float(device, id, Side::Output)?;
    }
    let map = |side, wanted: &[u32]| {
        ChannelMap::new(&enumerate::stream_channels(device, side)?, wanted)
            .ok_or_else(|| IoError::Unsupported(format!("{}: {side:?} channels {wanted:?}", id.0)))
    };
    let inputs = map(Side::Input, &config.input_channels)?;
    let outputs = map(Side::Output, &config.output_channels)?;
    let active = ActiveConfig {
        device: id.clone(),
        sample_rate: config.sample_rate,
        max_frames,
        input_channels: config.input_channels.clone(),
        output_channels: config.output_channels.clone(),
        latency: current_latency(device, config, max_frames),
    };
    let io_shared = Arc::new(IoShared::new());
    let mut io = Box::new(IoState::new(
        callback,
        inputs,
        outputs,
        Workgroup::of(device),
        io_shared.clone(),
    ));
    io.prepare(&active);
    let mut proc_id: AudioDeviceIOProcID = None;
    let client = (&mut *io as *mut IoState).cast::<c_void>();
    let status = unsafe {
        AudioDeviceCreateIOProcID(device, Some(io_proc), client, NonNull::from(&mut proc_id))
    };
    os(status, "AudioDeviceCreateIOProcID", id)?;
    let shared = Arc::new(Shared {
        device,
        id: id.clone(),
        control: Mutex::new(Control {
            proc_id,
            io,
            config: active,
            running: false,
            dead: false,
        }),
        io: io_shared,
        events,
    });
    let weak = Arc::downgrade(&shared);
    let watched: Vec<AudioObjectPropertyAddress> = [
        kAudioDevicePropertyDeviceIsAlive,
        kAudioDevicePropertyNominalSampleRate,
        kAudioDeviceProcessorOverload,
        kAudioDevicePropertyBufferFrameSize,
    ]
    .into_iter()
    .map(global)
    .chain([Side::Input, Side::Output].into_iter().flat_map(|side| {
        [
            kAudioDevicePropertyLatency,
            kAudioDevicePropertySafetyOffset,
        ]
        .map(|s| address(s, side.scope(), kAudioObjectPropertyElementMain))
    }))
    .collect();
    let listener = Listener::new(device, &watched, move |_, changed| {
        if let Some(shared) = weak.upgrade() {
            shared.notified(changed);
        }
    })?;
    Ok(CoreAudioStream {
        shared,
        listener: Some(listener),
    })
}

impl Shared {
    fn emit(&self, event: DeviceEvent) {
        super::emit(&self.events, event);
    }

    /// Stops the IOProc for good: the device went away or another client moved its rate.
    fn kill(&self) -> bool {
        let mut c = self.control.lock().unwrap();
        if c.dead {
            return false;
        }
        if c.running {
            unsafe { AudioDeviceStop(self.device, c.proc_id) };
            c.running = false;
        }
        c.dead = true;
        true
    }

    /// Runs on the HAL's notification thread.
    fn notified(&self, changed: &[AudioObjectPropertyAddress]) {
        for addr in changed {
            match addr.mSelector {
                s if s == kAudioDeviceProcessorOverload => {
                    self.io.overload.store(true, Ordering::Relaxed);
                }
                s if s == kAudioDevicePropertyDeviceIsAlive => {
                    let alive = property::get::<u32>(self.device, global(s)).unwrap_or(0);
                    if alive == 0 && self.kill() {
                        self.emit(DeviceEvent::Removed(self.id.clone()));
                    }
                }
                s if s == kAudioDevicePropertyNominalSampleRate => {
                    let ours = self.control.lock().unwrap().config.sample_rate;
                    let now = enumerate::nominal_rate(self.device).unwrap_or(0.0).round() as u32;
                    if now != ours && self.kill() {
                        self.emit(DeviceEvent::RateChanged {
                            device: self.id.clone(),
                            sample_rate: now,
                        });
                    }
                }
                _ => self.reconfigure(),
            }
        }
    }

    /// The buffer size or a latency changed under us: re-read them, and if anything differs,
    /// prepare the callback again with the IOProc stopped, restart it, and say so.
    fn reconfigure(&self) {
        let mut c = self.control.lock().unwrap();
        if c.dead {
            return;
        }
        let Ok(frames) = enumerate::buffer_frames(self.device) else {
            return;
        };
        let request = StreamConfig {
            sample_rate: c.config.sample_rate,
            buffer_frames: frames,
            input_channels: c.config.input_channels.clone(),
            output_channels: c.config.output_channels.clone(),
        };
        let latency = current_latency(self.device, &request, frames);
        if frames == c.config.max_frames && latency == c.config.latency {
            return;
        }
        let was_running = c.running;
        if was_running {
            unsafe { AudioDeviceStop(self.device, c.proc_id) };
        }
        c.config.max_frames = frames;
        c.config.latency = latency;
        let Control { io, config, .. } = &mut *c;
        io.prepare(config);
        if was_running {
            let status = unsafe { AudioDeviceStart(self.device, c.proc_id) };
            c.running = status == 0;
        }
        drop(c);
        self.emit(DeviceEvent::ConfigChanged(self.id.clone()));
    }
}

impl AudioStream for CoreAudioStream {
    fn config(&self) -> ActiveConfig {
        self.shared.control.lock().unwrap().config.clone()
    }

    fn start(&mut self) -> IoResult<()> {
        let mut c = self.shared.control.lock().unwrap();
        if c.dead {
            return Err(IoError::NotFound(format!(
                "{}: the stream was stopped by the device",
                self.shared.id.0
            )));
        }
        if !c.running {
            let status = unsafe { AudioDeviceStart(self.shared.device, c.proc_id) };
            os(status, "AudioDeviceStart", &self.shared.id)?;
            c.running = true;
        }
        Ok(())
    }

    fn stop(&mut self) {
        let mut c = self.shared.control.lock().unwrap();
        if c.running {
            // Synchronous when called off the IO thread: the last IOProc call has returned.
            unsafe { AudioDeviceStop(self.shared.device, c.proc_id) };
            c.running = false;
        }
    }

    fn realtime_context(&self) -> Option<Arc<dyn zonus_io_api::RealtimeContext>> {
        let config = self.config();
        Some(Arc::new(super::realtime::MacRealtime::new(
            self.shared.device,
            &config,
        )))
    }
}

impl Drop for CoreAudioStream {
    fn drop(&mut self) {
        // No notification may reach a stream half torn down.
        self.listener = None;
        self.stop();
        let c = self.shared.control.lock().unwrap();
        unsafe { AudioDeviceDestroyIOProcID(self.shared.device, c.proc_id) };
        // The IoState is freed with the last reference to `shared`, after the IOProc is gone.
    }
}

#[cfg(test)]
mod tests {
    use super::side_latency;

    #[test]
    fn an_open_side_counts_the_buffer_and_a_closed_one_nothing() {
        assert_eq!(side_latency(false, 168, 256), 424);
        assert_eq!(side_latency(false, 0, 64), 64);
        assert_eq!(side_latency(true, 168, 256), 0);
        assert_eq!(side_latency(false, u32::MAX, 1), u32::MAX);
    }
}
