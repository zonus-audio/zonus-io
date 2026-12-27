//! MIDI ports: enumeration, hot-plug, timestamped input, timed output.
//!
//! Times are nanoseconds of the backend's host clock — the same clock as
//! [`crate::ProcessContext::host_time_ns`], so the engine can place a MIDI event inside an audio
//! block. Messages are raw MIDI 1.0 bytes, SysEx included; MIDI 2.0 / UMP comes later as an
//! addition, not a change.
//!
//! Output is **not** called from the audio thread. The engine queues timestamped events lock-free
//! and a MIDI thread hands them to [`MidiOutput::send_at`]; backends that can schedule (CoreMIDI,
//! the ALSA sequencer, JACK) deliver at that time, the others as soon as the time has come.

use crate::IoResult;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MidiPortId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiDirection {
    Input,
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiPortInfo {
    pub id: MidiPortId,
    pub name: String,
    pub direction: MidiDirection,
    /// A port this app created for others to connect to.
    pub is_virtual: bool,
}

/// One received message. `bytes` is a complete message: a channel message, a system message, or a
/// whole SysEx from `F0` to `F7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MidiEvent<'a> {
    pub host_time_ns: u64,
    pub bytes: &'a [u8],
}

/// Receives input. Called on the backend's MIDI thread, which **may be a real-time thread** (JACK
/// delivers MIDI inside its process callback), so it follows the crate's real-time contract: copy
/// the event into the engine's lock-free queue and return, without allocating or locking.
pub trait MidiInputHandler: Send + 'static {
    fn receive(&mut self, event: MidiEvent<'_>);
}

/// An open input; dropping it closes the port.
pub trait MidiInput: Send {
    fn port(&self) -> &MidiPortInfo;
}

/// An open output; dropping it closes the port.
pub trait MidiOutput: Send {
    fn port(&self) -> &MidiPortInfo;

    /// Sends `bytes` at `host_time_ns`, or at once if that time has passed. Callers send in time
    /// order (the engine's sender does): a backend that queues (JACK) may hold a message behind
    /// one sent before it with a later time.
    fn send_at(&mut self, host_time_ns: u64, bytes: &[u8]) -> IoResult<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MidiDeviceEvent {
    /// Ports appeared or disappeared; enumerate again.
    ListChanged,
    /// An open port went away; drop it.
    Removed(MidiPortId),
}

pub type MidiEventHandler = Box<dyn Fn(MidiDeviceEvent) + Send + Sync>;

/// One OS MIDI mechanism.
pub trait MidiBackend: Send + Sync {
    fn ports(&self) -> IoResult<Vec<MidiPortInfo>>;

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> IoResult<Box<dyn MidiInput>>;

    fn open_output(&self, port: &MidiPortId) -> IoResult<Box<dyn MidiOutput>>;

    /// Creates an output port of this app's own, named `name`, that other applications and routers
    /// can connect to without a cable or a device (the metronome's click as MIDI, for one). It is
    /// listed by [`ports`](Self::ports) with `is_virtual` while it is open, and dropping it removes
    /// it. Where the OS has no virtual ports (Windows before Windows MIDI Services) the answer is
    /// [`IoError::Unsupported`](crate::IoError::Unsupported), which callers treat as a normal state.
    fn create_virtual_output(&self, name: &str) -> IoResult<Box<dyn MidiOutput>> {
        Err(crate::IoError::Unsupported(format!(
            "virtual MIDI output {name:?}: this backend has no virtual ports"
        )))
    }

    /// Hot-plug: replaces the handler. Every Zonus backend must deliver `ListChanged`.
    fn set_event_handler(&self, handler: MidiEventHandler);

    /// Now, on the clock all timestamps use.
    fn host_time_ns(&self) -> u64;
}
