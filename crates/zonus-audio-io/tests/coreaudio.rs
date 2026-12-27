//! CoreAudio against this Mac's real devices (requirements A3, A4, A5, A9 of the P3 brief).
//!
//! These open the default output at its current rate and play silence, so they disturb nothing
//! else. The cable loopback (A1, A5) needs a person and a cable and is `#[ignore]`d.
#![cfg(target_os = "macos")]

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use zonus_audio_io::{CoreAudioBackend, WorkgroupJoin};
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, AudioStream, DeviceInfo, ProcessContext,
    StreamConfig,
};

/// The buffer size is a per-process setting of a device, so tests that open the same device run
/// one at a time.
fn device_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Counts blocks without allocating or locking, so it is itself real-time safe.
#[derive(Default)]
struct Counter {
    blocks: AtomicU64,
    xruns: AtomicU64,
    largest: AtomicU32,
    prepared: AtomicU32,
}

struct Silence(Arc<Counter>);

impl AudioCallback for Silence {
    fn prepare(&mut self, config: &ActiveConfig) {
        self.0.prepared.store(config.max_frames, Ordering::Relaxed);
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        ctx.clear_outputs();
        self.0.blocks.fetch_add(1, Ordering::Relaxed);
        self.0
            .xruns
            .fetch_add(u64::from(ctx.xrun), Ordering::Relaxed);
        self.0
            .largest
            .fetch_max(ctx.frames() as u32, Ordering::Relaxed);
    }
}

fn default_output(backend: &CoreAudioBackend) -> DeviceInfo {
    backend
        .devices()
        .unwrap()
        .into_iter()
        .find(|d| d.is_default_output)
        .expect("this Mac has a default output device")
}

