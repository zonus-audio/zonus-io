//! Native PipeWire on a real server. The duplex tests run through a loopback node of their own: a
//! null sink made `Audio/Duplex` (`pw-cli create-node`), whose inputs come out of its outputs, so
//! a stream fed back into itself measures the graph's delay as `tests/jack.rs` does inside JACK.
//! Each test says it is skipped where no PipeWire server (or no `pw-cli`) is there: a container
//! has none, so they pass there and prove something on a machine that runs PipeWire.
#![cfg(all(target_os = "linux", feature = "pipewire"))]

use std::process::Command;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zonus_audio_io::PipeWireBackend;
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, BackendKind, DeviceEvent, DeviceId, ProcessContext,
    StreamConfig,
};

fn backend() -> Option<PipeWireBackend> {
    match PipeWireBackend::connect() {
        Ok(b) => Some(b),
        Err(e) => {
            eprintln!("skipped: {e}");
            None
        }
    }
}

/// A loopback node for one test, gone when dropped.
struct Loop {
    name: String,
}

impl Loop {
    fn new(tag: &str) -> Option<Self> {
        let name = format!("zonus-test-{tag}-{}", std::process::id());
        let spec = format!(
            "{{ factory.name=support.null-audio-sink node.name={name} \
             node.description=\"Zonus test loop\" media.class=Audio/Duplex object.linger=1 \
             audio.position=[FL FR] }}"
        );
        let ok = Command::new("pw-cli")
            .args(["create-node", "adapter", &spec])
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("skipped: pw-cli cannot make a loopback node here");
            return None;
        }
        Some(Self { name })
    }

    fn id(&self) -> DeviceId {
        DeviceId(format!("node:{}", self.name))
    }

    fn destroy(&self) {
        let _ = Command::new("pw-cli")
            .args(["destroy", &self.name])
            .output();
    }
}

impl Drop for Loop {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn wait(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

/// The device once the backend has its ports (the registry is asynchronous).
fn device(b: &PipeWireBackend, id: &DeviceId) -> bool {
    wait(Duration::from_secs(3), || {
        b.devices()
            .unwrap()
            .iter()
            .any(|d| d.id == *id && d.supports_duplex)
    })
}

/// Writes an impulse at frame `at` on output 0 and notes the first frame input 0 sees it;
/// counts blocks and the largest. Atomics only: PipeWire's data thread runs it.
struct Impulse {
    at: u64,
    seen: Arc<AtomicI64>,
    blocks: Arc<AtomicU64>,
    largest: Arc<AtomicU64>,
}

impl AudioCallback for Impulse {
    fn prepare(&mut self, _: &ActiveConfig) {}

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let (t, n) = (ctx.sample_time, ctx.frames());
        if self.seen.load(Ordering::Relaxed) < 0
            && let Some(i) = ctx.input(0).iter().position(|v| *v > 0.5)
        {
            self.seen.store((t + i as u64) as i64, Ordering::Relaxed);
        }
        ctx.clear_outputs();
        if (t..t + n as u64).contains(&self.at) {
            ctx.output(0)[(self.at - t) as usize] = 1.0;
        }
        self.blocks.fetch_add(1, Ordering::Relaxed);
        self.largest.fetch_max(n as u64, Ordering::Relaxed);
    }
}

struct Run {
    seen: Arc<AtomicI64>,
    blocks: Arc<AtomicU64>,
    largest: Arc<AtomicU64>,
}

fn impulse(at: u64) -> (Impulse, Run) {
    let run = Run {
        seen: Arc::new(AtomicI64::new(-1)),
        blocks: Arc::default(),
        largest: Arc::default(),
    };
    let cb = Impulse {
        at,
        seen: run.seen.clone(),
        blocks: run.blocks.clone(),
        largest: run.largest.clone(),
    };
    (cb, run)
}

fn duplex(block: u32) -> StreamConfig {
    StreamConfig {
        sample_rate: 48_000,
        buffer_frames: block,
        input_channels: vec![0, 1],
        output_channels: vec![0, 1],
    }
}

/// The rate the graph runs at, the one every stream here asks for.
fn graph_rate(b: &PipeWireBackend) -> u32 {
    b.devices().unwrap()[0].default_sample_rate
}

#[test]
fn pipewire_is_offered_first_and_its_default_device_is_the_default() {
    let Some(b) = backend() else { return };
    assert_eq!(
        zonus_audio_io::backends().first().map(|b| b.kind()),
        Some(BackendKind::PipeWire),
        "native PipeWire first while its server runs"
    );
    let devices = b.devices().unwrap();
    let Some(first) = devices.first() else {
        eprintln!("skipped: the server has no audio device");
        return;
    };
    assert_eq!(first.id.0, "default");
    assert!(first.is_default_output || first.is_default_input);
    assert!(
        devices
            .iter()
            .skip(1)
            .all(|d| !d.is_default_output && !d.is_default_input)
    );
    for d in &devices {
        assert!(
            !d.sample_rates.is_empty() && d.buffer_sizes.contains(d.default_buffer_frames),
            "{d:?}"
        );
    }
}

/// A1: one callback, one clock. The impulse written at frame 4800 comes back through the loop
/// exactly one quantum later -- the cycle the graph needs to take the stream's output round to
/// its input -- and the stream's reported latency is that quantum.
#[test]
fn a_duplex_stream_fed_back_through_a_loop_returns_its_impulse_one_quantum_later() {
    let Some(b) = backend() else { return };
    let Some(lp) = Loop::new("delay") else { return };
    assert!(
        device(&b, &lp.id()),
        "the loop is listed as a duplex device"
    );
    if graph_rate(&b) != 48_000 {
        eprintln!("skipped: the graph does not run at 48 kHz");
        return;
    }
    let (cb, run) = impulse(4800);
    let mut s = b
        .open(&lp.id(), &duplex(1024), Box::new(cb))
        .expect("opens");
    s.start().unwrap();
    assert!(
        wait(Duration::from_secs(3), || run.seen.load(Ordering::Relaxed)
            >= 0),
        "the impulse comes back ({} blocks)",
        run.blocks.load(Ordering::Relaxed)
    );
    let delay = run.seen.load(Ordering::Relaxed) as u64 - 4800;
    let quantum = s.config().latency.output_frames as u64;
    s.stop();
    assert!(quantum > 0);
    assert_eq!(delay, quantum, "one quantum round the loop");
}

/// A block smaller than the quantum: the cycle is split, each block at most the stream's size,
/// and every frame runs (the blocks a second add up to the rate).
#[test]
fn a_block_smaller_than_the_quantum_runs_several_times_a_cycle() {
    let Some(b) = backend() else { return };
    let Some(lp) = Loop::new("split") else { return };
    assert!(device(&b, &lp.id()));
    let rate = graph_rate(&b);
    let (cb, run) = impulse(u64::MAX);
    let config = StreamConfig {
        sample_rate: rate,
        ..duplex(64)
    };
    let mut s = b.open(&lp.id(), &config, Box::new(cb)).unwrap();
    s.start().unwrap();
    let start = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    let (blocks, secs) = (
        run.blocks.load(Ordering::Relaxed),
        start.elapsed().as_secs_f64(),
    );
    s.stop();
    assert_eq!(
        run.largest.load(Ordering::Relaxed),
        64,
        "no block larger than asked"
    );
    let expected = secs * f64::from(rate) / 64.0;
    assert!(
        (blocks as f64) > expected * 0.9 && (blocks as f64) < expected * 1.1,
        "{blocks} blocks in {secs:.2} s, {expected:.0} expected"
    );
}

#[test]
fn a_stopped_stream_runs_no_blocks_and_starts_again() {
    let Some(b) = backend() else { return };
    let Some(lp) = Loop::new("stop") else { return };
    assert!(device(&b, &lp.id()));
    let (cb, run) = impulse(u64::MAX);
    let config = StreamConfig {
        sample_rate: graph_rate(&b),
        ..duplex(256)
    };
    let mut s = b.open(&lp.id(), &config, Box::new(cb)).unwrap();
    s.start().unwrap();
    assert!(wait(Duration::from_secs(2), || run
        .blocks
        .load(Ordering::Relaxed)
        > 20));
    s.stop();
    let ran = run.blocks.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        run.blocks.load(Ordering::Relaxed),
        ran,
        "stopped: no more blocks"
    );
    s.start().unwrap();
    assert!(
        wait(Duration::from_secs(2), || run
            .blocks
            .load(Ordering::Relaxed)
            > ran + 20),
        "started again"
    );
}

