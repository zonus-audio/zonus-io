use std::sync::{Arc, Mutex};

use super::*;
use crate::IoError;
use crate::audio::*;
use crate::midi::*;

/// Writes an impulse on output 0 at frame `at`, records every block's context.
struct Impulse {
    at: u64,
    blocks: Arc<Mutex<Vec<(u64, u64, bool)>>>,
    prepared_frames: Arc<Mutex<u32>>,
}

impl AudioCallback for Impulse {
    fn prepare(&mut self, config: &ActiveConfig) {
        *self.prepared_frames.lock().unwrap() = config.max_frames;
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        self.blocks
            .lock()
            .unwrap()
            .push((ctx.sample_time, ctx.host_time_ns, ctx.xrun));
        ctx.clear_outputs();
        let t0 = ctx.sample_time;
        let frames = ctx.frames() as u64;
        if (t0..t0 + frames).contains(&self.at) {
            ctx.output(0)[(self.at - t0) as usize] = 1.0;
        }
    }
}

fn config(frames: u32) -> StreamConfig {
    StreamConfig {
        sample_rate: 48_000,
        buffer_frames: frames,
        input_channels: vec![0],
        output_channels: vec![0, 1],
    }
}

#[test]
fn loopback_delays_output_into_input() {
    let dev = FakeDevice::interface("ifc", 2, 2).with_input(InputSignal::Loopback {
        from_output: 0,
        to_input: 0,
        delay_frames: 300,
    });
    let backend = FakeAudioBackend::new(vec![dev]);
    let id = DeviceId("ifc".into());

    // The callback copies input 0 to output 1 and plays an impulse on output 0 at frame 10.
    struct Echo(Impulse);
    impl AudioCallback for Echo {
        fn prepare(&mut self, c: &ActiveConfig) {
            self.0.prepare(c)
        }
        fn process(&mut self, ctx: &mut ProcessContext<'_>) {
            let input: Vec<f32> = ctx.input(0).to_vec();
            self.0.process(ctx);
            ctx.output(1).copy_from_slice(&input);
        }
    }
    let blocks = Arc::new(Mutex::new(Vec::new()));
    let cb = Echo(Impulse {
        at: 10,
        blocks: blocks.clone(),
        prepared_frames: Arc::default(),
    });
    let mut stream = backend.open(&id, &config(128), Box::new(cb)).unwrap();
    stream.start().unwrap();
    assert_eq!(backend.pump(&id, 4), 4);

    let echoed = backend.take_output(&id, 1);
    let found = echoed.iter().position(|&s| s == 1.0);
    assert_eq!(
        found,
        Some(310),
        "impulse at 10 should come back after 300 frames, found at {found:?}"
    );
}

#[test]
fn invalid_configs_are_refused_the_same_way() {
    let backend = FakeAudioBackend::new(vec![FakeDevice::interface("ifc", 2, 2)]);
    let id = DeviceId("ifc".into());
    let cases = [
        StreamConfig {
            sample_rate: 22_050,
            ..config(128)
        },
        StreamConfig {
            buffer_frames: 4096,
            ..config(128)
        },
        StreamConfig {
            input_channels: vec![5],
            ..config(128)
        },
    ];
    for c in cases {
        let cb = Impulse {
            at: 0,
            blocks: Arc::default(),
            prepared_frames: Arc::default(),
        };
        let err = backend.open(&id, &c, Box::new(cb)).err();
        assert!(
            matches!(err, Some(IoError::Unsupported(_))),
            "config {c:?} gave {err:?}"
        );
    }
}