fn wait_for(counter: &Counter, blocks: u64) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if counter.blocks.load(Ordering::Relaxed) >= blocks {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn output_config(dev: &DeviceInfo, frames: u32) -> StreamConfig {
    StreamConfig {
        sample_rate: dev.default_sample_rate,
        buffer_frames: frames,
        input_channels: vec![],
        output_channels: (0..dev.outputs.len().min(2) as u32).collect(),
    }
}

#[test]
fn every_device_enumerates_with_its_channels_rates_and_latency() {
    let backend = CoreAudioBackend::new().unwrap();
    let devices = backend.devices().unwrap();
    assert!(!devices.is_empty(), "the HAL lists no device");
    for d in &devices {
        let names = |c: &[zonus_io_api::ChannelInfo]| {
            c.iter()
                .map(|c| c.name.clone().unwrap_or_else(|| "-".into()))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let latency = backend.reported_latency(&d.id).unwrap();
        println!(
            "{:?} {:?}\n  in  {} [{}]\n  out {} [{}]\n  rates {:?} (now {}), buffers {:?} (now {})\n  \
             default in {} out {}, duplex {}, reported latency in {} out {} frames",
            d.name,
            d.id.0,
            d.inputs.len(),
            names(&d.inputs),
            d.outputs.len(),
            names(&d.outputs),
            d.sample_rates,
            d.default_sample_rate,
            d.buffer_sizes,
            d.default_buffer_frames,
            d.is_default_input,
            d.is_default_output,
            d.supports_duplex,
            latency.input_frames,
            latency.output_frames
        );
        assert!(!d.id.0.is_empty(), "{:?} has no UID", d.name);
        assert!(
            d.sample_rates.contains(&d.default_sample_rate),
            "{:?}: current rate {} not among {:?}",
            d.name,
            d.default_sample_rate,
            d.sample_rates
        );
        assert!(
            d.buffer_sizes.contains(d.default_buffer_frames),
            "{:?}: current buffer {} outside {:?}",
            d.name,
            d.default_buffer_frames,
            d.buffer_sizes
        );
    }
    assert_eq!(
        devices.iter().filter(|d| d.is_default_output).count(),
        1,
        "exactly one default output"
    );
}

#[test]
fn the_default_output_opens_at_each_buffer_size_and_runs() {
    let _one_at_a_time = device_lock();
    let backend = CoreAudioBackend::new().unwrap();
    let dev = default_output(&backend);
    for frames in [32u32, 64, 128, 256, 512] {
        if !dev.buffer_sizes.contains(frames) {
            println!(
                "{:?}: {frames} outside {:?}, skipped",
                dev.name, dev.buffer_sizes
            );
            continue;
        }
        let counter = Arc::new(Counter::default());
        let mut stream = backend
            .open(
                &dev.id,
                &output_config(&dev, frames),
                Box::new(Silence(counter.clone())),
            )
            .unwrap();
        let active = stream.config();
        stream.start().unwrap();
        let ran = wait_for(&counter, 20);
        stream.stop();
        let blocks = counter.blocks.load(Ordering::Relaxed);
        let largest = counter.largest.load(Ordering::Relaxed);
        println!(
            "{:?} @ {frames}: active max_frames {}, prepared {}, largest block {largest}, \
             {blocks} blocks, {} xruns, latency in {} out {}",
            dev.name,
            active.max_frames,
            counter.prepared.load(Ordering::Relaxed),
            counter.xruns.load(Ordering::Relaxed),
            active.latency.input_frames,
            active.latency.output_frames
        );
        assert!(ran, "{frames}: only {blocks} blocks in 3 s");
        assert_eq!(active.max_frames, frames, "the device took another size");
        assert!(
            active.latency.output_frames >= active.max_frames,
            "the output latency {} leaves out the {} frame buffer",
            active.latency.output_frames,
            active.max_frames
        );
        assert!(
            largest <= active.max_frames,
            "a block of {largest} > {}",
            active.max_frames
        );
        let after = counter.blocks.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            counter.blocks.load(Ordering::Relaxed),
            after,
            "a callback after stop() returned"
        );
    }
}

#[test]
fn the_io_thread_is_in_the_device_workgroup() {
    let _one_at_a_time = device_lock();
    let backend = CoreAudioBackend::new().unwrap();
    let dev = default_output(&backend);
    let counter = Arc::new(Counter::default());
    let mut stream = backend
        .open_stream(
            &dev.id,
            &output_config(&dev, 256),
            Box::new(Silence(counter.clone())),
        )
        .unwrap();
    assert_eq!(stream.workgroup_join(), WorkgroupJoin::NotTried);
    stream.start().unwrap();
    assert!(wait_for(&counter, 5));
    let join = stream.workgroup_join();
    println!(
        "{:?}: os_workgroup_join on the IO thread -> {join:?}",
        dev.name
    );
    assert!(
        matches!(join, WorkgroupJoin::Joined | WorkgroupJoin::AlreadyMember),
        "the IO thread is in no workgroup: {join:?}"
    );
}

/// The calling thread's time-constraint policy, as the kernel holds it: (period, computation),
/// in host time; none when it has none of its own (`get_default`).
fn time_constraint_of_this_thread() -> Option<(u32, u32)> {
    let mut policy = libc::thread_time_constraint_policy {
        period: 0,
        computation: 0,
        constraint: 0,
        preemptible: 0,
    };
    let mut count = libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT;
    let mut get_default: libc::boolean_t = 0;
    // SAFETY: this thread's own port and out-pointers of the declared size.
    let status = unsafe {
        libc::thread_policy_get(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            libc::THREAD_TIME_CONSTRAINT_POLICY as libc::thread_policy_flavor_t,
            (&mut policy as *mut libc::thread_time_constraint_policy).cast(),
            &mut count,
            &mut get_default,
        )
    };
    (status == 0 && get_default == 0).then_some((policy.period, policy.computation))
}

#[test]
fn a_client_thread_joins_the_streams_real_time_context() {
    let _one_at_a_time = device_lock();
    let backend = CoreAudioBackend::new().unwrap();
    let dev = default_output(&backend);
    let counter = Arc::new(Counter::default());
    let mut stream = backend
        .open_stream(
            &dev.id,
            &output_config(&dev, 256),
            Box::new(Silence(counter.clone())),
        )
        .unwrap();
    stream.start().unwrap();
    assert!(wait_for(&counter, 5));
    let context = stream.realtime_context().expect("CoreAudio offers one");
    let config = stream.config();
    let (before, joined, after) = std::thread::spawn(move || {
        let before = time_constraint_of_this_thread();
        let joined = context.join_current_thread().map(|m| format!("{m:?}"));
        (before, joined, time_constraint_of_this_thread())
    })
    .join()
    .unwrap();
    println!(
        "{:?} at {} frames: before {before:?}, join {joined:?}, after {after:?}",
        dev.name, config.max_frames
    );
    assert_eq!(
        before, None,
        "a new thread has no time constraint of its own"
    );
    assert_eq!(
        joined.as_deref(),
        Ok("RealtimeMembership"),
        "the workgroup joined (and left as the membership dropped, before the thread ended)"
    );
    let period_ns = f64::from(config.max_frames) / f64::from(config.sample_rate) * 1.0e9;
    // SAFETY: a pure conversion.
    let want = unsafe { objc2_core_audio::AudioConvertNanosToHostTime(period_ns as u64) } as u32;
    let (period, computation) = after.expect("a time constraint after the join");
    assert!(
        period.abs_diff(want) <= 1 && computation.abs_diff(want / 2) <= 1,
        "the device's period ({want} host ticks) and half of it: got {period}, {computation}"
    );
}

/// Allocates in `process`, on purpose.
struct Allocates(Arc<Counter>);

impl AudioCallback for Allocates {
    fn prepare(&mut self, _: &ActiveConfig) {}
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        ctx.clear_outputs();
        std::hint::black_box(Vec::<u8>::with_capacity(16));
        self.0.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Proves the `rtsan` check is live: under `--features rtsan` with `RTSAN_ENABLE=1` this test is
/// ignored, and run with `--ignored` it must abort with `unsafe-library-call` on `malloc` from the
/// IOProc. Without the feature it is an ordinary run of a badly behaved callback.
#[test]
#[cfg_attr(
    feature = "rtsan",
    ignore = "aborts by design under rtsan; run with --ignored"
)]
fn an_allocating_callback_is_what_rtsan_catches() {
    let _one_at_a_time = device_lock();
    let backend = CoreAudioBackend::new().unwrap();
    let dev = default_output(&backend);
    let counter = Arc::new(Counter::default());
    let mut stream = backend
        .open(
            &dev.id,
            &output_config(&dev, 256),
            Box::new(Allocates(counter.clone())),
        )
        .unwrap();
    stream.start().unwrap();
    assert!(wait_for(&counter, 3));
}
