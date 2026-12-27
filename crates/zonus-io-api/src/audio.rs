//! Audio devices, streams and the real-time callback.

use crate::IoResult;

/// Which OS mechanism a backend uses. Persisted in settings together with the [`DeviceId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    CoreAudio,
    /// WASAPI shared: through the Windows mixer, beside other programs, in its period (10 ms).
    Wasapi,
    /// WASAPI exclusive: the hardware alone, at the buffer size asked for; other programs are
    /// silent on that endpoint meanwhile. A driver of its own, as other hosts offer it, so its
    /// devices are not listed among the shared ones under the same long names.
    WasapiExclusive,
    Asio,
    Jack,
    Alsa,
    PipeWire,
    /// [`crate::fake`] — tests only.
    Fake,
}

/// A device id that survives a restart where the OS allows it (CoreAudio UID, WASAPI endpoint id,
/// ASIO driver CLSID, JACK client name). Settings store it; it is opaque everywhere else.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(pub String);

/// One hardware channel as the driver names it, when it does.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChannelInfo {
    pub name: Option<String>,
}

/// Buffer sizes a device accepts, in frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferSizes {
    /// Exactly these sizes (typical of ASIO and of some CoreAudio devices).
    List(Vec<u32>),
    /// Any size in the range (typical of JACK's server size being fixed elsewhere, reported as
    /// `min == max`, and of WASAPI periods).
    Range { min: u32, max: u32 },
}

impl BufferSizes {
    pub fn contains(&self, frames: u32) -> bool {
        match self {
            BufferSizes::List(v) => v.contains(&frames),
            BufferSizes::Range { min, max } => (*min..=*max).contains(&frames),
        }
    }
}

/// What a device is and what it can do, as enumerated.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub name: String,
    pub backend: BackendKind,
    pub inputs: Vec<ChannelInfo>,
    pub outputs: Vec<ChannelInfo>,
    pub sample_rates: Vec<u32>,
    pub buffer_sizes: BufferSizes,
    pub default_sample_rate: u32,
    pub default_buffer_frames: u32,
    pub is_default_input: bool,
    pub is_default_output: bool,
    /// True where input and output share one clock and one callback on this device.
    pub supports_duplex: bool,
}

/// What to open. Channel lists are **device** channel numbers, in the order they should appear in
/// the callback; they may be any subset, including empty for an output-only or input-only stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamConfig {
    pub sample_rate: u32,
    pub buffer_frames: u32,
    pub input_channels: Vec<u32>,
    pub output_channels: Vec<u32>,
}

/// Latency of an open stream, in frames, per side that is open (0 for one that is not): the
/// driver's own figure, **including** the safety offset where the OS has one (CoreAudio), plus the
/// buffer the stream runs at, so a change of the buffer size moves it.
/// Record alignment adds these to a measured calibration offset of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Latency {
    pub input_frames: u32,
    pub output_frames: u32,
}

/// What actually got opened. A backend may round the buffer size to one the device accepts; it
/// never changes the sample rate or the channel lists silently (that is an [`crate::IoError`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveConfig {
    pub device: DeviceId,
    pub sample_rate: u32,
    /// The largest block the callback will see. Blocks may be shorter (WASAPI, PipeWire).
    pub max_frames: u32,
    pub input_channels: Vec<u32>,
    pub output_channels: Vec<u32>,
    pub latency: Latency,
}

/// The buffers and timing of one callback.
///
/// Channel `i` is the `i`-th entry of the stream's channel list, not device channel `i`.
pub struct ProcessContext<'a> {
    inputs: &'a [&'a [f32]],
    outputs: &'a mut [&'a mut [f32]],
    frames: usize,
    /// Frames this stream has processed before this block; it never goes backwards and is the
    /// stream's own clock.
    pub sample_time: u64,
    /// When the backend began this cycle, in nanoseconds of the host clock
    /// ([`crate::MidiBackend::host_time_ns`] uses the same clock): CoreAudio's `inNow`, the start
    /// of JACK's cycle. Latency is **not** folded in; it is in [`ActiveConfig::latency`], and the
    /// engine adds it where it needs the time a frame is heard (MIDI out does). A cycle the backend
    /// splits into several blocks advances it by the frames before each one.
    pub host_time_ns: u64,
    /// The device dropped or repeated audio since the previous block.
    pub xrun: bool,
}

