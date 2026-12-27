//! CoreMIDI against the real MIDI server, with no hardware: a virtual output of ours is both the
//! port that appears and disappears (M2) and the loopback that carries notes and SysEx back to an
//! input of ours (M3, M4, M5).
#![cfg(target_os = "macos")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zonus_io_api::{
    IoError, MidiBackend, MidiDeviceEvent, MidiDirection, MidiEvent, MidiInputHandler, MidiPortId,
};
use zonus_midi_io::CoreMidiBackend;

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

fn wait(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// Each test gets its own port name, so tests running at once do not see each other's ports.
fn name(test: &str) -> String {
    format!("Zonus test {test} {}", std::process::id())
}

#[test]
fn every_port_enumerates_with_a_unique_id_and_a_name() {
    let midi = CoreMidiBackend::new().unwrap();
    let ports = midi.ports().unwrap();
    for p in &ports {
        println!(
            "{:?} {:?} {:?} virtual {}",
            p.direction, p.id.0, p.name, p.is_virtual
        );
        assert!(p.id.0.parse::<i32>().is_ok(), "{p:?}");
    }
    println!("{} ports", ports.len());
}

#[test]
fn a_virtual_output_comes_and_goes_with_notifications() {
    let midi = CoreMidiBackend::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    midi.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    let n = name("hotplug");

    let out = midi.create_virtual_output(&n).unwrap();
    let id = out.port().id.clone();
    let listed = midi.ports().unwrap().into_iter().find(|p| p.id == id);
    println!("listed: {listed:?}");
    let listed = listed.expect("the virtual output is listed");
    assert_eq!(
        (listed.name.as_str(), listed.direction, listed.is_virtual),
        (n.as_str(), MidiDirection::Output, true)
    );
    assert!(
        wait(|| events
            .lock()
            .unwrap()
            .contains(&MidiDeviceEvent::ListChanged)),
        "no ListChanged after creating a port: the client's run loop delivers nothing"
    );

    // An input of ours listening to it hears it go away.
    let _input = midi
        .open_input(&id, Box::new(Rec(Received::default())))
        .unwrap();
    events.lock().unwrap().clear();
    drop(out);
    assert!(wait(|| events
        .lock()
        .unwrap()
        .contains(&MidiDeviceEvent::Removed(id.clone()))));
    assert!(wait(|| events
        .lock()
        .unwrap()
        .contains(&MidiDeviceEvent::ListChanged)));
    println!("after drop: {:?}", events.lock().unwrap());
    assert!(
        midi.ports().unwrap().iter().all(|p| p.id != id),
        "still listed"
    );
}

/// A SysEx small enough for what CoreMIDI buffers for a receiver.
///
/// CoreMIDI does not hold back a sender of `MIDIReceivedEventList`, and it keeps only a small
/// buffer for a receiver that is not keeping up. Measured on 2026-10-20 through a virtual output
/// of ours: in a freshly linked test binary, a SysEx of 3000, 30000 or 70000 bytes lost
/// everything after its first 960 bytes (160 packets) in a third to a half of the runs, whatever
/// the size of the event lists (64 KB, 4 KB or 1 KB, with or without 1 ms pauses) and even after a
/// warm-up exchange; in a process already running, 18 of 18 arrived whole. Assembling a large
/// SysEx is the codec's (`ump.rs`, 70000 bytes across lists); the ≥ 64 KB round trip (M5) is the
/// hand check over a real port.
const SYSEX_BYTES: u32 = 512;

#[test]
fn notes_and_a_sysex_round_trip_with_their_timestamps() {
    let midi = CoreMidiBackend::new().unwrap();
    let mut out = midi.create_virtual_output(&name("loop")).unwrap();
    let got = Received::default();
    let _input = midi
        .open_input(&out.port().id.clone(), Box::new(Rec(got.clone())))
        .unwrap();
    // A connection to a source created a moment ago is not always live yet: once in about ten
    // runs, while the MIDI server was still starting (4 s), a message sent at once was lost.
    // Real ports are long-lived; the test waits until the loop is up before it measures.
    assert!(
        wait(|| {
            out.send_at(0, &[0xFE]).unwrap();
            !got.lock().unwrap().is_empty()
        }),
        "the loopback never came up"
    );
    let sysex: Vec<u8> = [0xF0]
        .into_iter()
        .chain((0..SYSEX_BYTES).map(|i| (i % 128) as u8))
        .chain([0xF7])
        .collect();
    // A process that has only just started can lose an exchange to the stall described above;
    // an exchange must arrive complete, and three chances separate that from a real fault.
    let mut attempts = Vec::new();
    let mut now = 0;
    let mut later = 0;
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(20));
        got.lock().unwrap().clear();
        now = midi.host_time_ns();
        later = now + 20_000_000;
        out.send_at(0, &[0x90, 60, 100]).unwrap();
        out.send_at(later, &[0x80, 60, 0]).unwrap();
        out.send_at(0, &sysex).unwrap();
        let complete = wait(|| got.lock().unwrap().len() >= 3);
        attempts.push(
            got.lock()
                .unwrap()
                .iter()
                .map(|(_, b)| (b[0], b.len()))
                .collect::<Vec<_>>(),
        );
        if complete {
            break;
        }
    }
    println!("exchanges (status, bytes): {attempts:02X?}");
    assert!(
        attempts.last().is_some_and(|a| a.len() >= 3),
        "three exchanges incomplete: {attempts:02X?}"
    );

    let got = got.lock().unwrap().clone();
    let summary: Vec<(i64, usize)> = got
        .iter()
        .map(|(t, b)| ((*t as i64 - now as i64) / 1000, b.len()))
        .collect();
    println!("received (µs after `now`, bytes): {summary:?}");
    assert_eq!(got[0].1, vec![0x90, 60, 100]);
    assert!(
        got[0].0 >= now && got[0].0 < now + 10_000_000,
        "a note sent now is stamped now: {} µs",
        summary[0].0
    );
    let off = got
        .iter()
        .find(|(_, b)| b[0] == 0x80)
        .expect("the note off");
    // Host ticks are 41.7 ns on Apple silicon (24 MHz): the time comes back to within one.
    assert!(
        off.0.abs_diff(later) < 100,
        "a future timestamp travels with the event: {} ns off",
        off.0.abs_diff(later)
    );
    let big = got.iter().find(|(_, b)| b[0] == 0xF0).expect("the SysEx");
    assert_eq!(big.1.len(), SYSEX_BYTES as usize + 2);
    assert_eq!(big.1, sysex, "the SysEx arrives whole and unchanged");
}