/// The device a running stream is linked to goes away: the stream stops and says so.
#[test]
fn a_device_that_goes_away_stops_its_stream_with_removed() {
    let Some(b) = backend() else { return };
    let events: Arc<Mutex<Vec<DeviceEvent>>> = Arc::default();
    let sink = events.clone();
    b.set_event_handler(Box::new(move |e| sink.lock().unwrap().push(e)));
    let Some(lp) = Loop::new("gone") else { return };
    assert!(device(&b, &lp.id()));
    assert!(
        wait(Duration::from_secs(2), || events
            .lock()
            .unwrap()
            .contains(&DeviceEvent::ListChanged)),
        "a new node changes the list"
    );
    let (cb, run) = impulse(u64::MAX);
    let config = StreamConfig {
        sample_rate: graph_rate(&b),
        ..duplex(256)
    };
    let mut s = b.open(&lp.id(), &config, Box::new(cb)).unwrap();
    s.start().unwrap();
    assert!(wait(Duration::from_secs(2), || run
        .blocks
        .load(Ordering::Relaxed)
        > 10));
    lp.destroy();
    let removed = DeviceEvent::Removed(lp.id());
    assert!(
        wait(Duration::from_secs(3), || events
            .lock()
            .unwrap()
            .contains(&removed)),
        "Removed: {:?}",
        events.lock().unwrap()
    );
    let ran = run.blocks.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        run.blocks.load(Ordering::Relaxed),
        ran,
        "the stream stopped"
    );
    drop(s);
    assert!(
        b.devices().unwrap().iter().all(|d| d.id != lp.id()),
        "and the device is gone"
    );
}

#[test]
fn a_rate_the_graph_cannot_run_is_refused_before_anything_opens() {
    let Some(b) = backend() else { return };
    let Some(d) = b.devices().unwrap().into_iter().next() else {
        return;
    };
    let config = StreamConfig {
        sample_rate: 12_345,
        buffer_frames: 256,
        input_channels: vec![],
        output_channels: vec![0],
    };
    let (cb, _run) = impulse(u64::MAX);
    assert!(b.open(&d.id, &config, Box::new(cb)).is_err());
}
