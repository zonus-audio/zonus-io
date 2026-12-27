//! Ports that come and go. WinMM announces nothing, so the device notifications of Windows say
//! when to compare its list with the last one; WinMM's own list follows a moment later, so it is
//! looked at a few times.

use std::ffi::c_void;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
    CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
    CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
    CM_Register_Notification, CM_Unregister_Notification, CR_SUCCESS, HCMNOTIFICATION,
};
use zonus_io_api::{MidiDeviceEvent, MidiEventHandler, MidiPortId, MidiPortInfo};

use super::ports;

/// When to look after a device came or went, each counted from the look before.
const LOOKS: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(400),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];
/// How often to look where Windows would not register us.
const POLL: Duration = Duration::from_secs(2);

/// Whom to tell, and the ports open now.
#[derive(Default)]
pub(crate) struct Listeners {
    handler: Mutex<Option<Arc<MidiEventHandler>>>,
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    next: u64,
    ports: Vec<(u64, MidiPortId)>,
}

/// An open port's entry, gone when dropped.
pub(crate) struct Tracked {
    listeners: Arc<Listeners>,
    token: u64,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let mut open = self.listeners.open.lock().unwrap();
        open.ports.retain(|(token, _)| *token != self.token);
    }
}

impl Listeners {
    pub fn set_handler(&self, handler: MidiEventHandler) {
        *self.handler.lock().unwrap() = Some(Arc::new(handler));
    }

    pub fn track(self: &Arc<Self>, id: &MidiPortId) -> Tracked {
        let mut open = self.open.lock().unwrap();
        let token = open.next;
        open.next += 1;
        open.ports.push((token, id.clone()));
        Tracked {
            listeners: self.clone(),
            token,
        }
    }

    fn emit(&self, event: MidiDeviceEvent) {
        let handler = self.handler.lock().unwrap().clone();
        if let Some(h) = handler {
            h(event);
        }
    }

    /// Tells what changed since `last`.
    fn compare(&self, last: &mut Vec<MidiPortInfo>) {
        let now = ports::all();
        if now == *last {
            return;
        }
        *last = now;
        let mut gone: Vec<MidiPortId> = Vec::new();
        self.open.lock().unwrap().ports.retain(|(_, id)| {
            let here = last.iter().any(|p| p.id == *id);
            if !here && !gone.contains(id) {
                gone.push(id.clone());
            }
            here
        });
        for id in gone {
            self.emit(MidiDeviceEvent::Removed(id));
        }
        self.emit(MidiDeviceEvent::ListChanged);
    }
}

enum Signal {
    Devices,
    Stop,
}

/// The watching thread, for as long as the backend lives.
pub(crate) struct Watcher {
    stop: Sender<Signal>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.stop.send(Signal::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub(crate) fn start(listeners: Arc<Listeners>) -> Option<Watcher> {
    let (stop, signals) = channel();
    let devices = stop.clone();
    // Read here, so that a device plugged in right after this call is a change.
    let last = ports::all();
    let thread = std::thread::Builder::new()
        .name("zonus-midi-watch".into())
        .spawn(move || watch(&listeners, last, &signals, devices))
        .ok()?;
    Some(Watcher {
        stop,
        thread: Some(thread),
    })
}

fn watch(
    listeners: &Listeners,
    mut last: Vec<MidiPortInfo>,
    signals: &Receiver<Signal>,
    devices: Sender<Signal>,
) {
    let registration = Registration::new(devices);
    let mut looks = LOOKS.iter();
    loop {
        let wait = looks.next().copied();
        let signal = match wait.or_else(|| registration.is_none().then_some(POLL)) {
            Some(wait) => signals.recv_timeout(wait),
            None => signals.recv().map_err(RecvTimeoutError::from),
        };
        match signal {
            Ok(Signal::Devices) => looks = LOOKS.iter(),
            Err(RecvTimeoutError::Timeout) => listeners.compare(&mut last),
            Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Windows tells `sender` of every device interface that comes or goes. All classes, not only
/// audio: Bluetooth and virtual ports do not agree on one.
struct Registration {
    handle: HCMNOTIFICATION,
    sender: *mut Sender<Signal>,
}

impl Registration {
    fn new(sender: Sender<Signal>) -> Option<Self> {
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            ..Default::default()
        };
        let sender = Box::into_raw(Box::new(sender));
        let mut handle = HCMNOTIFICATION::default();
        // SAFETY: a valid filter and out pointer; the context lives until it is unregistered.
        let registered = unsafe {
            CM_Register_Notification(
                &filter,
                Some(sender.cast::<c_void>().cast_const()),
                Some(notified),
                &mut handle,
            )
        };
        if registered != CR_SUCCESS {
            // SAFETY: from `Box::into_raw` above, and nobody else has it.
            drop(unsafe { Box::from_raw(sender) });
            return None;
        }
        Some(Self { handle, sender })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: our registration; the call waits for a callback still running, after which
        // nobody has the sender.
        unsafe {
            let _ = CM_Unregister_Notification(self.handle);
            drop(Box::from_raw(self.sender));
        }
    }
}

unsafe extern "system" fn notified(
    _registration: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL
        || action == CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL
    {
        // SAFETY: the sender `Registration` keeps; sending needs no exclusive access.
        let _ = unsafe { &*context.cast::<Sender<Signal>>() }.send(Signal::Devices);
    }
    0
}
