//! ASIO against the drivers installed on this machine: the list, the first driver run duplex at its
//! own buffer size, stop and start, a device opened once, every driver at once, and the
//! configurations every backend refuses. Each test says so and passes where the machine has no driver (a CI runner, or a
//! development machine without an audio interface).
#![cfg(target_os = "windows")]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use zonus_audio_io::AsioBackend;
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, BackendKind, DeviceInfo, IoError, ProcessContext,
    StreamConfig,
};

#[derive(Default)]
struct Tally {
    frames: AtomicU64,
    max_frames: AtomicU64,
    wrong_size: AtomicBool,
    clock_backwards: AtomicBool,
    last_host: AtomicU64,
}

/// Counts what it is given and plays a quiet 440 Hz tone on the first two outputs.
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
        // ASIO's blocks are always the whole buffer.
        if frames as u64 != t.max_frames.load(Ordering::Relaxed) {
            t.wrong_size.store(true, Ordering::Relaxed);
        }
        if ctx.host_time_ns < t.last_host.swap(ctx.host_time_ns, Ordering::Relaxed) {
            t.clock_backwards.store(true, Ordering::Relaxed);
        }
        t.frames.fetch_add(frames as u64, Ordering::Relaxed);
        ctx.clear_outputs();
        let step = 440.0 * std::f32::consts::TAU / self.2;
        for c in 0..ctx.output_count().min(2) {
            let mut phase = self.1;
            for s in ctx.output(c) {
                *s = 0.05 * phase.sin();
                phase += step;
            }
        }
        self.1 = (self.1 + step * frames as f32) % std::f32::consts::TAU;
    }
}

/// Held by each test that opens a device: a device opens once, and the tests share the process.
fn devices_to_myself() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|p| p.into_inner())
}

fn first_driver() -> Option<DeviceInfo> {
    let d = AsioBackend::new()
        .devices()
        .expect("the driver list")
        .into_iter()
        .next();
    if d.is_none() {
        eprintln!("skipped: no ASIO driver loads on this machine");
    }
    d
}

fn config_for(d: &DeviceInfo) -> StreamConfig {
    StreamConfig {
        sample_rate: d.default_sample_rate,
        buffer_frames: d.default_buffer_frames,
        input_channels: (0..d.inputs.len().min(2) as u32).collect(),
        output_channels: (0..d.outputs.len().min(2) as u32).collect(),
    }
}

