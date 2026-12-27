//! The host clock (`zonus-audio-io`'s: QueryPerformanceCounter in nanoseconds), a timer on it, and
//! MMCSS for the thread that waits for it.

use std::sync::OnceLock;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
    TIMER_ALL_ACCESS,
};
use windows::core::{PCWSTR, w};

use super::sys::{Owned, win32};
use zonus_io_api::IoResult;

fn frequency() -> u64 {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: a valid out pointer; it cannot fail on Windows XP or later.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1) as u64
    })
}

/// Now, on the host clock. Real-time safe.
pub(crate) fn host_ns() -> u64 {
    let mut t = 0i64;
    // SAFETY: a valid out pointer.
    let _ = unsafe { QueryPerformanceCounter(&mut t) };
    let (t, f) = (t as u128, u128::from(frequency()));
    (t * 1_000_000_000 / f) as u64
}

/// Signals its handle once at a host time.
pub(crate) struct Timer(Owned);

impl Timer {
    pub fn new() -> IoResult<Self> {
        // The high resolution (about half a millisecond) came with Windows 10 1803; without it a
        // timer is as coarse as the system's tick.
        // SAFETY: no name and no attributes; the handle is owned by the result.
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
        };
        Ok(Self(Owned::new(win32(timer, "a timer")?)))
    }

    pub fn handle(&self) -> HANDLE {
        self.0.handle()
    }

    /// Signals after `ns` from now, replacing an earlier time.
    pub fn set(&self, ns: u64) -> IoResult<()> {
        // Negative is relative, in units of 100 ns; 0 would be a date long past.
        let due = -((ns / 100).max(1) as i64);
        // SAFETY: our own timer and a valid pointer; no completion routine.
        win32(
            unsafe { SetWaitableTimer(self.handle(), &due, 0, None, None, false) },
            "set a timer",
        )
    }
}

/// The calling thread in the MMCSS "Pro Audio" class until this is dropped on the same thread.
pub(crate) struct ProAudio(Option<HANDLE>);

impl ProAudio {
    /// Where the service refuses, the thread stays as it is: late now and then, but working.
    pub fn join() -> Self {
        let mut index = 0u32;
        // SAFETY: a valid task name and out pointer.
        Self(unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }.ok())
    }
}

impl Drop for ProAudio {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            // SAFETY: the handle AvSetMmThreadCharacteristicsW gave this thread.
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}
