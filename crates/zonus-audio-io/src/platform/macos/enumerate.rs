//! What the HAL says about its devices, as `DeviceInfo`.

use std::ptr::addr_of;

use objc2_core_audio::{
    AudioObjectID, kAudioDevicePropertyAvailableNominalSampleRates,
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyBufferFrameSizeRange,
    kAudioDevicePropertyDeviceUID, kAudioDevicePropertyNominalSampleRate,
    kAudioDevicePropertyStreamConfiguration, kAudioHardwarePropertyDefaultInputDevice,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyElementName, kAudioObjectPropertyName,
    kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioValueRange};
use zonus_io_api::{
    BackendKind, BufferSizes, ChannelInfo, DeviceId, DeviceInfo, IoError, IoResult,
};

use super::property::{self, address, global};

pub(crate) const SYSTEM: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;

/// Which side of a device: CoreAudio's input or output scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Input,
    Output,
}

impl Side {
    pub fn scope(self) -> u32 {
        match self {
            Side::Input => kAudioObjectPropertyScopeInput,
            Side::Output => kAudioObjectPropertyScopeOutput,
        }
    }
}

pub(crate) fn device_ids() -> IoResult<Vec<AudioObjectID>> {
    property::get_array(SYSTEM, global(kAudioHardwarePropertyDevices))
}

pub(crate) fn default_device(side: Side) -> Option<AudioObjectID> {
    let selector = match side {
        Side::Input => kAudioHardwarePropertyDefaultInputDevice,
        Side::Output => kAudioHardwarePropertyDefaultOutputDevice,
    };
    property::get::<AudioObjectID>(SYSTEM, global(selector))
        .ok()
        .filter(|&d| d != 0)
}

pub(crate) fn uid(device: AudioObjectID) -> IoResult<String> {
    property::get_string(device, global(kAudioDevicePropertyDeviceUID))
}

/// The device whose persistent UID is `id`.
pub(crate) fn find(id: &DeviceId) -> IoResult<AudioObjectID> {
    device_ids()?
        .into_iter()
        .find(|&d| uid(d).is_ok_and(|u| u == id.0))
        .ok_or_else(|| IoError::NotFound(id.0.clone()))
}

/// Channels per device stream on one side, in device channel order (the IOProc's buffer layout).
pub(crate) fn stream_channels(device: AudioObjectID, side: Side) -> IoResult<Vec<usize>> {
    let addr = address(
        kAudioDevicePropertyStreamConfiguration,
        side.scope(),
        kAudioObjectPropertyElementMain,
    );
    let words = property::get_bytes(device, addr)?;
    let bytes = words.len() * 8;
    let list = words.as_ptr().cast::<AudioBufferList>();
    // SAFETY: the HAL wrote an AudioBufferList of `bytes` bytes into an 8-aligned buffer; every
    // AudioBuffer read is checked to lie inside it.
    unsafe {
        let count = (*list).mNumberBuffers as usize;
        let first = addr_of!((*list).mBuffers).cast::<AudioBuffer>();
        let offset = first as usize - list as usize;
        let fits = offset + count * std::mem::size_of::<AudioBuffer>() <= bytes;
        if !fits {
            return Err(IoError::Backend(format!(
                "stream configuration of device {device}: {count} buffers in {bytes} bytes"
            )));
        }
        Ok((0..count)
            .map(|i| (*first.add(i)).mNumberChannels as usize)
            .collect())
    }
}

fn channel_names(device: AudioObjectID, side: Side, count: usize) -> Vec<ChannelInfo> {
    (0..count)
        .map(|c| {
            // Element 0 is the main element; channel n is element n + 1.
            let addr = address(kAudioObjectPropertyElementName, side.scope(), c as u32 + 1);
            let name = property::get_string(device, addr)
                .ok()
                .filter(|n| !n.trim().is_empty());
            ChannelInfo { name }
        })
        .collect()
}

/// The rates a device can be set to. A range the HAL reports as `min == max` is one rate; a wider
/// range stands for the standard rates inside it.
pub(crate) fn expand_rates(ranges: &[(f64, f64)]) -> Vec<u32> {
    const STANDARD: [u32; 16] = [
        8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 64_000, 88_200, 96_000, 176_400,
        192_000, 352_800, 384_000, 705_600, 768_000,
    ];
    let mut rates: Vec<u32> = Vec::new();
    for &(min, max) in ranges {
        if (max - min).abs() < 0.5 {
            rates.push(min.round() as u32);
        } else {
            rates.extend(
                STANDARD
                    .iter()
                    .filter(|&&r| (min - 0.5..=max + 0.5).contains(&(r as f64))),
            );
        }
    }
    rates.sort_unstable();
    rates.dedup();
    rates
}

pub(crate) fn nominal_rate(device: AudioObjectID) -> IoResult<f64> {
    property::get::<f64>(device, global(kAudioDevicePropertyNominalSampleRate))
}

pub(crate) fn buffer_frames(device: AudioObjectID) -> IoResult<u32> {
    property::get::<u32>(device, global(kAudioDevicePropertyBufferFrameSize))
}

pub(crate) fn info(device: AudioObjectID) -> IoResult<DeviceInfo> {
    let n_in: usize = stream_channels(device, Side::Input)?.iter().sum();
    let n_out: usize = stream_channels(device, Side::Output)?.iter().sum();
    let ranges: Vec<AudioValueRange> = property::get_array(
        device,
        global(kAudioDevicePropertyAvailableNominalSampleRates),
    )?;
    let ranges: Vec<(f64, f64)> = ranges.iter().map(|r| (r.mMinimum, r.mMaximum)).collect();
    let frames: AudioValueRange =
        property::get(device, global(kAudioDevicePropertyBufferFrameSizeRange))?;
    Ok(DeviceInfo {
        id: DeviceId(uid(device)?),
        name: property::get_string(device, global(kAudioObjectPropertyName))?,
        backend: BackendKind::CoreAudio,
        inputs: channel_names(device, Side::Input, n_in),
        outputs: channel_names(device, Side::Output, n_out),
        sample_rates: expand_rates(&ranges),
        buffer_sizes: BufferSizes::Range {
            min: frames.mMinimum.round() as u32,
            max: frames.mMaximum.round() as u32,
        },
        default_sample_rate: nominal_rate(device)?.round() as u32,
        default_buffer_frames: buffer_frames(device)?,
        is_default_input: n_in > 0 && default_device(Side::Input) == Some(device),
        is_default_output: n_out > 0 && default_device(Side::Output) == Some(device),
        // One device, one IOProc: whatever has both sides runs them on one clock.
        supports_duplex: n_in > 0 && n_out > 0,
    })
}

#[cfg(test)]
mod tests {
    use super::expand_rates;

    #[test]
    fn rates_from_discrete_values_and_ranges() {
        let got = expand_rates(&[
            (44_100.0, 44_100.0),
            (48_000.0, 48_000.0),
            (88_200.0, 96_000.0),
        ]);
        assert_eq!(got, vec![44_100, 48_000, 88_200, 96_000]);
        let got = expand_rates(&[(8_000.0, 48_000.0)]);
        assert_eq!(
            got,
            vec![8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000],
            "a continuous range offers the standard rates inside it"
        );
    }
}