impl<'a> ProcessContext<'a> {
    /// For backends (and the fake): wraps the block. Every input and output slice must be at least
    /// `frames` long.
    pub fn new(
        inputs: &'a [&'a [f32]],
        outputs: &'a mut [&'a mut [f32]],
        frames: usize,
        sample_time: u64,
        host_time_ns: u64,
        xrun: bool,
    ) -> Self {
        debug_assert!(inputs.iter().all(|c| c.len() >= frames));
        debug_assert!(outputs.iter().all(|c| c.len() >= frames));
        Self {
            inputs,
            outputs,
            frames,
            sample_time,
            host_time_ns,
            xrun,
        }
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn input_count(&self) -> usize {
        self.inputs.len()
    }

    pub fn output_count(&self) -> usize {
        self.outputs.len()
    }

    pub fn input(&self, channel: usize) -> &[f32] {
        &self.inputs[channel][..self.frames]
    }

    pub fn output(&mut self, channel: usize) -> &mut [f32] {
        let frames = self.frames;
        &mut self.outputs[channel][..frames]
    }

    /// Writes silence to every output; the usual first line of a callback that may not fill all.
    pub fn clear_outputs(&mut self) {
        let frames = self.frames;
        for out in self.outputs.iter_mut() {
            out[..frames].fill(0.0);
        }
    }
}

/// The engine side of a stream. Owned by the stream while it exists.
pub trait AudioCallback: Send + 'static {
    /// Called on a non-real-time thread before the first [`process`](Self::process), and again
    /// before the first block after a configuration change ([`DeviceEvent::ConfigChanged`]).
    /// Allocation is allowed here. A backend never runs it while `process` runs.
    fn prepare(&mut self, config: &ActiveConfig);

    /// One block, on the real-time thread. See the crate-level real-time contract.
    fn process(&mut self, ctx: &mut ProcessContext<'_>);
}

/// An open stream. Dropping it stops it.
pub trait AudioStream: Send {
    /// What is open now. It changes while the stream runs when the device's buffer size or
    /// latency changes ([`DeviceEvent::ConfigChanged`]), so it is returned by value.
    fn config(&self) -> ActiveConfig;

    /// Starts calling the callback. Idempotent.
    fn start(&mut self) -> IoResult<()>;

    /// Stops calling the callback; returns once the last call has finished. Idempotent.
    fn stop(&mut self);

    /// How a thread the client starts to share the callback's work is made to run as the
    /// callback's own thread does -- on macOS real-time scheduling for the device's period and
    /// the device's audio workgroup, so the scheduler counts it against the device's deadline.
    /// None where the backend has nothing to offer (the thread then runs as it was made).
    fn realtime_context(&self) -> Option<std::sync::Arc<dyn RealtimeContext>> {
        None
    }
}

/// See [`AudioStream::realtime_context`]. Shared by every thread that joins; kept alive as long as
/// one of them may run.
pub trait RealtimeContext: Send + Sync {
    /// Makes the calling thread one of the stream's real-time threads until the membership is
    /// dropped -- on the same thread, before it exits (macOS requires a workgroup to be left by the
    /// thread that joined it). Called off the callback's thread, before the thread's first block of
    /// work. Err says what was refused; the thread then runs as well as it can.
    fn join_current_thread(&self) -> Result<RealtimeMembership, String>;
}

