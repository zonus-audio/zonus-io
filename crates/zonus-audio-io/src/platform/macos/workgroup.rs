//! The device's audio workgroup (macOS 11+), joined from the IOProc thread.
//!
//! On Apple silicon the scheduler places real-time work by workgroup: a thread that is in the
//! device's workgroup is scheduled against the device's deadline. libSystem exports the calls;
//! `os/workgroup_object.h` documents `os_workgroup_join` as real-time safe.
//!
//! Measured on macOS 26 (2026-10-20): the HAL has already put its IO thread in a workgroup, and
//! the IOProc's join returns `EALREADY` (37), while an ordinary thread joins the same device
//! workgroup with 0. Apple documents that the HAL joins the IO thread to the device's workgroup
//! itself; the headers do not say so. The IOProc still asks, so that a system that did not would
//! get the join; a join it makes is never left, because the thread is the HAL's and belongs in
//! that workgroup for as long as it does the device's IO.

use std::ffi::{c_int, c_void};

use objc2_core_audio::{AudioObjectID, kAudioDevicePropertyIOThreadOSWorkgroup};

use super::property::{self, global};

/// `os_workgroup_join_token_opaque_s` on 64-bit: a signature and 36 opaque bytes.
#[repr(C)]
pub(crate) struct JoinToken {
    sig: u32,
    opaque: [u8; 36],
}

impl JoinToken {
    pub const fn new() -> Self {
        Self {
            sig: 0,
            opaque: [0; 36],
        }
    }
}

unsafe extern "C" {
    fn os_workgroup_join(wg: *mut c_void, token_out: *mut JoinToken) -> c_int;
    fn os_workgroup_leave(wg: *mut c_void, token: *mut JoinToken);
    fn os_release(object: *mut c_void);
}

/// A retained `os_workgroup_t`, or none where the device has none.
pub(crate) struct Workgroup(*mut c_void);

// SAFETY: an os_workgroup_t is a thread-safe OS object; this is only a retained reference to it,
// and joining it from several threads at once is what it is for.
unsafe impl Send for Workgroup {}
unsafe impl Sync for Workgroup {}

impl Workgroup {
    pub fn of(device: AudioObjectID) -> Self {
        let raw = property::get::<usize>(device, global(kAudioDevicePropertyIOThreadOSWorkgroup))
            .unwrap_or(0);
        Self(raw as *mut c_void)
    }

    /// Joins the calling thread. Returns 0, or the errno `os_workgroup_join` reported
    /// (`EALREADY`: the thread is in a workgroup this one does not nest with; `EINVAL`:
    /// cancelled). `None` when there is no workgroup to join.
    pub fn join(&self, token: &mut JoinToken) -> Option<i32> {
        (!self.0.is_null()).then(|| unsafe { os_workgroup_join(self.0, token) })
    }

    /// Leaves what `join` joined with `token`, on the thread that joined.
    pub fn leave(&self, token: &mut JoinToken) {
        if !self.0.is_null() {
            unsafe { os_workgroup_leave(self.0, token) }
        }
    }
}

impl Drop for Workgroup {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { os_release(self.0) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::macos::enumerate::{Side, default_device};

    #[test]
    fn an_ordinary_thread_can_join_and_leave_the_device_workgroup() {
        let device = default_device(Side::Output).expect("a default output");
        let wg = Workgroup::of(device);
        let mut token = JoinToken::new();
        let status = std::thread::spawn(move || {
            let status = wg.join(&mut token);
            if status == Some(0) {
                wg.leave(&mut token);
            }
            status
        })
        .join()
        .unwrap();
        println!("os_workgroup_join from a plain thread -> {status:?}");
        assert_eq!(status, Some(0), "the device workgroup is joinable");
    }
}
