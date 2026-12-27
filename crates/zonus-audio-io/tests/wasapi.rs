//! WASAPI against this machine's own endpoints: the list, a shared stream on the default output
//! and on the default input, an exclusive stream where the output takes one, stop and start, and
//! the configurations every backend refuses. Each test says so and passes where the machine has no
//! such endpoint (a CI runner).
#![cfg(target_os = "windows")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use zonus_audio_io::WasapiBackend;
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, BackendKind, DeviceInfo, IoError, ProcessContext,
    StreamConfig,
};

#[derive(Default)]
struct Tally {
    frames: AtomicU64,
    blocks: AtomicU64,
    too_large: AtomicBool,
    clock_backwards: AtomicBool,
    last_host: AtomicU64,
    max_frames: AtomicU64,
}

/// Counts what it is given and plays a quiet 440 Hz tone, so a person at the machine hears it.
struct Counter(Arc<Tally>, f32, f32);

impl AudioCallback for Counter {
    fn prepare(&mut self, config: &ActiveConfig) {
        self.0
            .max_frames
            .store(u64::from(config.max_frames), Ordering::Relaxed);
        self.2 = config.sample_rate as f32;
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let t = &self.0;
        let frames = ctx.frames();
        if frames as u64 > t.max_frames.load(Ordering::Relaxed) {
            t.too_large.store(true, Ordering::Relaxed);
        }
        if ctx.host_time_ns < t.last_host.swap(ctx.host_time_ns, Ordering::Relaxed) {
            t.clock_backwards.store(true, Ordering::Relaxed);
        }
        t.frames.fetch_add(frames as u64, Ordering::Relaxed);
        t.blocks.fetch_add(1, Ordering::Relaxed);
        let step = 440.0 * std::f32::consts::TAU / self.2;
        for c in 0..ctx.output_count() {
            let mut phase = self.1;
            for s in ctx.output(c) {
                *s = 0.05 * phase.sin();
                phase += step;
            }
        }
        self.1 = (self.1 + step * frames as f32) % std::f32::consts::TAU;
    }
}

/// Every device of both drivers: the shared ones, then the exclusive ones.
fn devices() -> Vec<DeviceInfo> {
    let mut list = WasapiBackend::new().devices().expect("the endpoint list");
    list.extend(
        WasapiBackend::exclusive()
            .devices()
            .expect("the exclusive list"),
    );
    list
}

/// The driver a device of [`devices`] belongs to.
fn backend_of(device: &DeviceInfo) -> WasapiBackend {
    if device.backend == BackendKind::WasapiExclusive {
        WasapiBackend::exclusive()
    } else {
        WasapiBackend::new()
    }
}

/// Runs `device` for `ms` and returns what the callback saw.
fn run(device: &DeviceInfo, config: StreamConfig, ms: u64) -> (Arc<Tally>, ActiveConfig) {
    let tally = Arc::new(Tally::default());
    let backend = backend_of(device);
    let mut stream = backend
        .open(
            &device.id,
            &config,
            Box::new(Counter(tally.clone(), 0.0, 48_000.0)),
        )
        .unwrap_or_else(|e| panic!("{}: {e}", device.name));
    let active = stream.config();
    stream.start().expect("start");
    std::thread::sleep(Duration::from_millis(ms));
    stream.stop();
    (tally, active)
}

fn config_for(device: &DeviceInfo, frames: u32) -> StreamConfig {
    StreamConfig {
        sample_rate: device.default_sample_rate,
        buffer_frames: frames,
        input_channels: (0..device.inputs.len() as u32).collect(),
        output_channels: (0..device.outputs.len() as u32).collect(),
    }
}

/// The frames a stream should run in `ms` at `rate`, give or take its start and one buffer.
fn plausible(frames: u64, rate: u32, ms: u64) -> bool {
    let expected = u64::from(rate) * ms / 1000;
    frames > expected / 2 && frames < expected * 3 / 2
}

#[test]
fn the_endpoints_are_listed_with_their_shared_and_exclusive_devices() {
    let list = devices();
    for d in &list {
        println!(
            "{:?} in {} out {} rates {:?} buffers {:?} (default {}){}{}",
            d.name,
            d.inputs.len(),
            d.outputs.len(),
            d.sample_rates,
            d.buffer_sizes,
            d.default_buffer_frames,
            if d.is_default_output {
                ", default out"
            } else {
                ""
            },
            if d.is_default_input {
                ", default in"
            } else {
                ""
            },
        );
        assert_eq!(
            d.backend,
            if d.id.0.starts_with("exclusive:") {
                BackendKind::WasapiExclusive
            } else {
                BackendKind::Wasapi
            }
        );
        assert!(d.inputs.is_empty() != d.outputs.is_empty(), "one direction");
        assert!(!d.supports_duplex);
        assert!(d.sample_rates.contains(&d.default_sample_rate));
        assert!(d.buffer_sizes.contains(d.default_buffer_frames));
    }
    assert!(list.iter().filter(|d| d.is_default_output).count() <= 1);
    assert!(list.iter().filter(|d| d.is_default_input).count() <= 1);
}

