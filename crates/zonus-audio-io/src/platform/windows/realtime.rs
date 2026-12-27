//! The host clock and MMCSS.
//!
//! The host clock is QueryPerformanceCounter in nanoseconds, the clock WASAPI's own capture
//! timestamps and Windows MIDI use. A stream's thread runs in the MMCSS "Pro Audio" class, and so
//! does any thread a client joins to the stream's [`RealtimeContext`].

use std::sync::OnceLock;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AVRT_PRIORITY_HIGH, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority,
};
use windows::core::w;
use zonus_io_api::{RealtimeContext, RealtimeMembership};

fn frequency() -> u64 {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: a valid out pointer; it cannot fail on Windows XP or later.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1) as u64
    })
}

/// Now, on the host clock. Real-time safe (no allocation, no lock once the frequency is read,
/// which the stream does before its first block).
pub(crate) fn host_ns() -> u64 {
    let mut t = 0i64;
    // SAFETY: a valid out pointer.
    let _ = unsafe { QueryPerformanceCounter(&mut t) };
    let (t, f) = (t as u128, frequency() as u128);
    (t * 1_000_000_000 / f) as u64
}

/// The calling thread in the MMCSS "Pro Audio" class at high priority, until the returned guard
/// is dropped on the same thread. Err when the service refused (it is off, or the thread is in a
/// class already).
pub(crate) fn join_pro_audio() -> Result<Mmcss, String> {
    let _ = frequency();
    let mut index = 0u32;
    // SAFETY: a valid task name and out pointer.
    let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }
        .map_err(|e| format!("MMCSS \"Pro Audio\": {e}"))?;
    // SAFETY: the handle just returned.
    let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) };
    Ok(Mmcss(handle))
}

/// A thread's MMCSS membership; reverted when dropped.
pub(crate) struct Mmcss(HANDLE);

impl Drop for Mmcss {
    fn drop(&mut self) {
        // SAFETY: the handle AvSetMmThreadCharacteristicsW gave this thread.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// What a stream gives a client's threads: the same MMCSS class as its own.
pub(crate) struct ProAudio;

impl RealtimeContext for ProAudio {
    fn join_current_thread(&self) -> Result<RealtimeMembership, String> {
        let guard = join_pro_audio()?;
        Ok(RealtimeMembership::new(move || drop(guard)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_clock_moves_forward_in_nanoseconds() {
        let a = host_ns();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = host_ns();
        assert!(b > a);
        let elapsed = b - a;
        assert!(
            (15_000_000..1_000_000_000).contains(&elapsed),
            "20 ms slept, {elapsed} ns measured"
        );
    }

    #[test]
    fn a_thread_joins_and_leaves_pro_audio() {
        let membership = ProAudio.join_current_thread();
        // The service runs on every desktop Windows; a stripped container may lack it.
        if let Err(e) = &membership {
            eprintln!("skipped: {e}");
            return;
        }
        drop(membership);
        // Joining again after leaving works: the class was left.
        assert!(ProAudio.join_current_thread().is_ok());
    }
}