#[test]
fn prepare_runs_before_start_and_clock_advances() {
    let backend = FakeAudioBackend::new(vec![FakeDevice::interface("ifc", 2, 2)]);
    let id = DeviceId("ifc".into());
    let blocks = Arc::new(Mutex::new(Vec::new()));
    let prepared = Arc::new(Mutex::new(0));
    let cb = Impulse {
        at: 0,
        blocks: blocks.clone(),
        prepared_frames: prepared.clone(),
    };
    let mut stream = backend.open(&id, &config(256), Box::new(cb)).unwrap();
    assert_eq!(*prepared.lock().unwrap(), 256);
    assert_eq!(backend.pump(&id, 2), 0, "not started: no callbacks");
    stream.start().unwrap();
    backend.inject_xrun(&id);
    backend.pump(&id, 3);
    let b = blocks.lock().unwrap().clone();
    assert_eq!(b.iter().map(|x| x.0).collect::<Vec<_>>(), vec![0, 256, 512]);
    assert_eq!(
        b.iter().map(|x| x.2).collect::<Vec<_>>(),
        vec![true, false, false],
        "xrun reported once"
    );
    assert_eq!(
        b[1].1,
        256 * 1_000_000_000 / 48_000,
        "host time follows sample time: {}",
        b[1].1
    );
}

#[test]
fn unplugging_stops_the_stream_and_reports() {
    let backend = FakeAudioBackend::new(vec![FakeDevice::interface("ifc", 2, 2)]);
    let id = DeviceId("ifc".into());
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    backend.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    let cb = Impulse {
        at: 0,
        blocks: Arc::default(),
        prepared_frames: Arc::default(),
    };
    let mut stream = backend.open(&id, &config(128), Box::new(cb)).unwrap();
    stream.start().unwrap();
    backend.unplug(&id);
    assert_eq!(backend.pump(&id, 1), 0);
    assert!(backend.devices().unwrap().is_empty());
    assert_eq!(
        *events.lock().unwrap(),
        vec![DeviceEvent::Removed(id.clone()), DeviceEvent::ListChanged]
    );
}

#[test]
fn midi_in_out_and_hotplug() {
    let midi = FakeMidiBackend::new(vec![
        FakeMidiBackend::port("keys", MidiDirection::Input),
        FakeMidiBackend::port("synth", MidiDirection::Output),
    ]);
    type Received = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;
    struct Rec(Received);
    impl MidiInputHandler for Rec {
        fn receive(&mut self, ev: MidiEvent<'_>) {
            self.0
                .lock()
                .unwrap()
                .push((ev.host_time_ns, ev.bytes.to_vec()));
        }
    }
    let got = Arc::new(Mutex::new(Vec::new()));
    let keys = MidiPortId("keys".into());
    let _input = midi.open_input(&keys, Box::new(Rec(got.clone()))).unwrap();
    let sysex = [0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7];
    midi.inject(&keys, 5_000, &[0x90, 60, 100]);
    midi.inject(&keys, 6_000, &sysex);
    assert_eq!(
        *got.lock().unwrap(),
        vec![(5_000, vec![0x90, 60, 100]), (6_000, sysex.to_vec())]
    );

    let synth = MidiPortId("synth".into());
    let mut out = midi.open_output(&synth).unwrap();
    out.send_at(9_000, &[0x80, 60, 0]).unwrap();
    assert_eq!(midi.sent(), vec![(synth.clone(), 9_000, vec![0x80, 60, 0])]);

    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    midi.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    midi.unplug(&synth);
    assert!(
        out.send_at(10_000, &[0xFE]).is_err(),
        "a removed port refuses to send"
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            MidiDeviceEvent::Removed(synth),
            MidiDeviceEvent::ListChanged
        ]
    );
    assert!(
        midi.open_input(&MidiPortId("synth".into()), Box::new(Rec(Arc::default())))
            .is_err()
    );
}

