//! ALSA on a real machine: the shared PCMs a server answers (`pipewire`, `default`) and a card held
//! by another program. Each test says it is skipped where the machine lacks what it needs (a
//! container has neither a server nor a card), so it passes there and proves something here.
#![cfg(target_os = "linux")]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use zonus_audio_io::AlsaBackend;
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, DeviceId, ProcessContext, StreamConfig,
};

/// Blocks and xruns counted, silence out. Atomics only: the stream's thread runs it.
struct Count {
    blocks: Arc<AtomicU64>,
    xruns: Arc<AtomicU64>,
}

impl AudioCallback for Count {
    fn prepare(&mut self, _: &ActiveConfig) {}

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        self.blocks.fetch_add(1, Ordering::Relaxed);
        if ctx.xrun {
            self.xruns.fetch_add(1, Ordering::Relaxed);
        }
        ctx.clear_outputs();
    }
}

/// A duplex stream on `name` for two seconds: (blocks, xruns, seconds it ran).
fn run(name: &str, period: u32) -> Option<(u64, u64, f64)> {
    let backend = AlsaBackend::new();
    let (blocks, xruns) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let config = StreamConfig {
        sample_rate: 48_000,
        buffer_frames: period,
        input_channels: vec![0, 1],
        output_channels: vec![0, 1],
    };
    let callback = Count {
        blocks: blocks.clone(),
        xruns: xruns.clone(),
    };
    let mut stream = match backend.open(&DeviceId(name.into()), &config, Box::new(callback)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("skipped: {name} does not open here ({e})");
            return None;
        }
    };
    stream.start().unwrap();
    let start = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    stream.stop();
    let secs = start.elapsed().as_secs_f64();
    Some((
        blocks.load(Ordering::Relaxed),
        xruns.load(Ordering::Relaxed),
        secs,
    ))
}

/// Hand-found: through PipeWire (its quantum forced to 1024 frames on this Ubuntu Studio machine)
/// a ring of two periods overran and ran dry on every cycle -- half the blocks it should have run,
/// an xrun in three (189 blocks in 2 s at 256 frames, 63 xruns). Now every period runs, none lost.
#[test]
fn a_shared_pcm_runs_every_period_at_its_servers_cycle() {
    for name in ["pipewire", "default"] {
        for period in [64, 256, 1024] {
            let Some((blocks, xruns, secs)) = run(name, period) else {
                return;
            };
            let expected = secs * 48_000.0 / f64::from(period);
            assert!(
                (blocks as f64) > expected * 0.9,
                "{name} at {period}: {blocks} blocks in {secs:.2} s, {expected:.0} expected"
            );
            // The first cycle may find the server starting; none after it.
            assert!(
                xruns <= 1,
                "{name} at {period}: {xruns} xruns in {blocks} blocks"
            );
        }
    }
}

/// A card another program holds is listed with the direction it lost named busy, and never the
/// default: the shared `default` is, which goes through the program that holds the card.
#[test]
fn a_card_another_program_holds_is_listed_busy_and_default_stays_shared() {
    let Some(card) = alsa::device_name::HintIter::new_str(None, "pcm")
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|h| h.name)
        .find(|n| {
            n.starts_with("hw:") && alsa::PCM::new(n, alsa::Direction::Playback, true).is_ok()
        })
    else {
        eprintln!("skipped: no card's playback opens here");
        return;
    };
    // Held, as a server holds it while anything plays.
    let _held = alsa::PCM::new(&card, alsa::Direction::Playback, true).unwrap();
    let devices = AlsaBackend::new().devices().unwrap();
    if let Some(d) = devices.iter().find(|d| d.id.0 == card) {
        assert!(d.outputs.is_empty(), "{card}: no outputs while held");
        assert!(
            d.name.ends_with("(output busy)") || d.name.ends_with("(busy)"),
            "{card} named busy: {:?}",
            d.name
        );
        assert!(
            !d.is_default_output,
            "a held card is not the default output"
        );
    }
    if let Some(def) = devices.iter().find(|d| d.id.0 == "default") {
        assert!(
            def.is_default_output && def.is_default_input,
            "default is the default"
        );
    }
}
