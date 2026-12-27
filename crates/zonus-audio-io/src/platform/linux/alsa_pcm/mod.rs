//! ALSA: a sound card's PCM device driven directly, for a machine where neither JACK nor PipeWire
//! runs, and ALSA's shared PCMs
//! (`default`, `pipewire`, `pulse`), which go through whatever server owns the cards.
//!
//! A *device* is either a shared PCM or a card's PCM device as ALSA's hints name it
//! (`hw:CARD=PCH,DEV=0`), offered when it opens in at least one direction; its capture and playback
//! channels are the inputs and the outputs, unnamed (ALSA has no channel names; the app says
//! "In 3"). The rates are the standard ones the device accepts, the buffer size is the ALSA period.
//! The shared PCMs come first, `default` the default device: a server holds a card while anything
//! plays through it, and the card's `hw:` device then does not open (it is listed with the
//! direction it lost named busy, never silently replaced by another card's). `open` also takes any
//! other PCM name -- a plug-in from an `.asoundrc` -- and opens whatever it describes.
//!
//! A shared PCM moves audio a server's cycle at a time, not a period at a time: PipeWire's quantum
//! (1024 frames on a Ubuntu Studio machine, forced) arrives and is taken whole, so a ring of two
//! 256-frame periods overran on capture and ran dry on playback on every cycle (half the blocks,
//! an xrun in three). A PCM that is not `hw:`/`plughw:` gets a ring of [`SHARED_RING`] frames and
//! is primed with at least [`SHARED_PRIME`] frames of silence (a cycle up to 2048 frames).
//!
//! A stream runs on a thread of its own, asking real-time priority (granted where the user may):
//! a period read from the capture side, the callback, a period written to the playback side. The
//! two sides of one card are linked so they start together; a duplex stream on two cards is not
//! offered (those are the app's satellites, bridged on their own clocks). Nothing converts the
//! format on the way, so the stream does (`format`): 32-bit float, 32-bit, packed 24-bit or 16-bit,
//! the first the card takes. An xrun is recovered (`snd_pcm_recover`) and reported on the next
//! block.
//!
//! # Measured (Docker on a Mac, Ubuntu 24.04, alsa-lib 1.2.11, `tests/alsa_pcm.rs`, 2026-10-25)
//!
//! Through ALSA's `file` and `null` plug-ins (a container has no card): a duplex stream returns its
//! input on its output after the two periods of silence it starts with, sample for sample; the
//! format moves are exact for float and within one step of the integer formats. Not measured: a
//! real card.

mod format;
mod stream;

use std::sync::{Arc, Mutex};

use alsa::pcm::{Access, HwParams, PCM};
use alsa::{Direction, ValueOr};
use zonus_io_api::{
    AudioBackend, AudioCallback, AudioStream, BackendKind, BufferSizes, ChannelInfo, DeviceEvent,
    DeviceEventHandler, DeviceId, DeviceInfo, IoError, IoResult, StreamConfig,
};

pub use stream::AlsaStream;

pub(crate) type Events = Arc<Mutex<Option<Arc<DeviceEventHandler>>>>;

pub(crate) fn emit(events: &Events, event: DeviceEvent) {
    let handler = events.lock().unwrap().clone();
    if let Some(h) = handler {
        h(event);
    }
}

pub(crate) fn alsa_error(what: &str, e: alsa::Error) -> IoError {
    match e.errno() {
        libc::ENOENT | libc::ENODEV => IoError::NotFound(format!("{what}: {e}")),
        libc::EBUSY => IoError::Backend(format!("{what}: the device is busy ({e})")),
        _ => IoError::Backend(format!("{what}: {e}")),
    }
}

/// The rates offered where the hardware takes them.
const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// The periods offered, whatever the hardware's bounds are beyond them.
const MIN_PERIOD: u32 = 16;
const MAX_PERIOD: u32 = 4096;
const DEFAULT_PERIOD: u32 = 256;
/// Periods in the ring: two, so one is played while the next is made.
pub(crate) const PERIODS: u32 = 2;
/// A shared PCM's ring, in frames, whatever the period: room for the silence it is primed with and
/// a server's cycle on top.
pub(crate) const SHARED_RING: u32 = 8192;
/// The least silence a shared PCM's playback is primed with, in frames: one server cycle up to
/// 2048 frames (PipeWire's quantum ceiling where it is set lower than its 8192 default).
pub(crate) const SHARED_PRIME: u32 = 2048;
/// Channels a shared PCM offers on each side. Its plug-in takes any count and mixes it to the
/// server's (`default` and `pipewire` said 128, `pulse` 32: none of them real); a card's own channels
/// are what JACK and native PipeWire give.
const SHARED_CHANNELS: u32 = 2;
/// The shared PCMs offered as devices, in this order, where ALSA's hints name them (`default`
/// always is tried).
const SHARED: [&str; 3] = ["default", "pipewire", "pulse"];

