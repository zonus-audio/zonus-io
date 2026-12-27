//! JACK against a running server (`docker/linux/run.sh` starts one on the dummy driver: 48 kHz,
//! 256 frames, two capture and two playback ports). Requirements A1, A3, A4, A5, A6 on Linux.
#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zonus_audio_io::JackBackend;
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, AudioStream, DeviceEvent, DeviceId, ProcessContext,
    StreamConfig,
};

fn host_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn wait(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// Plays an impulse at frame `at` on output 0, records where input 0 sees it, the largest block,
/// and, for the first blocks, its host time and how long after it the callback read the host
/// clock. Atomics only: it runs on the real-time thread, under `rtsan` too.
#[derive(Default)]
struct Probe {
    blocks: AtomicU64,
    found_at: AtomicU64,
    largest: AtomicU32,
    prepared: AtomicU32,
    /// Per block: how long after the block's host time the callback read the host clock, µs.
    skews_us: Record,
    /// Per block: its host time, ns.
    times_ns: Record,
}

/// The first `N` values written, lock-free.
const N: usize = 64;

struct Record {
    values: [AtomicU64; N],
    len: AtomicU64,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            values: std::array::from_fn(|_| AtomicU64::new(0)),
            len: AtomicU64::new(0),
        }
    }
}

impl Record {
    fn push(&self, v: u64) {
        let i = self.len.fetch_add(1, Ordering::Relaxed) as usize;
        if let Some(slot) = self.values.get(i) {
            slot.store(v, Ordering::Relaxed);
        }
    }

    fn get(&self) -> Vec<u64> {
        let n = (self.len.load(Ordering::Relaxed) as usize).min(N);
        self.values[..n]
            .iter()
            .map(|v| v.load(Ordering::Relaxed))
            .collect()
    }
}

struct Impulse {
    at: u64,
    probe: Arc<Probe>,
}

