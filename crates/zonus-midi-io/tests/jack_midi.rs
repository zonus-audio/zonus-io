//! JACK MIDI against a running server (`docker/linux/run.sh` starts one). M1–M5 on Linux, as far
//! as JACK carries them: a SysEx larger than a cycle's MIDI buffer cannot pass and is counted.
#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zonus_io_api::{
    MidiBackend, MidiDeviceEvent, MidiDirection, MidiEvent, MidiInputHandler, MidiOutput,
    MidiPortId,
};
use zonus_midi_io::JackMidiBackend;

type Received = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;

struct Rec(Received);

impl MidiInputHandler for Rec {
    fn receive(&mut self, ev: MidiEvent<'_>) {
        // A test recorder; the real handler copies into a lock-free queue.
        self.0
            .lock()
            .unwrap()
            .push((ev.host_time_ns, ev.bytes.to_vec()));
    }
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

#[test]
#[ignore = "needs a running JACK server; docker/linux/run.sh starts one"]
fn notes_and_sysex_loop_back_through_a_virtual_output_on_time() {
    let midi = JackMidiBackend::new().unwrap();
    let mut out = midi.create_virtual_output("Zonus click").unwrap();
    let id = out.port().id.clone();
    let listed = midi.ports().unwrap().into_iter().find(|p| p.id == id);
    println!("virtual: {listed:?}");
    let listed = listed.expect("listed");
    assert_eq!(
        (listed.direction, listed.is_virtual),
        (MidiDirection::Output, true)
    );
    let got = Received::default();
    let _input = midi.open_input(&id, Box::new(Rec(got.clone()))).unwrap();
    std::thread::sleep(Duration::from_millis(50));

    let now = midi.host_time_ns();
    let later = now + 50_000_000;
    // In time order, as `send_at`'s contract asks: JACK's queue holds a later-sent message
    // behind an earlier-sent one with a later time.
    out.send_at(now, &[0x90, 60, 100]).unwrap();
    let sysex: Vec<u8> = [0xF0]
        .into_iter()
        .chain((0..1000u32).map(|i| (i % 128) as u8))
        .chain([0xF7])
        .collect();
    out.send_at(now, &sysex).unwrap();
    out.send_at(later, &[0x80, 60, 0]).unwrap();
    assert!(
        wait(|| got.lock().unwrap().len() >= 3),
        "got {}",
        got.lock().unwrap().len()
    );
    let got = got.lock().unwrap().clone();
    let late: Vec<(i64, usize)> = got
        .iter()
        .map(|(t, b)| ((*t as i64 - now as i64) / 1000, b.len()))
        .collect();
    println!("received (µs after now, bytes): {late:?}");
    let off = got.iter().find(|(_, b)| b[0] == 0x80).unwrap();
    // Sent on its frame of the sending cycle, stamped as the receiving cycle's start plus its
    // frame. Both starts are clock readings at wake-up, and the dummy driver in a container
    // without real-time scheduling wakes 0.4 to 27 ms apart: measured 72 µs and 7.2 ms in two
    // runs. The bound is that spread; the precision is checked by hand on a real JACK server.
    assert!(
        off.0.abs_diff(later) < 30_000_000,
        "the note off is {} µs off",
        off.0.abs_diff(later) / 1000
    );
    assert_eq!(got.iter().find(|(_, b)| b[0] == 0xF0).unwrap().1, sysex);
}

#[test]
#[ignore = "needs a running JACK server; docker/linux/run.sh starts one"]
fn a_sysex_larger_than_a_cycle_is_counted_not_lost_silently() {
    let midi = JackMidiBackend::new().unwrap();
    let (helper, _) = jack::Client::new("sink", jack::ClientOptions::NO_START_SERVER).unwrap();
    let _sink = helper.register_port("in", jack::MidiIn::default()).unwrap();
    let helper = helper.activate_async((), ()).unwrap();
    let mut out = midi
        .open_output_port(&MidiPortId("sink:in".into()))
        .unwrap();
    let big: Vec<u8> = [0xF0]
        .into_iter()
        .chain((0..70_000u32).map(|i| (i % 128) as u8))
        .chain([0xF7])
        .collect();
    out.send_at(0, &big).unwrap();
    assert!(wait(|| out.dropped() == 1), "dropped {}", out.dropped());
    println!(
        "a 70002-byte SysEx over JACK MIDI: dropped and counted ({})",
        out.dropped()
    );
    drop(helper);
}

#[test]
#[ignore = "needs a running JACK server; docker/linux/run.sh starts one"]
fn a_port_appearing_and_leaving_is_announced() {
    let midi = JackMidiBackend::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    midi.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    let (helper, _) = jack::Client::new("keys", jack::ClientOptions::NO_START_SERVER).unwrap();
    let _port = helper
        .register_port("out", jack::MidiOut::default())
        .unwrap();
    let helper = helper.activate_async((), ()).unwrap();
    assert!(wait(|| events
        .lock()
        .unwrap()
        .contains(&MidiDeviceEvent::ListChanged)));
    let id = MidiPortId("keys:out".into());
    let info = midi
        .ports()
        .unwrap()
        .into_iter()
        .find(|p| p.id == id)
        .expect("listed");
    assert_eq!(info.direction, MidiDirection::Input);
    let _input = midi
        .open_input(&id, Box::new(Rec(Received::default())))
        .unwrap();
    events.lock().unwrap().clear();
    drop(helper);
    assert!(
        wait(|| events
            .lock()
            .unwrap()
            .contains(&MidiDeviceEvent::Removed(id.clone()))),
        "events: {:?}",
        events.lock().unwrap()
    );
}
