//! A stream's real-time context for the client's own threads (`AudioStream::realtime_context`):
//! Apple's "Adding Parallel Real-Time Threads to Audio Workgroups". A thread that shares the IO
//! thread's work is given real-time (time-constraint) scheduling for the device's period, then
//! joins the device's audio workgroup, so that on Apple silicon the scheduler places it on the
//! performance cores and counts its work against the device's deadline.

use objc2_core_audio::{AudioConvertNanosToHostTime, AudioObjectID};
use std::sync::Arc;

use zonus_io_api::{ActiveConfig, RealtimeContext, RealtimeMembership};

use super::workgroup::{JoinToken, Workgroup};

/// `EALREADY` in `<sys/errno.h>`: the thread is in a workgroup already.
const EALREADY: i32 = 37;

pub(crate) struct MacRealtime {
    workgroup: Arc<Workgroup>,
    /// The device's period, in nanoseconds.
    period_ns: u64,
}

impl MacRealtime {
    pub(crate) fn new(device: AudioObjectID, config: &ActiveConfig) -> Self {
        let rate = f64::from(config.sample_rate.max(1));
        Self {
            workgroup: Arc::new(Workgroup::of(device)),
            period_ns: (f64::from(config.max_frames.max(1)) / rate * 1.0e9) as u64,
        }
    }
}

impl RealtimeContext for MacRealtime {
    fn join_current_thread(&self) -> Result<RealtimeMembership, String> {
        set_time_constraint(self.period_ns)?;
        // Boxed: the token stays where the join wrote it until the leave reads it.
        let mut token = Box::new(JoinToken::new());
        match self.workgroup.join(&mut token) {
            None | Some(EALREADY) => Ok(RealtimeMembership::none()),
            Some(0) => {
                let workgroup = Arc::clone(&self.workgroup);
                Ok(RealtimeMembership::new(move || workgroup.leave(&mut token)))
            }
            Some(e) => Err(format!("os_workgroup_join: errno {e}")),
        }
    }
}

/// Time-constraint scheduling for the calling thread: a period the device's, half of it to compute
/// in, all of it as the constraint, preemptible (Apple's values for an audio thread).
fn set_time_constraint(period_ns: u64) -> Result<(), String> {
    // SAFETY: a pure conversion (host time is mach absolute time).
    let to_abs =
        |ns: u64| unsafe { AudioConvertNanosToHostTime(ns) }.min(u64::from(u32::MAX)) as u32;
    let mut policy = libc::thread_time_constraint_policy {
        period: to_abs(period_ns),
        computation: to_abs(period_ns / 2),
        constraint: to_abs(period_ns),
        preemptible: 1,
    };
    // SAFETY: this thread's own port (no new right is made), a policy of the declared size.
    let status = unsafe {
        libc::thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            libc::THREAD_TIME_CONSTRAINT_POLICY as libc::thread_policy_flavor_t,
            (&mut policy as *mut libc::thread_time_constraint_policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(format!("thread_policy_set: kern_return {status}"))
    }
}
