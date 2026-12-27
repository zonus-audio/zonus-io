//! The Linux host clock: CLOCK_MONOTONIC_RAW in nanoseconds, the clock jackd2 itself keeps
//! (`jack_get_time` read 0 µs from it, and 173 s from CLOCK_MONOTONIC, in the Docker VM on
//! 2026-10-20). JACK's own estimate of a cycle's start (`jack_get_cycle_times`) is not used: on the
//! dummy driver it jumped between "now" and 120 ms earlier from one cycle to the next. A JACK
//! block is stamped with this clock read as its callback starts, as CoreAudio's `inNow` is.
//! `zonus-audio-io` keeps the same clock (its own copy of these few lines; the crates share no code).

fn read(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out pointer; both clocks exist on every Linux this runs on.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Now, on the host clock. Real-time safe (vDSO).
pub(crate) fn host_ns() -> u64 {
    read(libc::CLOCK_MONOTONIC_RAW)
}
