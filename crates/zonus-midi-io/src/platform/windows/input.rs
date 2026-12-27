//! An open input: WinMM's callback, and a thread that hands the SysEx buffers back.
//!
//! In the callback only a few system calls are allowed, and giving a buffer back
//! (`midiInAddBuffer`) is not one of them, so the callback sets an event and the thread does it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::Win32::Media::Audio::{
    CALLBACK_FUNCTION, HMIDIIN, MIDIHDR, midiInAddBuffer, midiInClose, midiInOpen,
    midiInPrepareHeader, midiInReset, midiInStart, midiInUnprepareHeader,
};
use windows::Win32::Media::{
    MM_MIM_DATA, MM_MIM_LONGDATA, MM_MIM_LONGERROR, MMSYSERR_NOERROR, MMSYSERR_NOMEM,
};
use zonus_io_api::{IoError, IoResult, MidiEvent, MidiInput, MidiInputHandler, MidiPortInfo};

use super::clock::host_ns;
use super::sys::{Buffer, Event, HEADER_SIZE, Port, check, recorded};
use super::watch::Tracked;
use crate::bytes::{self, Assembler};
use crate::stamps::Stamps;

/// Enough for a large dump at the speed of USB while the thread hands buffers back.
const BUFFERS: usize = 16;
const BUFFER_BYTES: usize = 4096;

struct Receiver {
    stamps: Stamps,
    sysex: Assembler,
    handler: Box<dyn MidiInputHandler>,
}

struct Slot {
    buffer: Buffer,
    /// The driver has given it back, and it waits to be handed over again.
    returned: AtomicBool,
}

struct Shared {
    receiver: Mutex<Receiver>,
    slots: Vec<Slot>,
    wake: Event,
    closing: AtomicBool,
}

impl Shared {
    /// One call from WinMM, whose calls for a port come one at a time: the lock is never contended.
    fn receive(&self, message: u32, param: usize, stamp_ms: u32) {
        let now = host_ns();
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut receiver) = self.receiver.lock() else {
            return;
        };
        let Receiver {
            stamps,
            sysex,
            handler,
        } = &mut *receiver;
        match message {
            MM_MIM_DATA => {
                if let Some((bytes, length)) = bytes::unpack(param as u32) {
                    handler.receive(MidiEvent {
                        host_time_ns: stamps.place(stamp_ms, now),
                        bytes: &bytes[..length],
                    });
                }
            }
            MM_MIM_LONGDATA | MM_MIM_LONGERROR => {
                let header = param as *const MIDIHDR;
                if message == MM_MIM_LONGDATA {
                    let host_time_ns = stamps.place(stamp_ms, now);
                    // SAFETY: the driver has filled the buffer and handed it to this call.
                    sysex.push(unsafe { recorded(header) }, |bytes| {
                        handler.receive(MidiEvent {
                            host_time_ns,
                            bytes,
                        });
                    });
                } else {
                    sysex.reset();
                }
                // SAFETY: as above; `dwUser` is ours, set in `open`.
                let slot = unsafe { (&raw const (*header).dwUser).read_unaligned() };
                if let Some(slot) = self.slots.get(slot) {
                    slot.returned.store(true, Ordering::Release);
                    self.wake.set();
                }
            }
            _ => {}
        }
    }

    /// The thread: buffers back to the driver, until the port closes or is gone.
    fn refill(&self, port: Port<HMIDIIN>) {
        loop {
            self.wake.wait(u32::MAX);
            for slot in &self.slots {
                if self.closing.load(Ordering::Acquire) {
                    return;
                }
                if slot.returned.swap(false, Ordering::AcqRel) {
                    // SAFETY: a prepared header of this port that the driver has given back.
                    unsafe {
                        slot.buffer.empty();
                        midiInAddBuffer(port.get(), slot.buffer.header(), HEADER_SIZE);
                    }
                }
            }
        }
    }
}

