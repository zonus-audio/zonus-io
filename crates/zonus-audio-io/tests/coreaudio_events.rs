//! CoreAudio events and the cable loopback, against real hardware (requirements A1, A5, A6).
//! Each test here changes something outside the process or needs a cable, so each is `#[ignore]`d
//! with its reason and run by hand.
#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectPropertyAddress, AudioObjectSetPropertyData,
    kAudioDevicePropertyNominalSampleRate, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
};
use zonus_audio_io::CoreAudioBackend;
use zonus_io_api::{
    ActiveConfig, AudioBackend, AudioCallback, DeviceEvent, DeviceId, ProcessContext, StreamConfig,
};

fn global(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Another client, as far as the stream can tell: the HAL directly, not through the backend.
fn other_client_sets_rate(rate: f64) {
    unsafe {
        let mut device = 0u32;
        let mut size = 4u32;
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as u32,
            NonNull::from(&global(kAudioHardwarePropertyDefaultOutputDevice)),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut device).cast::<c_void>(),
        );
        let status = AudioObjectSetPropertyData(
            device,
            NonNull::from(&global(kAudioDevicePropertyNominalSampleRate)),
            0,
            std::ptr::null(),
            8,
            NonNull::from(&rate).cast::<c_void>(),
        );
        assert_eq!(status, 0, "setting the rate to {rate}");
    }
}

struct Count(Arc<AtomicU64>);

impl AudioCallback for Count {
    fn prepare(&mut self, _: &ActiveConfig) {}
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        ctx.clear_outputs();
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn wait(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
#[ignore = "changes the default output's sample rate for a moment (restored); run by hand"]
fn another_client_changing_the_rate_stops_the_stream() {
    let backend = CoreAudioBackend::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    backend.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    let dev = backend
        .devices()
        .unwrap()
        .into_iter()
        .find(|d| d.is_default_output)
        .unwrap();
    let other = *dev
        .sample_rates
        .iter()
        .find(|&&r| r != dev.default_sample_rate)
        .expect("a second rate");
    let blocks = Arc::new(AtomicU64::new(0));
    let config = StreamConfig {
        sample_rate: dev.default_sample_rate,
        buffer_frames: 256,
        input_channels: vec![],
        output_channels: vec![0, 1],
    };
    let mut stream = backend
        .open(&dev.id, &config, Box::new(Count(blocks.clone())))
        .unwrap();
    stream.start().unwrap();
    assert!(wait(|| blocks.load(Ordering::Relaxed) > 5));

    other_client_sets_rate(f64::from(other));
    let expected = DeviceEvent::RateChanged {
        device: dev.id.clone(),
        sample_rate: other,
    };
    let heard = wait(|| events.lock().unwrap().contains(&expected));
    let at_stop = blocks.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    let later = blocks.load(Ordering::Relaxed);
    other_client_sets_rate(f64::from(dev.default_sample_rate));
    println!(
        "{:?}: {} -> {other} Hz; events {:?}; blocks {at_stop} then {later}",
        dev.name,
        dev.default_sample_rate,
        events.lock().unwrap()
    );
    assert!(heard, "no RateChanged");
    assert_eq!(at_stop, later, "the IOProc kept running after RateChanged");
    assert!(
        stream.start().is_err(),
        "a stream stopped by the device stays stopped"
    );
}

/// Plays a click every half second on one output and finds it on one input of the same device.
/// A hand-run measurement, not a real-time citizen: it records through `try_lock`.
struct Loopback {
    out: usize,
    period: u64,
    sent: Arc<Mutex<Vec<u64>>>,
    heard: Arc<Mutex<Vec<(u64, f32)>>>,
    last_peak: (u64, f32),
}

impl AudioCallback for Loopback {
    fn prepare(&mut self, _: &ActiveConfig) {}
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        ctx.clear_outputs();
        let t0 = ctx.sample_time;
        for i in 0..ctx.frames() {
            let t = t0 + i as u64;
            let x = ctx.input(0)[i].abs();
            if x > self.last_peak.1 {
                self.last_peak = (t, x);
            }
            if t.is_multiple_of(self.period) {
                ctx.output(self.out)[i] = 0.9;
                if let Ok(mut s) = self.sent.try_lock() {
                    s.push(t);
                }
                if self.last_peak.1 > 0.05
                    && let Ok(mut h) = self.heard.try_lock()
                {
                    h.push(self.last_peak);
                }
                self.last_peak = (0, 0.0);
            }
        }
    }
}

/// `ZONUS_LOOPBACK_DEVICE=<uid> ZONUS_LOOPBACK_OUT=<n> ZONUS_LOOPBACK_IN=<n>`, with a cable from
/// that output to that input. Turn monitoring and the input's gain to something sane first.
#[test]
#[ignore = "needs a duplex interface and a cable from an output to an input; run by hand"]
fn cable_loopback_round_trip() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let id = DeviceId(env("ZONUS_LOOPBACK_DEVICE"));
    let out: u32 = env("ZONUS_LOOPBACK_OUT").parse().unwrap();
    let inp: u32 = env("ZONUS_LOOPBACK_IN").parse().unwrap();
    let backend = CoreAudioBackend::new().unwrap();
    let dev = backend
        .devices()
        .unwrap()
        .into_iter()
        .find(|d| d.id == id)
        .unwrap();
    assert!(dev.supports_duplex, "{:?} is not duplex", dev.name);
    for frames in [64u32, 256] {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let cb = Loopback {
            out: 0,
            period: u64::from(dev.default_sample_rate / 2),
            sent: sent.clone(),
            heard: heard.clone(),
            last_peak: (0, 0.0),
        };
        let config = StreamConfig {
            sample_rate: dev.default_sample_rate,
            buffer_frames: frames,
            input_channels: vec![inp],
            output_channels: vec![out],
        };
        let mut stream = backend.open(&id, &config, Box::new(cb)).unwrap();
        let reported = stream.config().latency;
        stream.start().unwrap();
        std::thread::sleep(Duration::from_secs(3));
        stream.stop();
        let sent = sent.lock().unwrap().clone();
        let heard = heard.lock().unwrap().clone();
        let delays: Vec<i64> = heard
            .iter()
            .filter_map(|&(t, _)| {
                sent.iter()
                    .rev()
                    .find(|&&s| s <= t)
                    .map(|&s| (t - s) as i64)
            })
            .collect();
        println!(
            "{:?} @ {frames}: measured round trip {delays:?} frames; reported in {} + out {} = {}",
            dev.name,
            reported.input_frames,
            reported.output_frames,
            reported.input_frames + reported.output_frames
        );
        assert!(
            delays.len() >= 3,
            "heard {} clicks of {}",
            delays.len(),
            sent.len()
        );
        assert!(
            delays.windows(2).all(|w| w[0] == w[1]),
            "the round trip must be the same every time on one clock: {delays:?}"
        );
    }
}
