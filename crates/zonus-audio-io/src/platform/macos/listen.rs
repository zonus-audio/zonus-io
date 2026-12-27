//! HAL property listeners that cannot outlive what they call.
//!
//! The HAL calls a listener on its own notification thread with a client-data pointer, and gives no
//! guarantee that a call already under way has finished when `AudioObjectRemovePropertyListener`
//! returns. So the pointer handed to the HAL is not a pointer: it is a token, looked up in a
//! registry on every notification. Dropping a [`Listener`] removes its token first, and a late
//! notification finds nothing and returns.

use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use objc2_core_audio::{
    AudioObjectAddPropertyListener, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectRemovePropertyListener,
};
use zonus_io_api::IoResult;

use super::property;

type Callback = Arc<dyn Fn(AudioObjectID, &[AudioObjectPropertyAddress]) + Send + Sync>;

fn registry() -> &'static Mutex<HashMap<usize, Callback>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Callback>>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}

static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);

unsafe extern "C-unwind" fn notify(
    object: AudioObjectID,
    count: u32,
    addresses: NonNull<AudioObjectPropertyAddress>,
    client: *mut c_void,
) -> i32 {
    let callback = registry()
        .lock()
        .ok()
        .and_then(|r| r.get(&(client as usize)).cloned());
    if let Some(callback) = callback {
        // SAFETY: the HAL passes `count` addresses.
        let addresses = unsafe { std::slice::from_raw_parts(addresses.as_ptr(), count as usize) };
        // A panic must not unwind into the HAL's thread.
        let _ = catch_unwind(AssertUnwindSafe(|| callback(object, addresses)));
    }
    0
}

/// Listens to some properties of one HAL object until dropped.
pub(crate) struct Listener {
    object: AudioObjectID,
    addresses: Vec<AudioObjectPropertyAddress>,
    token: usize,
}

impl Listener {
    pub fn new(
        object: AudioObjectID,
        addresses: &[AudioObjectPropertyAddress],
        callback: impl Fn(AudioObjectID, &[AudioObjectPropertyAddress]) + Send + Sync + 'static,
    ) -> IoResult<Self> {
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        registry().lock().unwrap().insert(token, Arc::new(callback));
        let mut listener = Self {
            object,
            addresses: Vec::new(),
            token,
        };
        for addr in addresses {
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    object,
                    NonNull::from(addr),
                    Some(notify),
                    token as *mut c_void,
                )
            };
            property::check(status, "listen to", addr)?;
            listener.addresses.push(*addr);
        }
        Ok(listener)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        registry().lock().unwrap().remove(&self.token);
        for addr in &self.addresses {
            unsafe {
                AudioObjectRemovePropertyListener(
                    self.object,
                    NonNull::from(addr),
                    Some(notify),
                    self.token as *mut c_void,
                );
            }
        }
    }
}
