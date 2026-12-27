//! Windows: WASAPI (P7's agreed `wasapi` 0.26 and `windows` 0.62), shared and exclusive,
//! event-driven, hot-plug through `IMMNotificationClient`, the stream's thread in MMCSS
//! "Pro Audio". ASIO is in [`asio`].
//!
//! WASAPI's objects belong to the COM apartment that made them, so nothing COM crosses a thread
//! here: the device list is read on a short-lived MTA thread of its own (the caller may be the GUI
//! thread, which is STA), a stream's client lives on the stream's thread, and the notifications
//! are registered on a watcher thread that lives as long as the backend.
//!
//! # Measured
//!
//! Not yet on hardware beyond the development machine's own endpoints; the hand checks
//! (loopback, unplug and replug, a rate changed in the Sound control panel) are open.

mod asio;
mod enumerate;
mod format;
mod realtime;
mod stream;

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use wasapi::{DeviceEnumerator, DeviceEventCallbacks, DeviceState, Direction, Role};
use zonus_io_api::{
    AudioBackend, AudioCallback, AudioStream, BackendKind, DeviceEvent, DeviceEventHandler,
    DeviceId, DeviceInfo, IoError, IoResult, StreamConfig,
};

pub use asio::{AsioBackend, AsioStream};
pub use stream::WasapiStream;

pub(crate) type Events = Arc<Mutex<Option<Arc<DeviceEventHandler>>>>;

pub(crate) fn emit(events: &Events, event: DeviceEvent) {
    let handler = events.lock().unwrap().clone();
    if let Some(h) = handler {
        h(event);
    }
}

/// `f` on a fresh thread in the multithreaded apartment, its result handed back.
fn on_mta<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> IoResult<T> {
    std::thread::Builder::new()
        .name("zonus-wasapi-com".into())
        .spawn(move || {
            let _ = wasapi::initialize_mta();
            f()
        })
        .map_err(|e| IoError::Backend(format!("a COM thread: {e}")))?
        .join()
        .map_err(|_| IoError::Backend("a COM thread panicked".into()))
}

/// The notification registration, on a thread of its own until the backend goes.
struct Watcher {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // Dropping the only sender ends the thread's wait.
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch(events: Events) -> Option<Watcher> {
    let (stop_tx, stop_rx) = channel::<()>();
    let thread = std::thread::Builder::new()
        .name("zonus-wasapi-watch".into())
        .spawn(move || {
            let _ = wasapi::initialize_mta();
            let Ok(enumerator) = DeviceEnumerator::new() else {
                return;
            };
            let mut callbacks = DeviceEventCallbacks::new();
            let (e1, e2, e3, e4) = (events.clone(), events.clone(), events.clone(), events);
            callbacks.set_device_added_callback(move |_| emit(&e1, DeviceEvent::ListChanged));
            callbacks.set_device_removed_callback(move |id| removed(&e2, &id));
            callbacks.set_device_state_callback(move |id, state| {
                if state == DeviceState::Active {
                    emit(&e3, DeviceEvent::ListChanged);
                } else {
                    removed(&e3, &id);
                }
            });
            callbacks.set_default_device_callback(move |direction, role, _| {
                if role == Role::Console {
                    emit(
                        &e4,
                        DeviceEvent::DefaultChanged {
                            input: direction == Direction::Capture,
                        },
                    );
                }
            });
            let Ok(_registration) = enumerator.register_notification_callback(callbacks) else {
                return;
            };
            // Until the backend is dropped (the sender goes, and recv says so).
            let _ = stop_rx.recv();
        })
        .ok()?;
    Some(Watcher {
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

/// An endpoint gone: both its devices, and the list.
fn removed(events: &Events, endpoint: &str) {
    emit(events, DeviceEvent::Removed(DeviceId(endpoint.to_string())));
    emit(
        events,
        DeviceEvent::Removed(enumerate::exclusive_id(endpoint)),
    );
    emit(events, DeviceEvent::ListChanged);
}

/// The WASAPI backend, shared or exclusive. Always there on Windows, though a machine may have no
/// endpoint.
pub struct WasapiBackend {
    kind: BackendKind,
    events: Events,
    watcher: Mutex<Option<Watcher>>,
}

impl WasapiBackend {
    /// Shared mode: the endpoints through the Windows mixer.
    pub fn new() -> Self {
        Self::of(BackendKind::Wasapi)
    }

    /// Exclusive mode: the endpoints that open exclusively.
    pub fn exclusive() -> Self {
        Self::of(BackendKind::WasapiExclusive)
    }

    fn of(kind: BackendKind) -> Self {
        Self {
            kind,
            events: Arc::default(),
            watcher: Mutex::new(None),
        }
    }

    /// [`AudioBackend::open`] with the concrete stream.
    pub fn open_stream(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<WasapiStream> {
        let info = self
            .devices()?
            .into_iter()
            .find(|d| d.id == *device)
            .ok_or_else(|| IoError::NotFound(format!("WASAPI device {:?}", device.0)))?;
        stream::open(&info, config, callback, self.events.clone())
    }
}

impl Default for WasapiBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for WasapiBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn devices(&self) -> IoResult<Vec<DeviceInfo>> {
        let kind = self.kind;
        on_mta(move || {
            let mut list = enumerate::device_infos();
            list.retain(|d| d.backend == kind);
            list
        })
    }

    fn open(
        &self,
        device: &DeviceId,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
    ) -> IoResult<Box<dyn AudioStream>> {
        Ok(Box::new(self.open_stream(device, config, callback)?))
    }

    /// Hot-plug and default changes from the first handler on; a stream reports its own device's
    /// loss (`Removed`, `RateChanged`, `Failed`) as well.
    fn set_event_handler(&self, handler: DeviceEventHandler) {
        *self.events.lock().unwrap() = Some(Arc::new(handler));
        let mut watcher = self.watcher.lock().unwrap();
        if watcher.is_none() {
            *watcher = watch(self.events.clone());
        }
    }
}

/// The audio backends of this OS, the preferred first: ASIO, then WASAPI
/// shared, then WASAPI exclusive.
pub fn backends() -> Vec<Box<dyn AudioBackend>> {
    vec![
        Box::new(AsioBackend::new()),
        Box::new(WasapiBackend::new()),
        Box::new(WasapiBackend::exclusive()),
    ]
}
