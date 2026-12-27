//! The sample formats a card is opened in, and the moves between its interleaved bytes and the
//! engine's per-channel `f32` slices. A card takes what its hardware takes -- many USB interfaces
//! only packed 24-bit, many onboard codecs only 16 -- and nothing converts on the way (`hw:` is not
//! `plughw:`), so the stream does it, without allocating.

use alsa::pcm::Format;

/// The formats tried, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleFormat {
    F32,
    S32,
    /// Packed 24-bit, three bytes a sample (USB interfaces).
    S24Packed,
    S16,
}

pub(crate) const PREFERRED: [SampleFormat; 4] = [
    SampleFormat::F32,
    SampleFormat::S32,
    SampleFormat::S24Packed,
    SampleFormat::S16,
];

impl SampleFormat {
    pub fn alsa(self) -> Format {
        match self {
            SampleFormat::F32 => Format::float(),
            SampleFormat::S32 => Format::s32(),
            SampleFormat::S24Packed => Format::s24_3(),
            SampleFormat::S16 => Format::s16(),
        }
    }

    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::F32 | SampleFormat::S32 => 4,
            SampleFormat::S24Packed => 3,
            SampleFormat::S16 => 2,
        }
    }

    /// One sample at the start of `b`.
    fn read(self, b: &[u8]) -> f32 {
        match self {
            SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            SampleFormat::S32 => {
                i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0
            }
            SampleFormat::S24Packed => {
                // Sign-extended through the top byte of an i32.
                (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0
            }
            SampleFormat::S16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
        }
    }

    /// One sample into the start of `b`, clipped to full scale.
    fn write(self, v: f32, b: &mut [u8]) {
        let v = v.clamp(-1.0, 1.0);
        match self {
            SampleFormat::F32 => b[..4].copy_from_slice(&v.to_le_bytes()),
            SampleFormat::S32 => {
                let i = (f64::from(v) * 2_147_483_647.0).round() as i32;
                b[..4].copy_from_slice(&i.to_le_bytes());
            }
            SampleFormat::S24Packed => {
                let i = (v * 8_388_607.0).round() as i32;
                b[..3].copy_from_slice(&i.to_le_bytes()[..3]);
            }
            SampleFormat::S16 => {
                let i = (v * 32_767.0).round() as i16;
                b[..2].copy_from_slice(&i.to_le_bytes());
            }
        }
    }
}

/// Interleaved bytes of `width` channels, `frames` long, into `out`: device channel `wanted[i]`
/// into `out[i]`.
pub(crate) fn deinterleave(
    format: SampleFormat,
    bytes: &[u8],
    width: usize,
    frames: usize,
    wanted: &[u32],
    out: &mut [Vec<f32>],
) {
    let s = format.bytes();
    for (dst, &ch) in out.iter_mut().zip(wanted) {
        let ch = ch as usize;
        for (f, d) in dst[..frames].iter_mut().enumerate() {
            let at = (f * width + ch) * s;
            *d = format.read(&bytes[at..at + s]);
        }
    }
}

/// `src[i]` into device channel `wanted[i]` of interleaved bytes `width` channels wide; channels
/// nobody wrote are silence.
pub(crate) fn interleave(
    format: SampleFormat,
    src: &[Vec<f32>],
    wanted: &[u32],
    width: usize,
    frames: usize,
    bytes: &mut [u8],
) {
    let s = format.bytes();
    // Silence is all-zero bytes in every one of these formats.
    bytes[..frames * width * s].fill(0);
    for (chan, &ch) in src.iter().zip(wanted) {
        let ch = ch as usize;
        for (f, v) in chan[..frames].iter().enumerate() {
            let at = (f * width + ch) * s;
            format.write(*v, &mut bytes[at..at + s]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_format_round_trips_within_its_resolution_and_clips_at_full_scale() {
        let values = [0.0f32, 0.5, -0.5, 0.999, -1.0, 1.5, -1.5];
        for format in PREFERRED {
            let width = 2;
            let src = vec![values.to_vec(), vec![0.25; values.len()]];
            let mut bytes = vec![0u8; values.len() * width * format.bytes()];
            interleave(format, &src, &[1, 0], width, values.len(), &mut bytes);
            let mut back = vec![vec![0.0; values.len()]; 2];
            deinterleave(format, &bytes, width, values.len(), &[1, 0], &mut back);
            let step = match format {
                SampleFormat::F32 => 0.0,
                SampleFormat::S32 => 1e-7,
                SampleFormat::S24Packed => 2.0 / 8_388_608.0,
                SampleFormat::S16 => 2.0 / 32_768.0,
            };
            for (got, want) in back[0].iter().zip(values) {
                let want = want.clamp(-1.0, 1.0);
                assert!(
                    (got - want).abs() <= step,
                    "{format:?}: {want} came back {got}"
                );
            }
            assert!(
                back[1].iter().all(|v| (v - 0.25).abs() <= step.max(1e-7)),
                "{format:?}"
            );
        }
    }
}
