//! ALSA without a server, through ALSA's own plug-ins (a container has no card): `file` feeds a
//! known signal to the capture side and keeps what the playback side was given, over `null`, which
//! runs as fast as it is asked. The configuration is an `.asoundrc` in a home of the test's own,
//! set before ALSA reads its configuration (this binary's tests share one process).
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use zonus_audio_io::AlsaBackend;
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, BackendKind, DeviceId, ProcessContext, StreamConfig,
};

const PERIOD: u32 = 256;
/// The silence a PCM that is not a card's starts with (`zonus_duplex` is a plug-in): at least
/// 2048 frames, a server's cycle.
const PRIMED: u32 = 2048;
/// Frames of the known signal on the capture side: 64 periods of a ramp.
const SIGNAL: usize = 64 * PERIOD as usize;

fn dir() -> PathBuf {
    std::env::temp_dir().join(format!("zonus-alsa-pcm-{}", std::process::id()))
}

/// The capture side's signal on channel `ch` at frame `f`: a ramp, the channels apart.
fn signal(f: usize, ch: usize) -> f32 {
    ((f % 1000) as f32 / 1000.0 - 0.5) * if ch == 0 { 1.0 } else { -0.5 }
}

/// The home with the `.asoundrc` naming `zonus_duplex` (the file plug-ins, both ways) and the
/// raw signal it reads, once per process.
fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        let mut raw = Vec::with_capacity(SIGNAL * 8);
        for f in 0..SIGNAL {
            for ch in 0..2 {
                raw.extend_from_slice(&signal(f, ch).to_le_bytes());
            }
        }
        std::fs::write(d.join("in.raw"), raw).unwrap();
        let conf = format!(
            "pcm.zonus_duplex {{\n  type asym\n  playback.pcm {{ type file slave.pcm \"null\" \
             file \"{out}\" format \"raw\" }}\n  capture.pcm {{ type file slave.pcm \"null\" \
             file \"/dev/null\" infile \"{inp}\" format \"raw\" }}\n}}\n",
            out = d.join("out.raw").display(),
            inp = d.join("in.raw").display(),
        );
        std::fs::write(d.join(".asoundrc"), conf).unwrap();
        // SAFETY: before any thread of this process reads the environment (the first test to
        // run sets it, and ALSA reads its configuration only once asked).
        unsafe { std::env::set_var("HOME", &d) };
    });
}

/// Input copied to output, blocks counted. Atomics only: the stream's thread runs it.
#[derive(Default)]
struct Through {
    blocks: Arc<AtomicU64>,
}

impl AudioCallback for Through {
    fn prepare(&mut self, _: &ActiveConfig) {}

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        for ch in 0..ctx.output_count().min(ctx.input_count()) {
            let n = ctx.frames();
            let mut tmp = [0.0f32; PERIOD as usize];
            tmp[..n].copy_from_slice(ctx.input(ch));
            ctx.output(ch).copy_from_slice(&tmp[..n]);
        }
        self.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

fn wait(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

#[test]
fn the_backend_is_listed_after_jack_and_enumerates_without_a_card() {
    setup();
    let all = zonus_audio_io::backends();
    assert_eq!(
        all.last().map(|b| b.kind()),
        Some(BackendKind::Alsa),
        "ALSA is offered, last"
    );
    // A container has no card: no card listed, and no failure; the shared PCMs where they open.
    let devices = AlsaBackend::new().devices().expect("enumerates");
    assert!(
        devices.iter().all(|d| d.id.0.starts_with("hw:")
            || ["default", "pipewire", "pulse"].contains(&d.id.0.as_str())),
        "only the shared PCMs and the cards' PCM devices: {devices:?}"
    );
}

#[test]
fn a_duplex_stream_returns_its_input_after_the_silence_it_starts_with() {
    setup();
    let backend = AlsaBackend::new();
    let id = DeviceId("zonus_duplex".into());
    let blocks = Arc::new(AtomicU64::new(0));
    let config = StreamConfig {
        sample_rate: 48_000,
        buffer_frames: PERIOD,
        input_channels: vec![0, 1],
        output_channels: vec![0, 1],
    };
    let mut stream = backend
        .open(
            &id,
            &config,
            Box::new(Through {
                blocks: blocks.clone(),
            }),
        )
        .expect("the plug-ins open as a device");
    let active = stream.config();
    assert_eq!(
        (
            active.sample_rate,
            active.max_frames,
            active.latency.output_frames
        ),
        (48_000, PERIOD, PRIMED),
        "the period as asked, a server's cycle of silence ahead of the playback"
    );
    stream.start().unwrap();
    assert!(
        wait(|| blocks.load(Ordering::Relaxed) >= 32),
        "the thread runs blocks: {}",
        blocks.load(Ordering::Relaxed)
    );
    stream.stop();
    let ran = blocks.load(Ordering::Relaxed);
    stream.stop();
    assert_eq!(
        blocks.load(Ordering::Relaxed),
        ran,
        "stopped: no more blocks"
    );

    let raw = std::fs::read(dir().join("out.raw")).unwrap();
    let out: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let primed = PRIMED as usize;
    let frames = out.len() / 2;
    assert!(
        frames >= primed + 16 * PERIOD as usize,
        "{frames} frames written"
    );
    assert!(
        out[..primed * 2].iter().all(|v| *v == 0.0),
        "it starts with the silence it is primed with"
    );
    let wrong = (primed..frames.min(primed + SIGNAL))
        .flat_map(|f| (0..2).map(move |ch| (f, ch)))
        .find(|&(f, ch)| out[f * 2 + ch] != signal(f - primed, ch));
    assert_eq!(wrong, None, "then the input, sample for sample");
}

#[test]
fn a_rate_the_device_cannot_run_is_refused_before_anything_opens() {
    setup();
    let backend = AlsaBackend::new();
    let config = StreamConfig {
        sample_rate: 12_345,
        buffer_frames: PERIOD,
        input_channels: vec![],
        output_channels: vec![0],
    };
    let r = backend.open(
        &DeviceId("zonus_duplex".into()),
        &config,
        Box::<Through>::default(),
    );
    assert!(r.is_err(), "12345 Hz is not offered");
}
