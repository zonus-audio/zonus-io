//! A thread that waits, without polling, for JACK to say the server has gone.
//!
//! JACK's shutdown callback must be written like an async-signal handler: no allocation, no lock,
//! no event delivery. It only [`fire`](Signal::fire)s, which stores a flag and unparks this
//! thread; the thread then does the work on an ordinary thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{JoinHandle, Thread};

#[derive(Default)]
struct Flags {
    fired: AtomicBool,
    closing: AtomicBool,
}

/// What a JACK callback holds to fire the watch.
#[derive(Clone)]
pub(crate) struct Signal {
    flags: Arc<Flags>,
    thread: Thread,
}

impl Signal {
    /// An atomic store and a futex wake: nothing that allocates or locks.
    pub fn fire(&self) {
        self.flags.fired.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

pub(crate) struct Watch {
    signal: Signal,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    pub fn new(name: &str, on_fire: impl FnOnce() + Send + 'static) -> Self {
        let flags = Arc::new(Flags::default());
        let f = flags.clone();
        let handle = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                loop {
                    std::thread::park();
                    if f.closing.load(Ordering::Acquire) {
                        return;
                    }
                    if f.fired.load(Ordering::Acquire) {
                        on_fire();
                        return;
                    }
                }
            })
            .expect("spawn a watch thread");
        Self {
            signal: Signal {
                flags,
                thread: handle.thread().clone(),
            },
            thread: Some(handle),
        }
    }

    pub fn signal(&self) -> Signal {
        self.signal.clone()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.signal.flags.closing.store(true, Ordering::Release);
        self.signal.thread.unpark();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
