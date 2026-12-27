//! The ports WinMM lists now.

use windows::Win32::Media::Audio::{
    HMIDIIN, HMIDIOUT, MIDIINCAPSW, MIDIOUTCAPSW, midiInGetDevCapsW, midiInGetNumDevs,
    midiInMessage, midiOutGetDevCapsW, midiOutGetNumDevs, midiOutMessage,
};
use windows::Win32::Media::MMSYSERR_NOERROR;
use windows::Win32::Media::Multimedia::{DRV_QUERYDEVICEINTERFACE, DRV_QUERYDEVICEINTERFACESIZE};
use zonus_io_api::{IoError, IoResult, MidiDirection, MidiPortId, MidiPortInfo};

use super::sys::index_as_handle;
use crate::naming::{Described, identify};

/// Every port, the inputs first.
pub(crate) fn all() -> Vec<MidiPortInfo> {
    [MidiDirection::Input, MidiDirection::Output]
        .into_iter()
        .flat_map(list)
        .map(|(_, info)| info)
        .collect()
}

/// A port's place in WinMM's list, good until a device comes or goes, and what it is.
pub(crate) fn find(id: &MidiPortId, direction: MidiDirection) -> IoResult<(u32, MidiPortInfo)> {
    list(direction)
        .into_iter()
        .find(|(_, info)| info.id == *id)
        .ok_or_else(|| IoError::NotFound(id.0.clone()))
}

fn list(direction: MidiDirection) -> Vec<(u32, MidiPortInfo)> {
    // SAFETY: neither takes anything.
    let (count, prefix) = match direction {
        MidiDirection::Input => (unsafe { midiInGetNumDevs() }, "in"),
        MidiDirection::Output => (unsafe { midiOutGetNumDevs() }, "out"),
    };
    // A device may go between the count and the question; it is left out then.
    let (indices, described): (Vec<u32>, Vec<Described>) = (0..count)
        .filter_map(|index| {
            let name = name(index, direction)?;
            let interface = interface(index, direction);
            Some((index, Described { name, interface }))
        })
        .unzip();
    indices
        .into_iter()
        .zip(identify(prefix, &described))
        .map(|(index, (id, name))| {
            let info = MidiPortInfo {
                id: MidiPortId(id),
                name,
                direction,
                is_virtual: false,
            };
            (index, info)
        })
        .collect()
}

fn name(index: u32, direction: MidiDirection) -> Option<String> {
    let (code, name) = match direction {
        MidiDirection::Input => {
            let mut caps = MIDIINCAPSW::default();
            let size = size_of::<MIDIINCAPSW>() as u32;
            // SAFETY: a valid out pointer of the size given.
            let code = unsafe { midiInGetDevCapsW(index as usize, &mut caps, size) };
            (code, { caps.szPname })
        }
        MidiDirection::Output => {
            let mut caps = MIDIOUTCAPSW::default();
            let size = size_of::<MIDIOUTCAPSW>() as u32;
            // SAFETY: a valid out pointer of the size given.
            let code = unsafe { midiOutGetDevCapsW(index as usize, &mut caps, size) };
            (code, { caps.szPname })
        }
    };
    (code == MMSYSERR_NOERROR).then(|| text(&name))
}

/// The path of the device behind a port; the software synthesizer, for one, has none.
fn interface(index: u32, direction: MidiDirection) -> Option<String> {
    let ask = |message: u32, a: usize, b: usize| {
        let handle = index_as_handle(index);
        // SAFETY: both messages take a pointer and a size, which the two calls below give.
        let code = unsafe {
            match direction {
                MidiDirection::Input => {
                    midiInMessage(Some(HMIDIIN(handle)), message, Some(a), Some(b))
                }
                MidiDirection::Output => {
                    midiOutMessage(Some(HMIDIOUT(handle)), message, Some(a), Some(b))
                }
            }
        };
        code == MMSYSERR_NOERROR
    };
    let mut bytes = 0u32;
    if !ask(DRV_QUERYDEVICEINTERFACESIZE, (&raw mut bytes) as usize, 0) {
        return None;
    }
    let mut path = vec![0u16; (bytes as usize).div_ceil(2)];
    if path.is_empty()
        || !ask(
            DRV_QUERYDEVICEINTERFACE,
            path.as_mut_ptr() as usize,
            bytes as usize,
        )
    {
        return None;
    }
    Some(text(&path)).filter(|p| !p.is_empty())
}

fn text(utf16: &[u16]) -> String {
    let end = utf16.iter().position(|&c| c == 0).unwrap_or(utf16.len());
    String::from_utf16_lossy(&utf16[..end])
}
