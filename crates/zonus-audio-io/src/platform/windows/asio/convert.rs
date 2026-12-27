//! ASIO's sample types, to and from the engine's f32. ASIO buffers are one per channel (not
//! interleaved), little-endian on Windows; the big-endian types never occur there and are refused.

use super::sys::*;

/// A channel's sample type, as the stream converts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sample {
    I16,
    /// Packed 24-bit.
    I24,
    /// A 32-bit container holding `bits` bits of data, right-aligned and sign-extended
    /// (`Int32LSB` is 32 of them, `Int32LSB24` 24).
    I32 {
        bits: u32,
    },
    F32,
    F64,
}

impl Sample {
    /// The type a driver reports, or None for one this host does not play (big-endian, DSD).
    pub(crate) fn of(t: ASIOSampleType) -> Option<Sample> {
        Some(match t {
            ASIOSTInt16LSB => Sample::I16,
            ASIOSTInt24LSB => Sample::I24,
            ASIOSTInt32LSB => Sample::I32 { bits: 32 },
            ASIOSTInt32LSB16 => Sample::I32 { bits: 16 },
            ASIOSTInt32LSB18 => Sample::I32 { bits: 18 },
            ASIOSTInt32LSB20 => Sample::I32 { bits: 20 },
            ASIOSTInt32LSB24 => Sample::I32 { bits: 24 },
            ASIOSTFloat32LSB => Sample::F32,
            ASIOSTFloat64LSB => Sample::F64,
            _ => return None,
        })
    }

    /// Bytes per sample.
    pub(crate) fn bytes(self) -> usize {
        match self {
            Sample::I16 => 2,
            Sample::I24 => 3,
            Sample::I32 { .. } | Sample::F32 => 4,
            Sample::F64 => 8,
        }
    }

    /// The integer that stands for 1.0.
    fn full_scale(self) -> f32 {
        match self {
            Sample::I16 => 32_768.0,
            Sample::I24 => 8_388_608.0,
            Sample::I32 { bits } => (1u64 << (bits - 1)) as f32,
            Sample::F32 | Sample::F64 => 1.0,
        }
    }

    fn max_int(self) -> i64 {
        self.full_scale() as i64 - 1
    }

    /// `bytes` (one channel's half-buffer, `out.len()` samples) to f32.
    pub(crate) fn read(self, bytes: &[u8], out: &mut [f32]) {
        let scale = 1.0 / self.full_scale();
        let chunks = bytes.chunks_exact(self.bytes());
        match self {
            Sample::I16 => {
                for (o, c) in out.iter_mut().zip(chunks) {
                    *o = f32::from(i16::from_le_bytes([c[0], c[1]])) * scale;
                }
            }
            Sample::I24 => {
                for (o, c) in out.iter_mut().zip(chunks) {
                    // The three bytes high in an i32, shifted back down with the sign.
                    let v = i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8;
                    *o = v as f32 * scale;
                }
            }
            Sample::I32 { bits } => {
                let shift = 32 - bits;
                for (o, c) in out.iter_mut().zip(chunks) {
                    // Sign-extended from `bits` bits, whatever the driver left above them.
                    let v = (i32::from_le_bytes([c[0], c[1], c[2], c[3]]) << shift) >> shift;
                    *o = (f64::from(v) * f64::from(scale)) as f32;
                }
            }
            Sample::F32 => {
                for (o, c) in out.iter_mut().zip(chunks) {
                    *o = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                }
            }
            Sample::F64 => {
                for (o, c) in out.iter_mut().zip(chunks) {
                    let b: [u8; 8] = c.try_into().unwrap_or([0; 8]);
                    *o = f64::from_le_bytes(b) as f32;
                }
            }
        }
    }

    /// `src` to `bytes` (one channel's half-buffer), integers clamped to their range.
    pub(crate) fn write(self, src: &[f32], bytes: &mut [u8]) {
        let chunks = bytes.chunks_exact_mut(self.bytes());
        match self {
            Sample::F32 => {
                for (s, c) in src.iter().zip(chunks) {
                    c.copy_from_slice(&s.to_le_bytes());
                }
            }
            Sample::F64 => {
                for (s, c) in src.iter().zip(chunks) {
                    c.copy_from_slice(&f64::from(*s).to_le_bytes());
                }
            }
            _ => {
                let (scale, max) = (f64::from(self.full_scale()), self.max_int());
                let min = -max - 1;
                for (s, c) in src.iter().zip(chunks) {
                    let v = ((f64::from(*s) * scale).round() as i64).clamp(min, max);
                    let le = (v as i32).to_le_bytes();
                    let n = c.len();
                    c.copy_from_slice(&le[..n]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Sample; 8] = [
        Sample::I16,
        Sample::I24,
        Sample::I32 { bits: 32 },
        Sample::I32 { bits: 16 },
        Sample::I32 { bits: 20 },
        Sample::I32 { bits: 24 },
        Sample::F32,
        Sample::F64,
    ];

    #[test]
    fn every_type_survives_a_round_trip_within_its_resolution() {
        let src = [0.0f32, 0.5, -0.5, 0.25, -1.0, 0.999, -0.123_456];
        for s in ALL {
            let mut bytes = vec![0u8; src.len() * s.bytes()];
            s.write(&src, &mut bytes);
            let mut back = [0f32; 7];
            s.read(&bytes, &mut back);
            let step = 1.0 / s.full_scale();
            for (a, b) in src.iter().zip(back) {
                assert!(
                    (a - b).abs() <= step.max(1e-6),
                    "{s:?}: {a} came back as {b}"
                );
            }
        }
    }

    #[test]
    fn integers_clamp_at_full_scale() {
        for s in [
            Sample::I16,
            Sample::I24,
            Sample::I32 { bits: 32 },
            Sample::I32 { bits: 24 },
        ] {
            let mut bytes = vec![0u8; 2 * s.bytes()];
            s.write(&[2.0, -2.0], &mut bytes);
            let mut back = [0f32; 2];
            s.read(&bytes, &mut back);
            assert!(
                back[0] > 0.99 && back[0] <= 1.0,
                "{s:?}: +2 read as {}",
                back[0]
            );
            assert_eq!(back[1], -1.0, "{s:?}");
        }
    }

    #[test]
    fn right_aligned_types_sign_extend_and_ignore_the_bits_above() {
        // -1 in 24 bits, with garbage in the top byte.
        let bytes = [0xff, 0xff, 0xff, 0x5a];
        let mut v = [0f32];
        Sample::I32 { bits: 24 }.read(&bytes, &mut v);
        assert_eq!(v[0], -1.0 / 8_388_608.0);
        // Half scale in 16 bits.
        let mut b = [0u8; 4];
        Sample::I32 { bits: 16 }.write(&[0.5], &mut b);
        assert_eq!(i32::from_le_bytes(b), 16_384);
    }

    #[test]
    fn packed_24_is_three_little_endian_bytes() {
        let mut b = [0u8; 3];
        Sample::I24.write(&[-1.0], &mut b);
        assert_eq!(b, [0x00, 0x00, 0x80]);
    }

    #[test]
    fn only_little_endian_pcm_is_taken() {
        assert_eq!(Sample::of(ASIOSTFloat32LSB), Some(Sample::F32));
        assert_eq!(Sample::of(ASIOSTInt32LSB24), Some(Sample::I32 { bits: 24 }));
        assert_eq!(Sample::of(ASIOSTInt32MSB), None);
        assert_eq!(Sample::of(ASIOSTDSDInt8LSB1), None);
    }
}
