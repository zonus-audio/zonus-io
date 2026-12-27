//! The sample formats a WASAPI endpoint is opened in, and the moves between an endpoint's
//! interleaved bytes and the stream's one slice per channel.
//!
//! Shared mode always opens 32-bit float (the audio engine converts what it must). Exclusive mode
//! gets what the card takes, the first of [`PREFERRED`] it accepts at the rate asked: float, 32-bit,
//! 24 bits in a 32-bit container, packed 24-bit, then 16-bit.

use wasapi::{SampleType, WaveFormat};

/// One sample format an endpoint is opened in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleFormat {
    F32,
    I32,
    /// 24 valid bits, left-justified in a 32-bit container.
    I24In32,
    /// 24 bits in three bytes.
    I24,
    I16,
}

/// Exclusive mode's order of preference.
pub(crate) const PREFERRED: [SampleFormat; 5] = [
    SampleFormat::F32,
    SampleFormat::I32,
    SampleFormat::I24In32,
    SampleFormat::I24,
    SampleFormat::I16,
];

impl SampleFormat {
    /// Bytes per sample.
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::F32 | SampleFormat::I32 | SampleFormat::I24In32 => 4,
            SampleFormat::I24 => 3,
            SampleFormat::I16 => 2,
        }
    }

    fn bits(self) -> (usize, usize) {
        match self {
            SampleFormat::F32 | SampleFormat::I32 => (32, 32),
            SampleFormat::I24In32 => (32, 24),
            SampleFormat::I24 => (24, 24),
            SampleFormat::I16 => (16, 16),
        }
    }

    /// The wave format for `channels` channels at `rate`, with a channel `mask` where one is known.
    pub fn wave(self, rate: u32, channels: usize, mask: Option<u32>) -> WaveFormat {
        let (store, valid) = self.bits();
        let kind = if self == SampleFormat::F32 {
            SampleType::Float
        } else {
            SampleType::Int
        };
        WaveFormat::new(store, valid, &kind, rate as usize, channels, mask)
    }

    /// The format a wave format describes, if it is one of ours.
    #[cfg(test)]
    pub fn of(wave: &WaveFormat) -> Option<Self> {
        let kind = wave.get_subformat().ok()?;
        let store = wave.get_bitspersample();
        let valid = wave.get_validbitspersample();
        PREFERRED.into_iter().find(|f| {
            let (s, v) = f.bits();
            (s as u16, v as u16) == (store, valid)
                && (kind == SampleType::Float) == (*f == SampleFormat::F32)
        })
    }

    fn read(self, b: &[u8]) -> f32 {
        match self {
            SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            SampleFormat::I32 | SampleFormat::I24In32 => {
                i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0
            }
            SampleFormat::I24 => i32::from_le_bytes([0, b[0], b[1], b[2]]) as f32 / 2_147_483_648.0,
            SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
        }
    }

    fn write(self, s: f32, b: &mut [u8]) {
        let s = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        match self {
            SampleFormat::F32 => b.copy_from_slice(&s.to_le_bytes()),
            SampleFormat::I32 => b.copy_from_slice(&full_scale(s, 31).to_le_bytes()),
            SampleFormat::I24In32 => b.copy_from_slice(&(full_scale(s, 23) << 8).to_le_bytes()),
            SampleFormat::I24 => b.copy_from_slice(&full_scale(s, 23).to_le_bytes()[..3]),
            SampleFormat::I16 => b.copy_from_slice(&(full_scale(s, 15) as i16).to_le_bytes()),
        }
    }
}

/// `s` (in -1..=1) as a signed integer of `bits` bits plus sign, rounded and kept in range.
fn full_scale(s: f32, bits: u32) -> i32 {
    let max = ((1i64 << bits) - 1) as f64;
    (f64::from(s) * (max + 1.0))
        .round()
        .clamp(-(max + 1.0), max) as i32
}

/// Stream channel `i` (device channel `channels[i]`) from `frames` interleaved frames of `width`
/// channels into `out[i]`, starting at `out`'s frame `at`.
pub(crate) fn deinterleave(
    format: SampleFormat,
    bytes: &[u8],
    width: usize,
    frames: usize,
    channels: &[u32],
    out: &mut [Vec<f32>],
    at: usize,
) {
    let n = format.bytes();
    for (dst, &c) in out.iter_mut().zip(channels) {
        for f in 0..frames {
            let i = (f * width + c as usize) * n;
            dst[at + f] = format.read(&bytes[i..i + n]);
        }
    }
}

/// The reverse of [`deinterleave`]: `src[i]`'s `frames` frames from `from` into device channel
/// `channels[i]`. Device channels the stream does not use are written silent.
pub(crate) fn interleave(
    format: SampleFormat,
    src: &[Vec<f32>],
    from: usize,
    channels: &[u32],
    width: usize,
    frames: usize,
    bytes: &mut [u8],
) {
    let n = format.bytes();
    bytes[..frames * width * n].fill(0);
    for (channel, &c) in src.iter().zip(channels) {
        for f in 0..frames {
            let i = (f * width + c as usize) * n;
            format.write(channel[from + f], &mut bytes[i..i + n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_format_round_trips_within_its_step() {
        for format in PREFERRED {
            let step = match format {
                SampleFormat::F32 => 0.0,
                SampleFormat::I16 => 1.0 / 32_768.0,
                _ => 1.0 / 8_388_608.0,
            };
            let mut b = [0u8; 4];
            for s in [-1.0, -0.5, -0.123_456, 0.0, 0.25, 0.999] {
                format.write(s, &mut b[..format.bytes()]);
                let back = format.read(&b[..format.bytes()]);
                assert!((back - s).abs() <= step, "{format:?}: {s} came back {back}");
            }
        }
    }

    #[test]
    fn full_scale_and_beyond_stay_in_range() {
        let mut b = [0u8; 2];
        SampleFormat::I16.write(1.5, &mut b);
        assert_eq!(i16::from_le_bytes(b), i16::MAX);
        SampleFormat::I16.write(-1.0, &mut b);
        assert_eq!(i16::from_le_bytes(b), i16::MIN);
        SampleFormat::I16.write(f32::NAN, &mut b);
        assert_eq!(i16::from_le_bytes(b), 0);
    }

    #[test]
    fn a_subset_of_channels_moves_both_ways_in_the_stream_order() {
        // Three device channels, two frames; the stream uses device channels 2 and 0.
        let format = SampleFormat::F32;
        let src = vec![vec![0.5, -0.5], vec![0.25, -0.25]];
        let mut bytes = vec![0xAA; 2 * 3 * 4];
        interleave(format, &src, 0, &[2, 0], 3, 2, &mut bytes);
        let sample = |f: usize, c: usize| format.read(&bytes[(f * 3 + c) * 4..][..4]);
        assert_eq!([sample(0, 0), sample(0, 1), sample(0, 2)], [0.25, 0.0, 0.5]);
        assert_eq!(
            [sample(1, 0), sample(1, 1), sample(1, 2)],
            [-0.25, 0.0, -0.5]
        );
        let mut out = vec![vec![9.0; 3]; 2];
        deinterleave(format, &bytes, 3, 2, &[2, 0], &mut out, 1);
        assert_eq!(out, vec![vec![9.0, 0.5, -0.5], vec![9.0, 0.25, -0.25]]);
    }

    #[test]
    fn wave_formats_are_recognised_again() {
        for format in PREFERRED {
            assert_eq!(
                SampleFormat::of(&format.wave(48_000, 2, None)),
                Some(format)
            );
        }
    }
}