/// A card driven directly (`hw:`, and `plughw:`, which converts on the card's own clock), rather
/// than a PCM some server or plug-in clocks.
pub(crate) fn is_direct(name: &str) -> bool {
    name.starts_with("hw:") || name.starts_with("plughw:")
}

/// Frames of silence the playback side starts with: the ring of periods on a card, at least
/// [`SHARED_PRIME`] (whole periods) on a shared PCM. Also the stream's output latency.
pub(crate) fn primed_frames(name: &str, period: u32) -> u32 {
    let ring = period * PERIODS;
    if is_direct(name) {
        ring
    } else {
        ring.max(SHARED_PRIME.div_ceil(period) * period)
    }
}

/// What one direction of a PCM name can do.
#[derive(Clone, Debug, Default, PartialEq)]
struct Side {
    channels: u32,
    rates: Vec<u32>,
    periods: (u32, u32),
}

/// One direction probed.
#[derive(Debug, PartialEq)]
enum Probe {
    Open(Side),
    /// Another program (a server, mostly) holds it.
    Busy,
    Absent,
}

impl Probe {
    fn side(self) -> Option<Side> {
        match self {
            Probe::Open(s) => Some(s),
            _ => None,
        }
    }
}

fn probe_direction(name: &str, dir: Direction) -> Probe {
    // Non-blocking, so a device another program holds answers "busy" rather than waiting.
    match PCM::new(name, dir, true) {
        Err(e) if e.errno() == libc::EBUSY => Probe::Busy,
        Err(_) => Probe::Absent,
        Ok(pcm) => probe_side(&pcm)
            .map(|mut s| {
                if !is_direct(name) {
                    s.channels = s.channels.min(SHARED_CHANNELS);
                }
                s
            })
            .map_or(Probe::Absent, Probe::Open),
    }
}

fn probe_side(pcm: &PCM) -> Option<Side> {
    let hw = HwParams::any(pcm).ok()?;
    hw.set_access(Access::RWInterleaved).ok()?;
    if !format::PREFERRED
        .iter()
        .any(|f| hw.test_format(f.alsa()).is_ok())
    {
        return None;
    }
    let channels = hw.get_channels_max().ok()?.min(stream::MAX_CHANNELS as u32);
    let rates: Vec<u32> = RATES
        .iter()
        .copied()
        .filter(|r| hw.test_rate(*r).is_ok())
        .collect();
    let lo = hw.get_period_size_min().ok()?.max(MIN_PERIOD as i64) as u32;
    let hi = hw.get_period_size_max().ok()?.min(MAX_PERIOD as i64) as u32;
    (channels > 0 && !rates.is_empty() && lo <= hi).then_some(Side {
        channels,
        rates,
        periods: (lo, hi),
    })
}

/// What PCM name `name` can do, as a device; NotFound when it opens in neither direction.
/// A direction another program holds is named in the label: "… (output busy)".
pub fn probe(name: &str, label: &str) -> IoResult<DeviceInfo> {
    let capture = probe_direction(name, Direction::Capture);
    let playback = probe_direction(name, Direction::Playback);
    let label = match (capture == Probe::Busy, playback == Probe::Busy) {
        (true, true) => format!("{label} (busy)"),
        (true, false) => format!("{label} (input busy)"),
        (false, true) => format!("{label} (output busy)"),
        (false, false) => label.to_string(),
    };
    describe(name, &label, capture.side(), playback.side())
}

