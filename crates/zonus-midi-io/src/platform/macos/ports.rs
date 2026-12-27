//! Open inputs and outputs.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use objc2_core_audio::{
    AudioConvertHostTimeToNanos, AudioConvertNanosToHostTime, AudioGetCurrentHostTime,
};
use objc2_core_foundation::CFString;
use objc2_core_midi::{
    MIDIEndpointDispose, MIDIEndpointRef, MIDIEventList, MIDIInputPortCreateWithProtocol,
    MIDIPortConnectSource, MIDIPortDispose, MIDIPortRef, MIDIProtocolID, MIDIReceivedEventList,
    MIDISendEventList,
};
use zonus_io_api::{
    IoError, IoResult, MidiEvent, MidiInput, MidiInputHandler, MidiOutput, MidiPortId, MidiPortInfo,
};

use super::client::{Client, Listeners, status};
use super::eventlist::{self, Builder};
use crate::ump::{self, Decoder};

pub(crate) fn now_ns() -> u64 {
    unsafe { AudioConvertHostTimeToNanos(AudioGetCurrentHostTime()) }
}

struct InputState {
    decoder: Decoder,
    handler: Box<dyn MidiInputHandler>,
}

pub(crate) struct CoreMidiInput {
    info: MidiPortInfo,
    port: MIDIPortRef,
    listeners: Arc<Listeners>,
    token: u64,
}

impl MidiInput for CoreMidiInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

impl Drop for CoreMidiInput {
    fn drop(&mut self) {
        self.listeners.untrack(self.token);
        // Disposing the port disconnects it; CoreMIDI drops its copy of the receive block.
        unsafe { MIDIPortDispose(self.port) };
    }
}

pub(crate) fn open_input(
    client: &Client,
    source: MIDIEndpointRef,
    info: MidiPortInfo,
    handler: Box<dyn MidiInputHandler>,
    listeners: Arc<Listeners>,
) -> IoResult<CoreMidiInput> {
    let state = Arc::new(Mutex::new(InputState {
        decoder: Decoder::new(),
        handler,
    }));
    // Called on CoreMIDI's receive thread, one call at a time per port; the lock is never
    // contended. Timestamps are host time; 0 means "now".
    let block = RcBlock::new(move |list: NonNull<MIDIEventList>, _: *mut c_void| {
        let Ok(mut s) = state.lock() else { return };
        let InputState { decoder, handler } = &mut *s;
        unsafe {
            eventlist::for_each_packet(list.as_ptr().cast::<u32>(), |t, words| {
                let host_time_ns = if t == 0 {
                    now_ns()
                } else {
                    AudioConvertHostTimeToNanos(t)
                };
                decoder.push(words, |bytes| {
                    handler.receive(MidiEvent {
                        host_time_ns,
                        bytes,
                    })
                });
            })
        };
    });
    let mut port: MIDIPortRef = 0;
    let made = unsafe {
        MIDIInputPortCreateWithProtocol(
            client.client,
            &CFString::from_str(&format!("Zonus in: {}", info.name)),
            MIDIProtocolID::Protocol_1_0,
            NonNull::from(&mut port),
            RcBlock::as_ptr(&block),
        )
    };
    status(made, "MIDIInputPortCreateWithProtocol")?;
    let connected = unsafe { MIDIPortConnectSource(port, source, std::ptr::null_mut()) };
    if let Err(e) = status(connected, "MIDIPortConnectSource") {
        unsafe { MIDIPortDispose(port) };
        return Err(e);
    }
    let token = listeners.track(source, &info.id);
    Ok(CoreMidiInput {
        info,
        port,
        listeners,
        token,
    })
}

/// Where an output's events go: a destination through our output port, or our own virtual
/// source, which "receives" them on behalf of whoever listens to it.
pub(crate) enum Target {
    Destination(MIDIEndpointRef),
    Virtual(MIDIEndpointRef),
}

pub(crate) struct CoreMidiOutput {
    info: MidiPortInfo,
    target: Target,
    port: MIDIPortRef,
    ump: Vec<u32>,
    lists: Builder,
    listeners: Arc<Listeners>,
    token: u64,
}

impl CoreMidiOutput {
    pub fn new(
        info: MidiPortInfo,
        target: Target,
        port: MIDIPortRef,
        listeners: Arc<Listeners>,
    ) -> Self {
        let endpoint = match target {
            Target::Destination(e) | Target::Virtual(e) => e,
        };
        let token = listeners.track(endpoint, &info.id);
        Self {
            info,
            target,
            port,
            ump: Vec::with_capacity(256),
            lists: Builder::new(),
            listeners,
            token,
        }
    }
}

impl MidiOutput for CoreMidiOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    /// CoreMIDI schedules a destination's events itself; a past time (or one within the driver's
    /// reach) goes out at once.
    fn send_at(&mut self, host_time_ns: u64, bytes: &[u8]) -> IoResult<()> {
        self.ump.clear();
        ump::encode(bytes, &mut self.ump).map_err(|e| {
            IoError::Unsupported(format!(
                "{}: not MIDI 1.0 ({e:?}): {bytes:02X?}",
                self.info.name
            ))
        })?;
        let timestamp = if host_time_ns <= now_ns() {
            0
        } else {
            unsafe { AudioConvertNanosToHostTime(host_time_ns) }
        };
        let (target, port, name) = (&self.target, self.port, &self.info.id);
        self.lists.build(timestamp, &self.ump, |list| {
            let list = NonNull::from(&list[0]).cast::<MIDIEventList>();
            let sent = unsafe {
                match target {
                    Target::Destination(d) => MIDISendEventList(port, *d, list),
                    Target::Virtual(s) => MIDIReceivedEventList(*s, list),
                }
            };
            match sent {
                0 => Ok(()),
                // kMIDIObjectNotFound, kMIDIUnknownEndpoint: the port went away.
                -10842 | -10834 => Err(IoError::NotFound(name.0.clone())),
                s => Err(IoError::Backend(format!("{}: send: OSStatus {s}", name.0))),
            }
        })
    }
}

impl Drop for CoreMidiOutput {
    fn drop(&mut self) {
        self.listeners.untrack(self.token);
        if let Target::Virtual(source) = self.target {
            // Disposing it removes it from the system; CoreMIDI announces the change.
            unsafe { MIDIEndpointDispose(source) };
        }
    }
}

/// Port ids are CoreMIDI unique ids, which CoreMIDI keeps across restarts.
pub(crate) fn port_id(unique_id: i32) -> MidiPortId {
    MidiPortId(unique_id.to_string())
}
