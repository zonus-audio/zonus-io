//! Device channels inside interleaved device buffers.
//!
//! CoreAudio (and WASAPI, later) hand a callback one buffer per device *stream*, each carrying
//! several channels interleaved. A Zonus stream opens an arbitrary subset of the device's channels,
//! in an order of its own, and the engine sees one plain slice per channel. A [`ChannelMap`] is
//! built once, when the stream opens, and moves the samples both ways on every block without
//! allocating.

/// Where one stream channel lives in the device's buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slot {
    /// Which device buffer (stream).
    pub buffer: usize,
    /// The channel's position within one interleaved frame of that buffer.
    pub offset: usize,
    /// Channels per interleaved frame of that buffer.
    pub stride: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChannelMap {
    slots: Vec<Slot>,
}

impl ChannelMap {
    /// `buffer_channels[b]` is the number of channels interleaved in device buffer `b`; device
    /// channels are numbered across the buffers in order. `wanted` lists device channel numbers in
    /// the order the stream presents them. `None` when one of them does not exist.
    pub fn new(buffer_channels: &[usize], wanted: &[u32]) -> Option<Self> {
        let mut all = Vec::new();
        for (buffer, &stride) in buffer_channels.iter().enumerate() {
            all.extend((0..stride).map(|offset| Slot {
                buffer,
                offset,
                stride,
            }));
        }
        let slots = wanted
            .iter()
            .map(|&c| all.get(c as usize).copied())
            .collect::<Option<Vec<_>>>()?;
        Some(Self { slots })
    }

    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    /// Copies `out[i].len()` frames of stream channel `i`, starting at frame `from` of the device
    /// buffers, into `out[i]`. Frames a buffer does not have (a device that delivered fewer than
    /// asked, or a buffer missing altogether) read as silence.
    pub fn gather(&self, buffers: &[&[f32]], from: usize, out: &mut [&mut [f32]]) {
        for (slot, dst) in self.slots.iter().zip(out.iter_mut()) {
            let src = buffers.get(slot.buffer).copied().unwrap_or(&[]);
            for (i, s) in dst.iter_mut().enumerate() {
                *s = src
                    .get((from + i) * slot.stride + slot.offset)
                    .copied()
                    .unwrap_or(0.0);
            }
        }
    }

    /// Writes `src[i]` into stream channel `i`'s place in the device buffers, starting at frame
    /// `from`. Device channels the stream does not use are left as they are; frames past the end
    /// of a buffer are dropped.
    pub fn scatter(&self, src: &[&[f32]], buffers: &mut [&mut [f32]], from: usize) {
        for (slot, channel) in self.slots.iter().zip(src.iter()) {
            let Some(dst) = buffers.get_mut(slot.buffer) else {
                continue;
            };
            for (i, &s) in channel.iter().enumerate() {
                if let Some(d) = dst.get_mut((from + i) * slot.stride + slot.offset) {
                    *d = s;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two device buffers: a stereo one (device channels 0, 1) and a four-channel one (2..=5).
    fn two_buffers() -> (Vec<f32>, Vec<f32>) {
        // Sample value = 10 * device channel + frame.
        let a = (0..3)
            .flat_map(|f| [f as f32, 10.0 + f as f32])
            .collect::<Vec<_>>();
        let b = (0..3)
            .flat_map(|f| (2..6).map(move |c| 10.0 * c as f32 + f as f32))
            .collect::<Vec<_>>();
        (a, b)
    }

    #[test]
    fn device_channels_number_across_the_buffers() {
        let map = ChannelMap::new(&[2, 4], &[5, 0, 3]).unwrap();
        assert_eq!(
            map.slots(),
            &[
                Slot {
                    buffer: 1,
                    offset: 3,
                    stride: 4
                },
                Slot {
                    buffer: 0,
                    offset: 0,
                    stride: 2
                },
                Slot {
                    buffer: 1,
                    offset: 1,
                    stride: 4
                },
            ]
        );
        assert_eq!(
            ChannelMap::new(&[2, 4], &[6]),
            None,
            "device channel 6 of 6"
        );
    }

    #[test]
    fn gather_takes_a_subset_in_the_stream_order() {
        let (a, b) = two_buffers();
        let map = ChannelMap::new(&[2, 4], &[5, 0]).unwrap();
        let (mut c0, mut c1) = ([0.0; 2], [0.0; 2]);
        map.gather(&[&a, &b], 1, &mut [&mut c0, &mut c1]);
        assert_eq!((c0, c1), ([51.0, 52.0], [1.0, 2.0]), "frames 1 and 2");
    }

    #[test]
    fn gather_reads_silence_past_what_the_device_delivered() {
        let (a, _) = two_buffers();
        let map = ChannelMap::new(&[2, 4], &[1, 2]).unwrap();
        let (mut c0, mut c1) = ([9.0; 4], [9.0; 4]);
        map.gather(&[&a], 1, &mut [&mut c0, &mut c1]);
        assert_eq!(c0, [11.0, 12.0, 0.0, 0.0], "only three frames exist");
        assert_eq!(c1, [0.0; 4], "the second buffer is missing");
    }

    #[test]
    fn scatter_writes_only_the_stream_channels() {
        let mut a = vec![-1.0f32; 6];
        let mut b = vec![-1.0f32; 12];
        let map = ChannelMap::new(&[2, 4], &[3, 1]).unwrap();
        map.scatter(&[&[1.0, 2.0], &[3.0, 4.0]], &mut [&mut a, &mut b], 1);
        assert_eq!(a, [-1.0, -1.0, -1.0, 3.0, -1.0, 4.0]);
        assert_eq!(
            b,
            [
                -1.0, -1.0, -1.0, -1.0, -1.0, 1.0, -1.0, -1.0, -1.0, 2.0, -1.0, -1.0
            ]
        );
    }
}