#[test]
fn the_installed_drivers_are_listed() {
    let _turn = devices_to_myself();
    let list = AsioBackend::new().devices().expect("the driver list");
    for d in &list {
        println!(
            "{:?} {} in {:?} out {:?} rates {:?} buffers {:?} (default {} at {})",
            d.name,
            d.id.0,
            d.inputs
                .iter()
                .map(|c| c.name.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            d.outputs
                .iter()
                .map(|c| c.name.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            d.sample_rates,
            d.buffer_sizes,
            d.default_buffer_frames,
            d.default_sample_rate,
        );
        assert_eq!(d.backend, BackendKind::Asio);
        assert!(d.supports_duplex);
        assert!(d.id.0.starts_with('{'));
        assert!(d.sample_rates.contains(&d.default_sample_rate));
        assert!(d.buffer_sizes.contains(d.default_buffer_frames));
    }
}

#[test]
fn the_first_driver_runs_duplex_stops_and_starts_again() {
    let _turn = devices_to_myself();
    let Some(d) = first_driver() else { return };
    let tally = Arc::new(Tally::default());
    let backend = AsioBackend::new();
    let config = config_for(&d);
    let mut stream = backend
        .open(
            &d.id,
            &config,
            Box::new(Counter(tally.clone(), 0.0, 48_000.0)),
        )
        .unwrap_or_else(|e| panic!("{}: {e}", d.name));
    let active = stream.config();
    println!("{}: {active:?}", d.name);
    assert_eq!(active.sample_rate, config.sample_rate);
    assert_eq!(active.output_channels, config.output_channels);

    // While it is open, the list still has it, as opened.
    let listed = backend.devices().expect("the list while open");
    assert!(listed.iter().any(|l| l.id == d.id));
    // And a second stream on it is refused.
    let second = backend.open(&d.id, &config, Box::new(Counter(Arc::default(), 0.0, 1.0)));
    assert!(
        matches!(second, Err(IoError::Busy(_))),
        "{:?}",
        second.err()
    );

    for round in 0..2 {
        let before = tally.frames.load(Ordering::Relaxed);
        stream.start().expect("start");
        std::thread::sleep(Duration::from_millis(500));
        stream.stop();
        let ran = tally.frames.load(Ordering::Relaxed) - before;
        let expected = u64::from(active.sample_rate) / 2;
        println!("round {round}: {ran} frames in 500 ms");
        assert!(
            ran > expected / 2 && ran < expected * 3 / 2,
            "round {round}: {ran} frames"
        );
        // Stopped means stopped.
        let after = tally.frames.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(tally.frames.load(Ordering::Relaxed), after);
    }
    assert!(!tally.wrong_size.load(Ordering::Relaxed));
    assert!(!tally.clock_backwards.load(Ordering::Relaxed));
    drop(stream);

    // Once closed, it opens again.
    let again = backend.open(&d.id, &config, Box::new(Counter(Arc::default(), 0.0, 1.0)));
    assert!(again.is_ok(), "{:?}", again.err());
}

/// Needs two drivers with a device each. A driver that does not open beside the others (two of them
/// over the same hardware, say) is named and left out.
#[test]
fn several_drivers_run_at_once() {
    let _turn = devices_to_myself();
    let backend = AsioBackend::new();
    let mut open = Vec::new();
    for d in backend.devices().expect("the driver list") {
        let tally = Arc::new(Tally::default());
        let callback = Box::new(Counter(tally.clone(), 0.0, 48_000.0));
        match backend.open(&d.id, &config_for(&d), callback) {
            Ok(stream) => open.push((d, stream, tally)),
            Err(e) => eprintln!("left out: {}: {e}", d.name),
        }
    }
    if open.len() < 2 {
        eprintln!("skipped: {} ASIO driver(s) opened, two needed", open.len());
        return;
    }
    let listed = backend.devices().expect("the list while open");
    for (d, _, _) in &open {
        assert!(listed.iter().any(|l| l.id == d.id), "{}", d.name);
    }

    for (d, stream, _) in &mut open {
        stream.start().unwrap_or_else(|e| panic!("{}: {e}", d.name));
    }
    let frames = |t: &Tally| t.frames.load(Ordering::Relaxed);
    // How long each device took to get going is left out of the count.
    std::thread::sleep(Duration::from_millis(500));
    let before: Vec<u64> = open.iter().map(|(_, _, t)| frames(t)).collect();
    let began = Instant::now();
    std::thread::sleep(Duration::from_secs(1));
    for ((d, stream, tally), before) in open.iter().zip(before) {
        let ran = (frames(tally) - before) as f64;
        let expected = began.elapsed().as_secs_f64() * f64::from(stream.config().sample_rate);
        println!("{}: {ran} frames, {expected:.0} expected", d.name);
        // Its own blocks at its own rate: another device's would change the count or the size.
        let block = f64::from(stream.config().max_frames);
        assert!(
            (ran - expected).abs() <= expected * 0.1 + 2.0 * block,
            "{}: {ran} frames, {expected:.0} expected",
            d.name
        );
        assert!(!tally.wrong_size.load(Ordering::Relaxed), "{}", d.name);
    }

    // Closing one leaves the others running.
    let (closed, stream, _) = open.remove(0);
    drop(stream);
    let before: Vec<u64> = open.iter().map(|(_, _, t)| frames(t)).collect();
    std::thread::sleep(Duration::from_millis(500));
    for ((d, _, tally), before) in open.iter().zip(before) {
        assert!(
            frames(tally) > before,
            "{} stopped with {}",
            d.name,
            closed.name
        );
    }
}

#[test]
fn configurations_out_of_range_are_refused() {
    let _turn = devices_to_myself();
    let Some(d) = first_driver() else { return };
    let backend = AsioBackend::new();
    let base = config_for(&d);
    let bad = [
        StreamConfig {
            sample_rate: 12_345,
            ..base.clone()
        },
        StreamConfig {
            output_channels: vec![d.outputs.len() as u32],
            ..base.clone()
        },
        StreamConfig {
            input_channels: vec![],
            output_channels: vec![],
            ..base.clone()
        },
    ];
    for c in bad {
        let r = backend.open(&d.id, &c, Box::new(Counter(Arc::default(), 0.0, 1.0)));
        assert!(
            matches!(r, Err(IoError::Unsupported(_))),
            "{c:?}: {:?}",
            r.err()
        );
    }
}