#[test]
fn the_default_output_runs_shared_in_blocks_of_the_size_asked() {
    let Some(out) = devices().into_iter().find(|d| d.is_default_output) else {
        eprintln!("skipped: no output endpoint");
        return;
    };
    for frames in [64, 128, 256, 512, 1024] {
        let (t, active) = run(&out, config_for(&out, frames), 500);
        let total = t.frames.load(Ordering::Relaxed);
        println!(
            "{}: {frames} asked, {} blocks, {total} frames in 500 ms, latency out {}",
            out.name,
            t.blocks.load(Ordering::Relaxed),
            active.latency.output_frames
        );
        assert_eq!(active.max_frames, frames);
        assert!(
            !t.too_large.load(Ordering::Relaxed),
            "a block above max_frames"
        );
        assert!(
            !t.clock_backwards.load(Ordering::Relaxed),
            "the host clock went back"
        );
        assert!(plausible(total, active.sample_rate, 500), "{total} frames");
        assert_eq!(
            total,
            t.blocks.load(Ordering::Relaxed) * u64::from(frames),
            "every block is of the size asked"
        );
    }
}

#[test]
fn a_stream_stops_and_starts_again() {
    let Some(out) = devices().into_iter().find(|d| d.is_default_output) else {
        eprintln!("skipped: no output endpoint");
        return;
    };
    let tally = Arc::new(Tally::default());
    let backend = WasapiBackend::new();
    let mut stream = backend
        .open(
            &out.id,
            &config_for(&out, 256),
            Box::new(Counter(tally.clone(), 0.0, 48_000.0)),
        )
        .unwrap();
    stream.start().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    stream.stop();
    let after_stop = tally.frames.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        tally.frames.load(Ordering::Relaxed),
        after_stop,
        "no call after stop"
    );
    stream.start().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    drop(stream);
    assert!(
        tally.frames.load(Ordering::Relaxed) > after_stop,
        "ran again"
    );
}

#[test]
fn the_default_input_runs_shared() {
    let Some(input) = devices().into_iter().find(|d| d.is_default_input) else {
        eprintln!("skipped: no input endpoint");
        return;
    };
    let (t, active) = run(&input, config_for(&input, 256), 500);
    let total = t.frames.load(Ordering::Relaxed);
    println!(
        "{}: {} blocks, {total} frames in 500 ms, latency in {}",
        input.name,
        t.blocks.load(Ordering::Relaxed),
        active.latency.input_frames
    );
    assert!(!t.too_large.load(Ordering::Relaxed));
    assert!(plausible(total, active.sample_rate, 500), "{total} frames");
}

#[test]
fn an_output_runs_exclusive_where_one_takes_it() {
    let list = devices();
    let Some(out) = list
        .iter()
        .find(|d| d.id.0.starts_with("exclusive:") && !d.outputs.is_empty())
    else {
        eprintln!("skipped: no output takes exclusive mode");
        return;
    };
    let frames = out.default_buffer_frames;
    let backend = WasapiBackend::exclusive();
    let tally = Arc::new(Tally::default());
    let opened = backend.open(
        &out.id,
        &config_for(out, frames),
        Box::new(Counter(tally.clone(), 0.0, 48_000.0)),
    );
    let mut stream = match opened {
        Ok(s) => s,
        // Another program holds it, or the user disallowed exclusive mode.
        Err(IoError::Busy(e)) => {
            eprintln!("skipped: {e}");
            return;
        }
        Err(e) => panic!("{}: {e}", out.name),
    };
    let active = stream.config();
    stream.start().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    stream.stop();
    let total = tally.frames.load(Ordering::Relaxed);
    println!(
        "{}: {} Hz, {} frames a period, {total} frames in 500 ms",
        out.name, active.sample_rate, active.max_frames
    );
    assert!(!tally.too_large.load(Ordering::Relaxed));
    assert!(plausible(total, active.sample_rate, 500), "{total} frames");
}

#[test]
fn configurations_outside_a_device_are_refused() {
    let Some(out) = devices().into_iter().find(|d| d.is_default_output) else {
        eprintln!("skipped: no output endpoint");
        return;
    };
    let backend = WasapiBackend::new();
    let open = |config: StreamConfig| {
        backend
            .open(
                &out.id,
                &config,
                Box::new(Counter(Arc::default(), 0.0, 48_000.0)),
            )
            .err()
    };
    let rate = StreamConfig {
        sample_rate: 12_345,
        ..config_for(&out, 256)
    };
    assert!(matches!(open(rate), Some(IoError::Unsupported(_))));
    let channel = StreamConfig {
        output_channels: vec![out.outputs.len() as u32],
        ..config_for(&out, 256)
    };
    assert!(matches!(open(channel), Some(IoError::Unsupported(_))));
    let duplex = StreamConfig {
        input_channels: vec![0],
        ..config_for(&out, 256)
    };
    assert!(matches!(open(duplex), Some(IoError::Unsupported(_))));
}