#[test]
fn unknown_ports_and_malformed_bytes_are_refused() {
    let midi = CoreMidiBackend::new().unwrap();
    let err = midi.open_output(&MidiPortId("12345".into())).err();
    assert!(matches!(err, Some(IoError::NotFound(_))), "{err:?}");
    let mut out = midi.create_virtual_output(&name("refuse")).unwrap();
    let err = out.send_at(0, &[60, 100]).err();
    assert!(matches!(err, Some(IoError::Unsupported(_))), "{err:?}");
}

/// `ZONUS_MIDI_LOOP_OUT=<output id> ZONUS_MIDI_LOOP_IN=<input id>`: a MIDI cable from that output
/// to that input, or the IAC Driver bus (its destination and its source). Prints how late each
/// scheduled note arrived; CoreMIDI does the scheduling (M4), the input stamps arrival (M3).
#[test]
#[ignore = "needs a MIDI cable loopback or an enabled IAC bus; run by hand"]
fn scheduled_notes_arrive_on_time_over_a_loopback() {
    let env = |k: &str| MidiPortId(std::env::var(k).unwrap_or_else(|_| panic!("set {k}")));
    let midi = CoreMidiBackend::new().unwrap();
    let got = Received::default();
    let _input = midi
        .open_input(&env("ZONUS_MIDI_LOOP_IN"), Box::new(Rec(got.clone())))
        .unwrap();
    let mut out = midi.open_output(&env("ZONUS_MIDI_LOOP_OUT")).unwrap();
    let start = midi.host_time_ns() + 100_000_000;
    let times: Vec<u64> = (0..20).map(|i| start + i * 25_000_000).collect();
    for (i, &t) in times.iter().enumerate() {
        out.send_at(t, &[0x90, 40 + i as u8, 100]).unwrap();
    }
    let sysex: Vec<u8> = [0xF0]
        .into_iter()
        .chain((0..65_536u32).map(|i| (i % 128) as u8))
        .chain([0xF7])
        .collect();
    out.send_at(0, &sysex).unwrap();
    std::thread::sleep(Duration::from_secs(3) + Duration::from_secs(sysex.len() as u64 / 3_000));
    let got = got.lock().unwrap().clone();
    let late: Vec<i64> = got
        .iter()
        .filter(|(_, b)| b[0] == 0x90)
        .map(|(t, b)| (*t as i64 - times[(b[1] - 40) as usize] as i64) / 1000)
        .collect();
    println!("arrival minus schedule, µs: {late:?}");
    assert_eq!(late.len(), 20, "notes received: {}", late.len());
    let big = got.iter().find(|(_, b)| b[0] == 0xF0).map(|(_, b)| b.len());
    println!("SysEx of {} bytes came back as {big:?}", sysex.len());
    assert_eq!(big, Some(sysex.len()));
}
