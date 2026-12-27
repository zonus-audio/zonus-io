//! The ALSA sequencer against the kernel's (`docker/linux/run.sh` passes `/dev/snd/seq` in):
//! M1–M5 on Linux with no hardware, through a virtual output of ours.
#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zonus_io_api::{MidiBackend, MidiDeviceEvent, MidiDirection, MidiEvent, MidiInputHandler};
use zonus_midi_io::AlsaMidiBackend;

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
    while start.elapsed() < Duration::from_secs(5) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
#[ignore = "needs /dev/snd/seq; docker/linux/run.sh passes it in"]
fn notes_on_time_and_a_70000_byte_sysex_loop_back() {
    let midi = AlsaMidiBackend::new().unwrap();
    for p in midi.ports().unwrap() {
        println!("{p:?}");
    }
    let mut out = midi.create_virtual_output("Zonus click").unwrap();
    let id = out.port().id.clone();
    let listed = midi
        .ports()
        .unwrap()
        .into_iter()
        .find(|p| p.id == id)
        .expect("listed");
    assert_eq!(
        (listed.direction, listed.is_virtual),
        (MidiDirection::Output, true)
    );
    let got = Received::default();
    let _input = midi.open_input(&id, Box::new(Rec(got.clone()))).unwrap();

    let now = midi.host_time_ns();
    let later = now + 50_000_000;
    out.send_at(0, &[0x90, 60, 100]).unwrap();
    out.send_at(later, &[0x80, 60, 0]).unwrap();
    let sysex: Vec<u8> = [0xF0]
        .into_iter()
        .chain((0..70_000u32).map(|i| (i % 128) as u8))
        .chain([0xF7])
        .collect();
    out.send_at(0, &sysex).unwrap();
    let all = wait(|| got.lock().unwrap().len() >= 3);
    let seen: Vec<(i64, u8, usize)> = got
        .lock()
        .unwrap()
        .iter()
        .map(|(t, b)| ((*t as i64 - now as i64) / 1000, b[0], b.len()))
        .collect();
    assert!(all, "received (µs after now, status, bytes): {seen:02X?}");
    let got = got.lock().unwrap().clone();
    let summary: Vec<(i64, usize)> = got
        .iter()
        .map(|(t, b)| ((*t as i64 - now as i64) / 1000, b.len()))
        .collect();
    println!("received (µs after now, bytes): {summary:?}");
    let off = got.iter().find(|(_, b)| b[0] == 0x80).unwrap();
    let error_us = off.0.abs_diff(later) / 1000;
    println!("the note scheduled 50 ms ahead arrived {error_us} µs from its time");
    // Measured in the Docker VM (no real-time scheduling): 1.9 to 2.6 ms late, the queue timer's
    // grain and the reader's wake-up; a real machine is checked by hand.
    assert!(error_us < 5_000, "scheduled delivery {error_us} µs off");
    println!("input pool and overruns: {:?}", midi.input_health());
    let big = got.iter().find(|(_, b)| b[0] == 0xF0).unwrap();
    assert_eq!(big.1.len(), 70_002);
    assert_eq!(big.1, sysex, "the SysEx arrives whole");
}

#[test]
#[ignore = "needs /dev/snd/seq; docker/linux/run.sh passes it in"]
fn another_apps_port_appearing_and_leaving_is_announced() {
    let midi = AlsaMidiBackend::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    midi.set_event_handler(Box::new(move |ev| e.lock().unwrap().push(ev)));
    // Another application: a second backend has clients of its own.
    let other = AlsaMidiBackend::new().unwrap();
    let theirs = other.create_virtual_output("Their keys").unwrap();
    assert!(wait(|| events
        .lock()
        .unwrap()
        .contains(&MidiDeviceEvent::ListChanged)));
    let id = theirs.port().id.clone();
    let info = midi
        .ports()
        .unwrap()
        .into_iter()
        .find(|p| p.id == id && p.direction == MidiDirection::Input);
    assert!(info.is_some(), "their port is an input to us");
    let _input = midi
        .open_input(&id, Box::new(Rec(Received::default())))
        .unwrap();
    events.lock().unwrap().clear();
    drop(theirs);
    assert!(
        wait(|| events
            .lock()
            .unwrap()
            .contains(&MidiDeviceEvent::Removed(id.clone()))),
        "events: {:?}",
        events.lock().unwrap()
    );
}
