//! The process's one CoreMIDI client, on a thread of its own.
//!
//! CoreMIDI delivers a client's notifications on the run loop that was current when the client
//! was created. A library cannot assume the caller's thread runs one, so the client is created on
//! a dedicated thread that runs its run loop for the life of the process. Apple recommends one
//! client per process; every `CoreMidiBackend` shares it and registers its own listeners.

use std::collections::HashSet;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use block2::RcBlock;
use objc2_core_foundation::{CFRunLoop, CFString};
use objc2_core_midi::{
    MIDIClientCreateWithBlock, MIDIClientRef, MIDIEndpointRef, MIDINotification,
    MIDINotificationMessageID, MIDIObjectAddRemoveNotification, MIDIOutputPortCreate, MIDIPortRef,
};
use zonus_io_api::{IoError, IoResult, MidiDeviceEvent, MidiEventHandler, MidiPortId};

/// One open input or output: the endpoint it uses and the id it reports.
struct Open {
    token: u64,
    endpoint: MIDIEndpointRef,
    id: MidiPortId,
}

/// What one backend wants to hear: its handler and what it has open. Several open things may
/// share an endpoint (an input listening to our own virtual output), so each has a token.
#[derive(Default)]
pub(crate) struct Listeners {
    pub handler: Mutex<Option<Arc<MidiEventHandler>>>,
    open: Mutex<Vec<Open>>,
    next: AtomicU64,
}

impl Listeners {
    pub fn track(&self, endpoint: MIDIEndpointRef, id: &MidiPortId) -> u64 {
        let token = self.next.fetch_add(1, Ordering::Relaxed);
        self.open.lock().unwrap().push(Open {
            token,
            endpoint,
            id: id.clone(),
        });
        token
    }

    pub fn untrack(&self, token: u64) {
        self.open.lock().unwrap().retain(|o| o.token != token);
    }

    fn emit(&self, event: MidiDeviceEvent) {
        let handler = self.handler.lock().unwrap().clone();
        if let Some(h) = handler {
            h(event);
        }
    }
}

pub(crate) struct Client {
    pub client: MIDIClientRef,
    pub output_port: MIDIPortRef,
    /// Virtual sources this process created: our outputs, not inputs to offer.
    pub ours: Mutex<HashSet<MIDIEndpointRef>>,
    listeners: Mutex<Vec<Weak<Listeners>>>,
}

impl Client {
    pub fn get() -> IoResult<&'static Client> {
        static CLIENT: OnceLock<Result<Client, IoError>> = OnceLock::new();
        CLIENT.get_or_init(start).as_ref().map_err(Clone::clone)
    }

    pub fn register(&self, listeners: &Arc<Listeners>) {
        let mut all = self.listeners.lock().unwrap();
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(listeners));
    }

    fn notified(&self, n: NonNull<MIDINotification>) {
        let id = unsafe { n.as_ref() }.messageID;
        let live: Vec<Arc<Listeners>> = self
            .listeners
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        if id == MIDINotificationMessageID::MsgSetupChanged {
            live.iter()
                .for_each(|l| l.emit(MidiDeviceEvent::ListChanged));
        } else if id == MIDINotificationMessageID::MsgObjectRemoved {
            // SAFETY: an ObjectRemoved notification is a MIDIObjectAddRemoveNotification.
            let child = unsafe { n.cast::<MIDIObjectAddRemoveNotification>().as_ref() }.child;
            self.ours.lock().unwrap().remove(&child);
            for l in &live {
                let mut gone: Vec<MidiPortId> = {
                    let mut open = l.open.lock().unwrap();
                    let gone = open
                        .iter()
                        .filter(|o| o.endpoint == child)
                        .map(|o| o.id.clone())
                        .collect();
                    open.retain(|o| o.endpoint != child);
                    gone
                };
                // An input and an output on one endpoint are one port going away.
                gone.dedup();
                gone.into_iter()
                    .for_each(|id| l.emit(MidiDeviceEvent::Removed(id)));
            }
        }
    }
}

pub(crate) fn status(status: i32, what: &str) -> IoResult<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(IoError::Backend(format!("{what}: OSStatus {status}")))
    }
}

fn start() -> IoResult<Client> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("zonus-coremidi".into())
        .spawn(move || {
            let block = RcBlock::new(|n: NonNull<MIDINotification>| {
                if let Ok(c) = Client::get() {
                    c.notified(n);
                }
            });
            let mut client: MIDIClientRef = 0;
            // The MIDI server sometimes refuses a client for a moment (OSStatus -304, seen in about
            // one of twenty test processes started back to back); it accepts on a second try.
            let mut created = -1;
            for attempt in 0..3 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                created = unsafe {
                    MIDIClientCreateWithBlock(
                        &CFString::from_str("Zonus"),
                        NonNull::from(&mut client),
                        RcBlock::as_ptr(&block),
                    )
                };
                if created == 0 {
                    break;
                }
            }
            let mut port: MIDIPortRef = 0;
            let result = status(created, "MIDIClientCreateWithBlock").and_then(|()| {
                let made = unsafe {
                    MIDIOutputPortCreate(
                        client,
                        &CFString::from_str("Zonus out"),
                        NonNull::from(&mut port),
                    )
                };
                status(made, "MIDIOutputPortCreate")
            });
            let ok = result.is_ok();
            let _ = tx.send(result.map(|()| (client, port)));
            if ok {
                // CoreMIDI keeps its notification source on this run loop; it never runs dry.
                CFRunLoop::run();
            }
        })
        .map_err(|e| IoError::Backend(format!("CoreMIDI thread: {e}")))?;
    let (client, output_port) = rx
        .recv()
        .map_err(|_| IoError::Backend("CoreMIDI thread ended".into()))??;
    Ok(Client {
        client,
        output_port,
        ours: Mutex::default(),
        listeners: Mutex::default(),
    })
}
