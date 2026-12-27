//! WASAPI's endpoints as Zonus devices.
//!
//! An endpoint is one direction of one piece of hardware ("Speakers (Realtek(R) Audio)",
//! "Microphone (USB Audio CODEC)"), so a device here has inputs or outputs, never both, and no
//! duplex. Each active endpoint is offered twice, under its own name, by two drivers
//! ([`BackendKind::Wasapi`] and [`BackendKind::WasapiExclusive`]):
//!
//! - **shared** (its endpoint id): through the Windows audio engine, at the engine's rate (the mix
//!   format the user set in the Sound control panel), mixed with the other programs. Any buffer
//!   size: the stream runs the callback in blocks of that size inside the engine's own period.
//! - **exclusive** (`exclusive:` and the endpoint id): the hardware alone, at any rate it takes in a
//!   format of [`PREFERRED`](super::format::PREFERRED), with a period of the stream's own. Offered
//!   when at least one standard rate opens.
//!
//! Channels are named from the endpoint's speaker mask where it has one ("Front Left").

use wasapi::{Device, DeviceEnumerator, DeviceState, Direction, Role, WaveFormat};
use zonus_io_api::{BackendKind, BufferSizes, ChannelInfo, DeviceId, DeviceInfo};

use super::format::{PREFERRED, SampleFormat};

/// The prefix of an exclusive device's id.
pub(crate) const EXCLUSIVE: &str = "exclusive:";
/// The standard rates an exclusive device is probed at.
pub(crate) const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// The buffer sizes a shared stream takes: the callback runs in blocks of it.
pub(crate) const SHARED_MIN: u32 = 16;
pub(crate) const MAX_FRAMES: u32 = 4096;

/// Which way an endpoint is driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Shared,
    Exclusive,
}

/// The endpoint and mode a device id names.
pub(crate) fn parse(id: &DeviceId) -> (&str, Mode) {
    match id.0.strip_prefix(EXCLUSIVE) {
        Some(endpoint) => (endpoint, Mode::Exclusive),
        None => (&id.0, Mode::Shared),
    }
}

pub(crate) fn exclusive_id(endpoint: &str) -> DeviceId {
    DeviceId(format!("{EXCLUSIVE}{endpoint}"))
}

/// 100-ns units to frames at `rate`, rounded.
pub(crate) fn hns_to_frames(hns: i64, rate: u32) -> u32 {
    ((hns as f64 * f64::from(rate) / 10_000_000.0).round() as u32).max(1)
}

/// Frames at `rate` to 100-ns units.
pub(crate) fn frames_to_hns(frames: u32, rate: u32) -> i64 {
    (f64::from(frames) * 10_000_000.0 / f64::from(rate)).round() as i64
}

/// The speaker positions of a channel mask, in bit order (ksmedia.h's `SPEAKER_*`).
const SPEAKERS: [&str; 18] = [
    "Front Left",
    "Front Right",
    "Front Center",
    "LFE",
    "Back Left",
    "Back Right",
    "Front Left of Center",
    "Front Right of Center",
    "Back Center",
    "Side Left",
    "Side Right",
    "Top Center",
    "Top Front Left",
    "Top Front Center",
    "Top Front Right",
    "Top Back Left",
    "Top Back Center",
    "Top Back Right",
];

/// `channels` channels named from `mask`: channel `i` is the `i`-th bit set. Channels beyond the
/// mask's bits are unnamed.
pub(crate) fn channel_infos(channels: usize, mask: u32) -> Vec<ChannelInfo> {
    let mut names = SPEAKERS
        .iter()
        .enumerate()
        .filter(|(bit, _)| mask & (1 << bit) != 0)
        .map(|(_, n)| Some((*n).to_string()));
    (0..channels)
        .map(|_| ChannelInfo {
            name: names.next().flatten(),
        })
        .collect()
}

/// The channel count and mask an endpoint runs with: the format the user set for it, else the
/// engine's mix format.
fn layout(device: &Device, mix: &WaveFormat) -> (usize, u32) {
    let f = device.get_device_format().unwrap_or_else(|_| mix.clone());
    (f.get_nchannels() as usize, f.get_dwchannelmask())
}

/// The first format of [`PREFERRED`] the endpoint takes exclusively at `rate`, with the wave
/// format it accepted (its channel mask may differ from the one asked).
pub(crate) fn exclusive_format(
    client: &wasapi::AudioClient,
    rate: u32,
    channels: usize,
    mask: u32,
) -> Option<(SampleFormat, WaveFormat)> {
    PREFERRED.into_iter().find_map(|f| {
        client
            .is_supported_exclusive_with_quirks(&f.wave(rate, channels, Some(mask)))
            .ok()
            .map(|w| (f, w))
    })
}

fn sides(direction: Direction, channels: Vec<ChannelInfo>) -> (Vec<ChannelInfo>, Vec<ChannelInfo>) {
    match direction {
        Direction::Capture => (channels, Vec::new()),
        Direction::Render => (Vec::new(), channels),
    }
}