#[test]
fn a_server_side_buffer_change_keeps_the_stream_running() {
    // JACK's server, and PipeWire's quantum behind its JACK shim, change the block size of a
    // running stream. The stream keeps its clock, the callback is prepared again first, and the
    // engine hears `ConfigChanged` and reads the new figures from `config()`.
    let backend = FakeAudioBackend::new(vec![FakeDevice::interface("ifc", 2, 2)]);
    let id = DeviceId("ifc".into());
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    backend.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    let blocks = Arc::new(Mutex::new(Vec::new()));
    let prepared = Arc::new(Mutex::new(0));
    let cb = Impulse {
        at: 0,
        blocks: blocks.clone(),
        prepared_frames: prepared.clone(),
    };
    let mut stream = backend.open(&id, &config(256), Box::new(cb)).unwrap();
    stream.start().unwrap();
    backend.pump(&id, 1);

    let latency = Latency {
        input_frames: 64,
        output_frames: 192,
    };
    backend.reconfigure(&id, 128, latency);
    assert_eq!(
        *prepared.lock().unwrap(),
        128,
        "prepared again at the new size"
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![DeviceEvent::ConfigChanged(id.clone())]
    );
    let now = stream.config();
    assert_eq!(
        (now.max_frames, now.latency),
        (128, latency),
        "config() after the change: {now:?}"
    );

    assert_eq!(backend.pump(&id, 2), 2, "still running");
    let times: Vec<u64> = blocks.lock().unwrap().iter().map(|b| b.0).collect();
    assert_eq!(
        times,
        vec![0, 256, 384],
        "the clock carries on across the change"
    );
}

#[test]
fn a_rate_change_by_another_client_stops_the_stream() {
    let backend = FakeAudioBackend::new(vec![FakeDevice::interface("ifc", 2, 2)]);
    let id = DeviceId("ifc".into());
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    backend.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    let cb = Impulse {
        at: 0,
        blocks: Arc::default(),
        prepared_frames: Arc::default(),
    };
    let mut stream = backend.open(&id, &config(128), Box::new(cb)).unwrap();
    stream.start().unwrap();

    backend.change_rate(&id, 44_100);
    assert_eq!(backend.pump(&id, 1), 0, "a stopped stream runs no block");
    assert_eq!(
        *events.lock().unwrap(),
        vec![DeviceEvent::RateChanged {
            device: id.clone(),
            sample_rate: 44_100
        }]
    );
    let rate = backend.devices().unwrap()[0].default_sample_rate;
    assert_eq!(
        rate, 44_100,
        "the device now enumerates at the rate it was moved to"
    );
}

#[test]
fn a_virtual_output_is_listed_while_it_is_open() {
    let midi = FakeMidiBackend::new(vec![]);
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    midi.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));

    let mut click = midi.create_virtual_output("Zonus Click").unwrap();
    let ports = midi.ports().unwrap();
    assert_eq!(ports.len(), 1, "ports: {ports:?}");
    assert_eq!(
        (
            ports[0].name.as_str(),
            ports[0].direction,
            ports[0].is_virtual
        ),
        ("Zonus Click", MidiDirection::Output, true)
    );
    assert_eq!(click.port(), &ports[0]);
    click.send_at(1_000, &[0x99, 37, 100]).unwrap();
    assert_eq!(
        midi.sent(),
        vec![(ports[0].id.clone(), 1_000, vec![0x99, 37, 100])]
    );

    drop(click);
    assert!(
        midi.ports().unwrap().is_empty(),
        "closing it removes the port"
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![MidiDeviceEvent::ListChanged, MidiDeviceEvent::ListChanged]
    );
}

#[test]
fn a_backend_without_virtual_ports_says_so() {
    // Windows has no virtual MIDI ports before Windows MIDI Services; the trait's default is the
    // honest answer there, and callers treat it as a normal state.
    struct NoVirtual;
    impl MidiBackend for NoVirtual {
        fn ports(&self) -> crate::IoResult<Vec<MidiPortInfo>> {
            Ok(vec![])
        }
        fn open_input(
            &self,
            port: &MidiPortId,
            _: Box<dyn MidiInputHandler>,
        ) -> crate::IoResult<Box<dyn MidiInput>> {
            Err(IoError::NotFound(port.0.clone()))
        }
        fn open_output(&self, port: &MidiPortId) -> crate::IoResult<Box<dyn MidiOutput>> {
            Err(IoError::NotFound(port.0.clone()))
        }
        fn set_event_handler(&self, _: MidiEventHandler) {}
        fn host_time_ns(&self) -> u64 {
            0
        }
    }
    let err = NoVirtual.create_virtual_output("x").err();
    assert!(matches!(err, Some(IoError::Unsupported(_))), "got {err:?}");
}
