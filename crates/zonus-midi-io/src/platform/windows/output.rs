//! An open output: a queue and the thread that sends each message when its time comes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    CALLBACK_EVENT, HMIDIOUT, MIDIERR_NOTREADY, midiOutClose, midiOutLongMsg, midiOutOpen,
    midiOutPrepareHeader, midiOutReset, midiOutShortMsg, midiOutUnprepareHeader,
};
use windows::Win32::Media::{MMSYSERR_NOERROR, MMSYSERR_NOMEM};
use zonus_io_api::{IoError, IoResult, MidiOutput, MidiPortInfo};

use super::clock::{ProAudio, Timer, host_ns};
use super::sys::{Buffer, Event, HEADER_SIZE, Port, check};
use super::watch::Tracked;
use crate::bytes;

/// How long a driver that is still busy with the last message is asked again.
const BUSY_TRIES: u32 = 20;
/// What a SysEx may take beyond its time on a MIDI cable, and what one still being sent gets when
/// the port closes.
const SYSEX_GRACE: Duration = Duration::from_secs(1);
/// A MIDI cable's 31250 baud.
const CABLE_BYTES_PER_SECOND: f64 = 3125.0;

enum Message {
    Short(u32),
    Sysex(Vec<u8>),
}

#[derive(Default)]
struct State {
    /// In the order sent, which is the order of their times.
    queue: VecDeque<(u64, Message)>,
    closing: bool,
    /// What went wrong since the last `send_at`.
    failed: Option<IoError>,
}

struct Shared {
    state: Mutex<State>,
    /// Something queued, or closing.
    wake: Event,
    /// WinMM's: the driver has finished with a SysEx.
    done: Event,
    name: String,
}

pub(crate) struct WinMmOutput {
    info: MidiPortInfo,
    port: Port<HMIDIOUT>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    _open: Tracked,
}

pub(crate) fn open(index: u32, info: MidiPortInfo, open: Tracked) -> IoResult<WinMmOutput> {
    let shared = Arc::new(Shared {
        state: Mutex::default(),
        wake: Event::new()?,
        done: Event::new()?,
        name: info.name.clone(),
    });
    let timer = Timer::new()?;
    let mut handle = HMIDIOUT::default();
    // SAFETY: a valid out pointer, and an event that lives until the port is closed.
    let opened = unsafe {
        midiOutOpen(
            &mut handle,
            index,
            Some(shared.done.handle().0 as usize),
            None,
            CALLBACK_EVENT,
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
    let mut output = WinMmOutput {
        info,
        port,
        shared: shared.clone(),
        thread: None,
        _open: open,
    };
    let thread = std::thread::Builder::new()
        .name("zonus-midi-out".into())
        .spawn(move || shared.run(port, &timer))
        .map_err(|e| IoError::Backend(format!("a MIDI thread: {e}")))?;
    output.thread = Some(thread);
    Ok(output)
}

impl MidiOutput for WinMmOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    /// Queues for the port's thread, so an error the driver reports comes back with the next call.
    fn send_at(&mut self, host_time_ns: u64, bytes: &[u8]) -> IoResult<()> {
        let messages = bytes::split(bytes).map_err(|e| {
            IoError::Unsupported(format!(
                "{}: not MIDI 1.0 ({e:?}): {bytes:02X?}",
                self.info.name
            ))
        })?;
        let mut state = self.shared.state.lock().unwrap();
        if let Some(e) = state.failed.take() {
            return Err(e);
        }
        state.queue.extend(messages.into_iter().map(|m| {
            let message = match m[0] {
                0xF0 => Message::Sysex(m.to_vec()),
                _ => Message::Short(bytes::pack(m)),
            };
            (host_time_ns, message)
        }));
        drop(state);
        self.shared.wake.set();
        Ok(())
    }
}

impl Shared {
    fn run(&self, port: Port<HMIDIOUT>, timer: &Timer) {
        let _priority = ProAudio::join();
        while let Some(message) = self.next(timer) {
            let sent = match message {
                Message::Short(word) => self.short(port.get(), word),
                Message::Sysex(bytes) => self.sysex(port.get(), bytes),
            };
            if let Err(e) = sent {
                self.state.lock().unwrap().failed = Some(e);
            }
        }
    }

    /// Waits for the next message's time; `None` when the port closes and nothing is left. What
    /// is queued then goes out at once: it may hold the end of a note.
    fn next(&self, timer: &Timer) -> Option<Message> {
        loop {
            let wait = {
                let mut state = self.state.lock().unwrap();
                match state.queue.front() {
                    None if state.closing => return None,
                    None => None,
                    Some((at, _)) => {
                        let left = at.saturating_sub(host_ns());
                        if left == 0 || state.closing {
                            return state.queue.pop_front().map(|(_, message)| message);
                        }
                        Some(left)
                    }
                }
            };
            match wait {
                Some(ns) if timer.set(ns).is_ok() => self.wake.wait_or(timer.handle()),
                Some(_) => std::thread::sleep(Duration::from_millis(1)),
                None => {
                    self.wake.wait(u32::MAX);
                }
            }
        }
    }

    fn short(&self, port: HMIDIOUT, word: u32) -> IoResult<()> {
        let mut code = MMSYSERR_NOERROR;
        for _ in 0..BUSY_TRIES {
            // SAFETY: an open port.
            code = unsafe { midiOutShortMsg(port, word) };
            if code != MIDIERR_NOTREADY {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        check(code, &format!("send to {}", self.name))
    }

    fn sysex(&self, port: HMIDIOUT, bytes: Vec<u8>) -> IoResult<()> {
        let what = || format!("send a SysEx to {}", self.name);
        let time = Duration::from_secs_f64(bytes.len() as f64 / CABLE_BYTES_PER_SECOND);
        let mut deadline = Instant::now() + time + SYSEX_GRACE;
        let buffer = Buffer::new(bytes, 0);
        // SAFETY: an open port and our own header, which stays in place until the driver has
        // given it back or is leaked.
        unsafe {
            check(
                midiOutPrepareHeader(port, buffer.header(), HEADER_SIZE),
                &what(),
            )?;
            let mut result = check(midiOutLongMsg(port, buffer.header(), HEADER_SIZE), &what());
            let mut closing = false;
            while result.is_ok() && !buffer.is_done() {
                if !closing && self.state.lock().unwrap().closing {
                    closing = true;
                    deadline = deadline.min(Instant::now() + SYSEX_GRACE);
                }
                if Instant::now() >= deadline {
                    // Takes the buffer back from the driver.
                    midiOutReset(port);
                    result = Err(IoError::Backend(format!("{}: not finished", what())));
                    break;
                }
                self.done.wait(20);
            }
            if midiOutUnprepareHeader(port, buffer.header(), HEADER_SIZE) != MMSYSERR_NOERROR {
                buffer.leak();
            }
            result
        }
    }
}

impl Drop for WinMmOutput {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closing = true;
        self.shared.wake.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // SAFETY: the open port, which its thread has left.
        unsafe { midiOutClose(self.port.get()) };
    }
}