/// A thread's membership of a stream's real-time context ([`RealtimeContext`]); dropping it ends
/// it. Not `Send`: it is ended on the thread that joined.
pub struct RealtimeMembership {
    leave: Option<Box<dyn FnOnce()>>,
}

impl RealtimeMembership {
    /// A membership `leave` ends.
    pub fn new(leave: impl FnOnce() + 'static) -> Self {
        Self {
            leave: Some(Box::new(leave)),
        }
    }

    /// One with nothing to end.
    pub fn none() -> Self {
        Self { leave: None }
    }
}

impl Drop for RealtimeMembership {
    fn drop(&mut self) {
        if let Some(leave) = self.leave.take() {
            leave();
        }
    }
}

impl std::fmt::Debug for RealtimeMembership {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.leave.is_some() {
            "RealtimeMembership"
        } else {
            "RealtimeMembership(none)"
        })
    }
}

/// Something happened to the device world. Delivered on a non-real-time thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    /// Devices appeared or disappeared; enumerate again.
    ListChanged,
    /// The OS default device changed.
    DefaultChanged { input: bool },
    /// An open device went away. Its stream has stopped and should be dropped.
    Removed(DeviceId),
    /// Another client changed the device's sample rate; the stream has stopped.
    RateChanged { device: DeviceId, sample_rate: u32 },
    /// The stream keeps running with a new buffer size or latency, and
    /// [`AudioStream::config`] has the new figures; the callback was
    /// [prepared](AudioCallback::prepare) again before the first block of the new size. JACK's
    /// server changes its buffer size this way (PipeWire's quantum, behind its JACK shim, does so
    /// whenever another client asks for less latency), and ASIO drivers change their latency.
    ConfigChanged(DeviceId),
    /// A failure the stream could not recover from by itself.
    Failed { device: DeviceId, message: String },
}

/// Receives [`DeviceEvent`]s. Must not block for long: backends call it from their own
/// notification thread.
pub type DeviceEventHandler = Box<dyn Fn(DeviceEvent) + Send + Sync>;

/// One OS audio mechanism.
pub trait AudioBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    fn devices(&self) -> IoResult<Vec<DeviceInfo>>;

    /// Opens a stream; the callback is [prepared](AudioCallback::prepare) before this returns and
    /// called only after [`AudioStream::start`].
    fn open(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<Box<dyn AudioStream>>;

    /// Replaces the event handler. Backends without notifications never call it.
    fn set_event_handler(&self, handler: DeviceEventHandler);
}

/// Checks a requested configuration against a device's capabilities; backends call it before
/// touching the OS so that every backend rejects the same things the same way.
pub fn validate(info: &DeviceInfo, config: &StreamConfig) -> IoResult<()> {
    use crate::IoError::Unsupported;
    if !info.sample_rates.contains(&config.sample_rate) {
        return Err(Unsupported(format!(
            "{}: sample rate {} not in {:?}",
            info.name, config.sample_rate, info.sample_rates
        )));
    }
    if !info.buffer_sizes.contains(config.buffer_frames) {
        return Err(Unsupported(format!(
            "{}: buffer size {} not in {:?}",
            info.name, config.buffer_frames, info.buffer_sizes
        )));
    }
    let bad_in = config
        .input_channels
        .iter()
        .find(|&&c| c as usize >= info.inputs.len());
    let bad_out = config
        .output_channels
        .iter()
        .find(|&&c| c as usize >= info.outputs.len());
    if let Some(c) = bad_in {
        return Err(Unsupported(format!(
            "{}: input channel {c} of {}",
            info.name,
            info.inputs.len()
        )));
    }
    if let Some(c) = bad_out {
        return Err(Unsupported(format!(
            "{}: output channel {c} of {}",
            info.name,
            info.outputs.len()
        )));
    }
    if !config.input_channels.is_empty()
        && !config.output_channels.is_empty()
        && !info.supports_duplex
    {
        return Err(Unsupported(format!("{}: duplex", info.name)));
    }
    Ok(())
}