impl AudioCallback for Impulse {
    fn prepare(&mut self, config: &ActiveConfig) {
        self.probe
            .prepared
            .store(config.max_frames, Ordering::Relaxed);
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let now = host_ns();
        let skew = (now as i64 - ctx.host_time_ns as i64) / 1000;
        self.probe.skews_us.push(skew as u64);
        self.probe.times_ns.push(ctx.host_time_ns);
        let t0 = ctx.sample_time;
        if ctx.input_count() > 0
            && let Some(i) = ctx.input(0).iter().position(|&s| s > 0.5)
        {
            self.probe.found_at.store(t0 + i as u64, Ordering::Relaxed);
        }
        ctx.clear_outputs();
        let n = ctx.frames() as u64;
        if (t0..t0 + n).contains(&self.at) {
            ctx.output(0)[(self.at - t0) as usize] = 1.0;
        }
        self.probe.largest.fetch_max(n as u32, Ordering::Relaxed);
        self.probe.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

fn system(backend: &JackBackend) -> zonus_io_api::DeviceInfo {
    backend
        .devices()
        .unwrap()
        .into_iter()
        .find(|d| d.id == DeviceId("system".into()))
        .expect("the server's system ports")
}

fn duplex() -> StreamConfig {
    StreamConfig {
        sample_rate: 48_000,
        buffer_frames: 256,
        input_channels: vec![0],
        output_channels: vec![0, 1],
    }
}

#[test]
#[ignore = "needs a running JACK server; docker/linux/run.sh starts one"]
fn the_server_enumerates_as_its_physical_clients() {
    let backend = JackBackend::new().unwrap();
    for d in backend.devices().unwrap() {
        println!("{d:?}");
    }
    let d = system(&backend);
    assert_eq!((d.inputs.len(), d.outputs.len()), (2, 2), "{d:?}");
    assert_eq!(d.sample_rates, vec![48_000]);
    assert_eq!(
        d.buffer_sizes,
        zonus_io_api::BufferSizes::Range { min: 256, max: 256 }
    );
    assert!(d.is_default_input && d.is_default_output && d.supports_duplex);
    assert_eq!(
        d.inputs[0].name.as_deref(),
        Some("capture_1"),
        "{:?}",
        d.inputs
    );
}

#[test]
#[ignore = "needs a running JACK server; docker/linux/run.sh starts one"]
fn a_duplex_stream_runs_on_the_server_clock_and_loops_back_one_period_late() {
    let backend = JackBackend::new().unwrap();
    let probe = Arc::new(Probe::default());
    let mut stream = backend
        .open_stream(
            &DeviceId("system".into()),
            &duplex(),
            Box::new(Impulse {
                at: 4096,
                probe: probe.clone(),
            }),
        )
        .unwrap();
    let config = stream.config();
    println!("active: {config:?}");
    assert_eq!(config.max_frames, 256);
    stream.start().unwrap();
    // Feed our own output back into our input inside the JACK graph.
    let me = stream.client_name().unwrap();
    let (helper, _) = jack::Client::new("loop", jack::ClientOptions::NO_START_SERVER).unwrap();
    helper
        .disconnect_ports_by_name("system:capture_1", &format!("{me}:in_1"))
        .unwrap();
    helper
        .connect_ports_by_name(&format!("{me}:out_1"), &format!("{me}:in_1"))
        .unwrap();

    assert!(
        wait(|| probe.found_at.load(Ordering::Relaxed) > 0),
        "the impulse never came back"
    );
    let found = probe.found_at.load(Ordering::Relaxed);
    let skews: Vec<i64> = probe.skews_us.get().into_iter().map(|v| v as i64).collect();
    println!(
        "impulse at 4096 came back at {found} ({} frames); {} blocks of at most {}; \
         callback minus block time, µs: {skews:?}",
        found - 4096,
        probe.blocks.load(Ordering::Relaxed),
        probe.largest.load(Ordering::Relaxed)
    );
    assert_eq!(
        found - 4096,
        256,
        "a feedback connection in JACK is one period"
    );
    // Block times are the host clock read as each callback starts: never in the future, and
    // always advancing. How far apart they are is the server's business: the dummy driver in a
    // container without real-time scheduling woke from 0.4 to 27 ms apart for a nominal 5.33 ms,
    // so the period is checked on real hardware, and only printed here.
    assert!(
        skews.iter().all(|&s| (0..5_000).contains(&s)),
        "a block stamped in the future or long before its callback: {skews:?}"
    );
    let times = probe.times_ns.get();
    let steps: Vec<i64> = times
        .windows(2)
        .map(|w| (w[1] as i64 - w[0] as i64) / 1000)
        .collect();
    println!("block time steps, µs: {steps:?}; nominal period 5333");
    assert!(
        steps.iter().all(|&s| s > 0),
        "block times went backwards: {steps:?}"
    );
    stream.stop();
    // Counted once stop() has returned: blocks that finish while it runs are allowed.
    let before = probe.blocks.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        probe.blocks.load(Ordering::Relaxed),
        before,
        "a block after stop()"
    );
}

#[test]
#[ignore = "needs a running JACK server; docker/linux/run.sh starts one"]
fn the_server_changing_its_buffer_size_reconfigures_the_running_stream() {
    let backend = JackBackend::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    backend.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    let probe = Arc::new(Probe::default());
    let mut stream = backend
        .open(
            &DeviceId("system".into()),
            &duplex(),
            Box::new(Impulse {
                at: u64::MAX,
                probe: probe.clone(),
            }),
        )
        .unwrap();
    stream.start().unwrap();
    assert!(wait(|| probe.blocks.load(Ordering::Relaxed) > 4));
    let (helper, _) = jack::Client::new("bufsize", jack::ClientOptions::NO_START_SERVER).unwrap();
    helper.set_buffer_size(128).unwrap();
    let id = DeviceId("system".into());
    let heard = wait(|| {
        events
            .lock()
            .unwrap()
            .contains(&DeviceEvent::ConfigChanged(id.clone()))
    });
    let blocks = probe.blocks.load(Ordering::Relaxed);
    let after = wait(|| probe.blocks.load(Ordering::Relaxed) > blocks + 4);
    helper.set_buffer_size(256).unwrap();
    println!(
        "events {:?}; prepared {}; config {:?}",
        events.lock().unwrap(),
        probe.prepared.load(Ordering::Relaxed),
        stream.config().max_frames
    );
    assert!(heard, "no ConfigChanged");
    assert!(after, "the stream stopped running");
}

/// Allocates in `process`, on purpose.
struct Allocates(Arc<Probe>);

impl AudioCallback for Allocates {
    fn prepare(&mut self, _: &ActiveConfig) {}
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        ctx.clear_outputs();
        std::hint::black_box(Vec::<u8>::with_capacity(16));
        self.0.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Proves the `rtsan` check is live on the JACK process callback: under `--features rtsan` with
/// `RTSAN_ENABLE=1` this test is ignored, and run with `--ignored` it must abort with
/// `unsafe-library-call` on `malloc`. Without the feature it needs a server like the others.
#[test]
#[ignore = "needs a running JACK server, and aborts by design under rtsan; docker/linux/run.sh runs it"]
fn an_allocating_callback_is_what_rtsan_catches() {
    let backend = JackBackend::new().unwrap();
    let probe = Arc::new(Probe::default());
    let mut stream = backend
        .open(
            &DeviceId("system".into()),
            &duplex(),
            Box::new(Allocates(probe.clone())),
        )
        .unwrap();
    stream.start().unwrap();
    assert!(wait(|| probe.blocks.load(Ordering::Relaxed) > 3));
}