/// One endpoint as its shared and (where it opens) its exclusive device.
fn describe(device: &Device, default: bool) -> Option<(DeviceInfo, Option<DeviceInfo>)> {
    let endpoint = device.get_id().ok()?;
    let name = device
        .get_friendlyname()
        .unwrap_or_else(|_| endpoint.clone());
    let direction = device.get_direction();
    let client = device.get_iaudioclient().ok()?;
    let mix = client.get_mixformat().ok()?;
    let (default_period, min_period) = client.get_device_period().ok()?;
    let rate = mix.get_samplespersec();
    let (inputs, outputs) = sides(
        direction,
        channel_infos(mix.get_nchannels() as usize, mix.get_dwchannelmask()),
    );
    let is_input = direction == Direction::Capture;
    let shared = DeviceInfo {
        id: DeviceId(endpoint.clone()),
        name: name.clone(),
        backend: BackendKind::Wasapi,
        inputs,
        outputs,
        sample_rates: vec![rate],
        buffer_sizes: BufferSizes::Range {
            min: SHARED_MIN,
            max: MAX_FRAMES,
        },
        default_sample_rate: rate,
        default_buffer_frames: hns_to_frames(default_period, rate).clamp(SHARED_MIN, MAX_FRAMES),
        is_default_input: default && is_input,
        is_default_output: default && !is_input,
        supports_duplex: false,
    };

    let (channels, mask) = layout(device, &mix);
    let rates: Vec<u32> = RATES
        .into_iter()
        .filter(|&r| exclusive_format(&client, r, channels, mask).is_some())
        .collect();
    let exclusive = (!rates.is_empty()).then(|| {
        let device_rate = device
            .get_device_format()
            .map(|f| f.get_samplespersec())
            .unwrap_or(rate);
        let default_rate = [device_rate, 48_000, 44_100]
            .into_iter()
            .find(|r| rates.contains(r))
            .unwrap_or(rates[0]);
        let min = hns_to_frames(min_period, default_rate).min(MAX_FRAMES);
        let (inputs, outputs) = sides(direction, channel_infos(channels, mask));
        DeviceInfo {
            id: exclusive_id(&endpoint),
            name: name.clone(),
            backend: BackendKind::WasapiExclusive,
            inputs,
            outputs,
            sample_rates: rates,
            buffer_sizes: BufferSizes::Range {
                min,
                max: MAX_FRAMES,
            },
            default_sample_rate: default_rate,
            default_buffer_frames: hns_to_frames(default_period, default_rate)
                .clamp(min, MAX_FRAMES),
            is_default_input: false,
            is_default_output: false,
            supports_duplex: false,
        }
    });
    Some((shared, exclusive))
}

/// Every active endpoint, outputs first, the default of each direction first among its own; the
/// shared devices before the exclusive ones. Runs on a COM (MTA) thread.
pub(crate) fn device_infos() -> Vec<DeviceInfo> {
    let Ok(enumerator) = DeviceEnumerator::new() else {
        return Vec::new();
    };
    let mut shared = Vec::new();
    let mut exclusive = Vec::new();
    for direction in [Direction::Render, Direction::Capture] {
        let default_id = enumerator
            .get_default_device_for_role(&direction, &Role::Console)
            .and_then(|d| d.get_id())
            .ok();
        let Ok(collection) = enumerator.get_device_collection(&direction) else {
            continue;
        };
        let mut found: Vec<(bool, DeviceInfo, Option<DeviceInfo>)> = Vec::new();
        for device in collection.into_iter().flatten() {
            if !matches!(device.get_state(), Ok(DeviceState::Active)) {
                continue;
            }
            let is_default = default_id.is_some() && device.get_id().ok() == default_id;
            if let Some((s, e)) = describe(&device, is_default) {
                found.push((is_default, s, e));
            }
        }
        found.sort_by_key(|(d, ..)| !*d);
        for (_, s, e) in found {
            shared.push(s);
            exclusive.extend(e);
        }
    }
    shared.extend(exclusive);
    shared
}

/// Whether `endpoint` is present and active, with its shared rate now. Runs on a COM thread.
pub(crate) fn endpoint_rate(endpoint: &str) -> Option<u32> {
    let device = DeviceEnumerator::new().ok()?.get_device(endpoint).ok()?;
    if !matches!(device.get_state(), Ok(DeviceState::Active)) {
        return None;
    }
    let client = device.get_iaudioclient().ok()?;
    client.get_mixformat().ok().map(|f| f.get_samplespersec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_are_named_from_the_speaker_mask() {
        // 5.1 (KSAUDIO_SPEAKER_5POINT1: FL FR FC LFE BL BR), and a seventh channel the mask lacks.
        let names: Vec<_> = channel_infos(7, 0x3F).into_iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            [
                Some("Front Left"),
                Some("Front Right"),
                Some("Front Center"),
                Some("LFE"),
                Some("Back Left"),
                Some("Back Right"),
                None
            ]
            .map(|n| n.map(String::from))
        );
        assert!(channel_infos(2, 0).iter().all(|c| c.name.is_none()));
    }

    #[test]
    fn a_device_id_names_its_endpoint_and_mode() {
        let endpoint = "{0.0.0.00000000}.{aaaa}";
        assert_eq!(parse(&DeviceId(endpoint.into())), (endpoint, Mode::Shared));
        assert_eq!(parse(&exclusive_id(endpoint)), (endpoint, Mode::Exclusive));
    }

    #[test]
    fn periods_and_frames_convert_both_ways() {
        assert_eq!(hns_to_frames(100_000, 48_000), 480, "10 ms at 48 kHz");
        assert_eq!(frames_to_hns(480, 48_000), 100_000);
        assert_eq!(hns_to_frames(30_000, 44_100), 132, "3 ms at 44.1 kHz");
    }
}