unsafe extern "system" fn callback(
    _port: HMIDIIN,
    message: u32,
    instance: usize,
    param1: usize,
    param2: usize,
) {
    // SAFETY: `open` passes its `Shared`, which outlives the port.
    let shared = unsafe { &*(instance as *const Shared) };
    shared.receive(message, param1, param2 as u32);
}

pub(crate) struct WinMmInput {
    info: MidiPortInfo,
    port: Port<HMIDIIN>,
    /// `None` once taken by `drop`.
    shared: Option<Arc<Shared>>,
    refill: Option<JoinHandle<()>>,
    _open: Tracked,
}

impl MidiInput for WinMmInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

pub(crate) fn open(
    index: u32,
    info: MidiPortInfo,
    handler: Box<dyn MidiInputHandler>,
    open: Tracked,
) -> IoResult<WinMmInput> {
    let shared = Arc::new(Shared {
        receiver: Mutex::new(Receiver {
            stamps: Stamps::default(),
            sysex: Assembler::new(),
            handler,
        }),
        slots: (0..BUFFERS)
            .map(|i| Slot {
                buffer: Buffer::new(vec![0; BUFFER_BYTES], i),
                returned: AtomicBool::new(false),
            })
            .collect(),
        wake: Event::new()?,
        closing: AtomicBool::new(false),
    });
    let mut handle = HMIDIIN::default();
    // SAFETY: the callback has the signature `CALLBACK_FUNCTION` asks for, and `shared` lives
    // until the port is closed.
    let opened = unsafe {
        midiInOpen(
            &mut handle,
            index,
            Some(callback as *const () as usize),
            Some(Arc::as_ptr(&shared) as usize),
            CALLBACK_FUNCTION,
        )
    };
    // The USB driver answers "no memory" for a port another program has.
    if opened == MMSYSERR_NOMEM {
        return Err(IoError::Busy(format!(
            "{}: another program has it",
            info.name
        )));
    }
    check(opened, &format!("open {}", info.name))?;
    let port = Port::new(handle);
    // From here on dropping it closes the port.
    let mut input = WinMmInput {
        info,
        port,
        shared: Some(shared.clone()),
        refill: None,
        _open: open,
    };
    let what = |call: &str| format!("{call} {}", input.info.name);
    for slot in &shared.slots {
        let header = slot.buffer.header();
        // SAFETY: our own header, which stays in place until the port is closed.
        unsafe {
            check(
                midiInPrepareHeader(handle, header, HEADER_SIZE),
                &what("prepare a buffer for"),
            )?;
            slot.buffer.empty();
            check(
                midiInAddBuffer(handle, header, HEADER_SIZE),
                &what("add a buffer to"),
            )?;
        }
    }
    let refill = std::thread::Builder::new()
        .name("zonus-midi-in".into())
        .spawn(move || shared.refill(port))
        .map_err(|e| IoError::Backend(format!("a MIDI thread: {e}")))?;
    // SAFETY: an open port.
    let started = unsafe { midiInStart(handle) };
    let started = check(started, &what("start"));
    input.refill = Some(refill);
    started.map(|()| input)
}

impl Drop for WinMmInput {
    fn drop(&mut self) {
        let Some(shared) = self.shared.take() else {
            return;
        };
        shared.closing.store(true, Ordering::Release);
        shared.wake.set();
        // The thread first: a buffer added after the reset would keep the port open.
        if let Some(thread) = self.refill.take() {
            let _ = thread.join();
        }
        let port = self.port.get();
        // SAFETY: the open port and its own headers; the reset gives every buffer back.
        let closed = unsafe {
            midiInReset(port);
            for slot in &shared.slots {
                midiInUnprepareHeader(port, slot.buffer.header(), HEADER_SIZE);
            }
            midiInClose(port)
        };
        if closed != MMSYSERR_NOERROR {
            // The driver may still write to the buffers and call back.
            std::mem::forget(shared);
        }
    }
}
