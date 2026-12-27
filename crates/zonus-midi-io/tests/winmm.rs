//! WinMM on a real Windows. The first tests need no device; the ones that hear what they send need
//! a loop from an output to an input, a cable or a virtual one, named by `ZONUS_TEST_MIDI_OUT` and
//! `ZONUS_TEST_MIDI_IN`:
//!
//! `cargo test -p zonus-midi-io --test winmm -- --ignored --nocapture --test-threads=1`
#![cfg(target_os = "windows")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zonus_io_api::{
    IoError, MidiBackend, MidiDeviceEvent, MidiDirection, MidiEvent, MidiInput, MidiInputHandler,
    MidiOutput, MidiPortId, MidiPortInfo,
};
use zonus_midi_io::WinMmBackend;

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

fn wait(seconds: u64, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn every_port_has_an_id_and_a_name_of_its_own() {
    let ports = WinMmBackend::new().ports().unwrap();
    for (i, p) in ports.iter().enumerate() {
        println!("{:?} {:?} {:?}", p.direction, p.name, p.id.0);
        assert!(!p.is_virtual);
        for q in &ports[..i] {
            assert_ne!(p.id, q.id);
            assert!((p.direction, &p.name) != (q.direction, &q.name), "{p:?}");
        }
    }
    println!("{} ports", ports.len());
}

#[test]
fn an_unknown_port_is_not_found_and_there_are_no_virtual_ones() {
    let midi = WinMmBackend::new();
    let nowhere = MidiPortId("in:nowhere".into());
    let input = midi.open_input(&nowhere, Box::new(Rec(Received::default())));
    assert!(matches!(input.err(), Some(IoError::NotFound(_))));
    assert!(matches!(
        midi.open_output(&nowhere).err(),
        Some(IoError::NotFound(_))
    ));
    assert!(matches!(
        midi.create_virtual_output("Zonus").err(),
        Some(IoError::Unsupported(_))
    ));
}

#[test]
fn the_watcher_starts_and_stops() {
    let midi = WinMmBackend::new();
    midi.set_event_handler(Box::new(|e| println!("{e:?}")));
    std::thread::sleep(Duration::from_millis(700));
    let start = Instant::now();
    drop(midi);
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// The synthesizer that comes with Windows, where the machine has it and an audio device for it.
#[test]
fn an_output_opens_takes_messages_and_closes_at_once() {
    let midi = WinMmBackend::new();
    let ports = midi.ports().unwrap();
    let synth = ports
        .iter()
        .find(|p| p.direction == MidiDirection::Output && p.name.contains("Wavetable"));
    let Some(synth) = synth else {
        println!("skipped: no software synthesizer");
        return;
    };
    let mut out = match midi.open_output(&synth.id) {
        Ok(out) => out,
        Err(e) => {
            println!("skipped: {e}");
            return;
        }
    };
    let now = midi.host_time_ns();
    assert!(matches!(
        out.send_at(now, &[60, 100]),
        Err(IoError::Unsupported(_))
    ));
    out.send_at(now, &[0xB0, 7, 0]).unwrap();
    out.send_at(now, &[0xF0, 0x7E, 0x7F, 0x09, 0x01, 0xF7])
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // Something far ahead does not hold the port open.
    out.send_at(now + 60_000_000_000, &[0x80, 60, 0]).unwrap();
    let start = Instant::now();
    drop(out);
    assert!(start.elapsed() < Duration::from_secs(3));
}

fn named(midi: &WinMmBackend, variable: &str, direction: MidiDirection) -> MidiPortInfo {
    let name = std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}"));
    let ports = midi.ports().unwrap();
    ports
        .iter()
        .find(|p| p.direction == direction && p.name == name)
        .unwrap_or_else(|| panic!("no {direction:?} {name:?} in {ports:#?}"))
        .clone()
}

fn looped(midi: &WinMmBackend) -> (Box<dyn MidiOutput>, Box<dyn MidiInput>, Received) {
    let got = Received::default();
    let input = named(midi, "ZONUS_TEST_MIDI_IN", MidiDirection::Input);
    let input = midi
        .open_input(&input.id, Box::new(Rec(got.clone())))
        .unwrap();
    let output = named(midi, "ZONUS_TEST_MIDI_OUT", MidiDirection::Output);
    (midi.open_output(&output.id).unwrap(), input, got)
}

#[test]
#[ignore = "needs a MIDI loop"]
fn notes_come_back_on_time() {
    let midi = WinMmBackend::new();
    let (mut out, _input, got) = looped(&midi);
    let start = midi.host_time_ns() + 100_000_000;
    let at = |i: u64| start + i * 7_300_000;
    for i in 0..200 {
        out.send_at(at(i), &[0x90, (i % 128) as u8, 100]).unwrap();
    }
    assert!(wait(5, || got.lock().unwrap().len() >= 200));
    let got = got.lock().unwrap();
    let mut late: Vec<i64> = got
        .iter()
        .enumerate()
        .map(|(i, (t, bytes))| {
            assert_eq!(bytes, &[0x90, (i % 128) as u8, 100]);
            *t as i64 - at(i as u64) as i64
        })
        .collect();
    late.sort_unstable();
    let ms = |ns: i64| ns as f64 / 1e6;
    println!(
        "late by {:.3} ms at least, {:.3} ms in the middle, {:.3} ms at most",
        ms(late[0]),
        ms(late[100]),
        ms(late[199])
    );
    assert!(late[0] > -2_000_000 && late[190] < 5_000_000, "{late:?}");
}

#[test]
#[ignore = "needs a MIDI loop"]
fn a_large_sysex_comes_back_whole() {
    let midi = WinMmBackend::new();
    let (mut out, _input, got) = looped(&midi);
    let message: Vec<u8> = [0xF0, 0x7D]
        .into_iter()
        .chain((0..70_000u32).map(|i| (i % 128) as u8))
        .chain([0xF7])
        .collect();
    let start = Instant::now();
    out.send_at(0, &message).unwrap();
    out.send_at(0, &[0x90, 60, 100]).unwrap();
    // A cable takes 22 seconds.
    assert!(wait(40, || got.lock().unwrap().len() >= 2));
    println!("70000 bytes in {:?}", start.elapsed());
    let got = got.lock().unwrap();
    assert_eq!(got[0].1.len(), message.len());
    assert!(got[0].1 == message, "the bytes differ");
    assert_eq!(got[1].1, [0x90, 60, 100]);
}

#[test]
#[ignore = "unplug and replug the input within a minute"]
fn a_device_unplugged_and_plugged_in_is_told() {
    let midi = WinMmBackend::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    midi.set_event_handler(Box::new(move |ev| {
        println!("{ev:?}");
        e.lock().unwrap().push(ev);
    }));
    let port = named(&midi, "ZONUS_TEST_MIDI_IN", MidiDirection::Input);
    let input = midi
        .open_input(&port.id, Box::new(Rec(Received::default())))
        .unwrap();
    println!("unplug it");
    let removed = MidiDeviceEvent::Removed(port.id.clone());
    assert!(wait(30, || events.lock().unwrap().contains(&removed)));
    drop(input);
    println!("plug it in");
    assert!(wait(30, || {
        midi.ports().unwrap().iter().any(|p| p.id == port.id)
    }));
    midi.open_input(&port.id, Box::new(Rec(Received::default())))
        .unwrap();
}