fn describe(
    name: &str,
    label: &str,
    capture: Option<Side>,
    playback: Option<Side>,
) -> IoResult<DeviceInfo> {
    let sides: Vec<&Side> = [&capture, &playback].into_iter().flatten().collect();
    if sides.is_empty() {
        return Err(IoError::NotFound(format!("{name}: no ALSA device opens")));
    }
    // What both directions take, where there are two: one stream runs both on one clock.
    let rates: Vec<u32> = RATES
        .iter()
        .copied()
        .filter(|r| sides.iter().all(|s| s.rates.contains(r)))
        .collect();
    let lo = sides
        .iter()
        .map(|s| s.periods.0)
        .max()
        .unwrap_or(MIN_PERIOD);
    let hi = sides
        .iter()
        .map(|s| s.periods.1)
        .min()
        .unwrap_or(MAX_PERIOD);
    if rates.is_empty() || lo > hi {
        return Err(IoError::Unsupported(format!(
            "{name}: its capture and playback agree on no rate or period"
        )));
    }
    let channels = |s: &Option<Side>| {
        vec![ChannelInfo::default(); s.as_ref().map_or(0, |s| s.channels as usize)]
    };
    let default_rate = [48_000, 44_100]
        .into_iter()
        .find(|r| rates.contains(r))
        .unwrap_or(rates[0]);
    Ok(DeviceInfo {
        id: DeviceId(name.to_string()),
        name: label.to_string(),
        backend: BackendKind::Alsa,
        inputs: channels(&capture),
        outputs: channels(&playback),
        sample_rates: rates,
        buffer_sizes: BufferSizes::Range { min: lo, max: hi },
        default_sample_rate: default_rate,
        default_buffer_frames: DEFAULT_PERIOD.clamp(lo, hi),
        is_default_input: false,
        is_default_output: false,
        supports_duplex: capture.is_some() && playback.is_some(),
    })
}

/// A hint's description as one line: "HDA Intel PCH, ALC3246 Analog, Front speakers".
fn label(name: &str, desc: Option<&str>) -> String {
    desc.map(|d| d.lines().map(str::trim).collect::<Vec<_>>().join(", "))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| name.to_string())
}

/// The shared PCMs, then the cards' PCM devices in ALSA's order, those that open. `default` is the
/// default of both directions where it opens; without it the first card of each direction is.
pub fn device_infos() -> Vec<DeviceInfo> {
    let hints: Vec<(String, Option<String>)> = alsa::device_name::HintIter::new_str(None, "pcm")
        .map(|it| it.filter_map(|h| Some((h.name?, h.desc))).collect())
        .unwrap_or_default();
    let desc = |name: &str| {
        hints
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, d)| d.clone())
    };
    let mut out: Vec<DeviceInfo> = Vec::new();
    for name in SHARED {
        let named = hints.iter().any(|(n, _)| n == name);
        if (named || name == "default")
            && let Ok(info) = probe(name, &label(name, desc(name).as_deref()))
        {
            out.push(info);
        }
    }
    let mut seen: Vec<&str> = Vec::new();
    for (name, d) in &hints {
        if !name.starts_with("hw:") || seen.contains(&name.as_str()) {
            continue;
        }
        seen.push(name);
        if let Ok(info) = probe(name, &label(name, d.as_deref())) {
            out.push(info);
        }
    }
    if let Some(i) = out.iter().position(|d| !d.inputs.is_empty()) {
        out[i].is_default_input = true;
    }
    if let Some(i) = out.iter().position(|d| !d.outputs.is_empty()) {
        out[i].is_default_output = true;
    }
    out
}

/// The ALSA backend. Always there on Linux (alsa-lib is), though a machine may have no card.
pub struct AlsaBackend {
    events: Events,
}

impl AlsaBackend {
    pub fn new() -> Self {
        Self {
            events: Arc::default(),
        }
    }

    /// [`AudioBackend::open`] with the concrete stream.
    pub fn open_stream(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<AlsaStream> {
        let info = device_infos()
            .into_iter()
            .find(|d| d.id == *device)
            .map_or_else(|| probe(&device.0, &device.0), Ok)?;
        stream::open(&info, config, callback, self.events.clone())
    }
}

impl Default for AlsaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for AlsaBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Alsa
    }

    fn devices(&self) -> IoResult<Vec<DeviceInfo>> {
        Ok(device_infos())
    }

    fn open(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<Box<dyn AudioStream>> {
        Ok(Box::new(self.open_stream(device, config, callback)?))
    }

    /// No hot-plug notifications yet: a card that goes away fails its stream (`Failed`).
    fn set_event_handler(&self, handler: DeviceEventHandler) {
        *self.events.lock().unwrap() = Some(Arc::new(handler));
    }
}

/// `v` set on `hw` exactly, or why not.
pub(crate) fn exact_rate(hw: &HwParams<'_>, rate: u32, name: &str) -> IoResult<()> {
    hw.set_rate(rate, ValueOr::Nearest)
        .map_err(|e| alsa_error(name, e))?;
    match hw.get_rate() {
        Ok(r) if r == rate => Ok(()),
        _ => Err(IoError::Unsupported(format!("{name}: no rate {rate}"))),
    }
}
