//! Building and walking CoreMIDI `MIDIEventList`s as plain `u32` words.
//!
//! The C layout, `#pragma pack(4)`: the list is `protocol, numPackets` and then packets of
//! `timeStamp (u64, as two words, low first), wordCount, words[wordCount]`, each packet following
//! the previous one's last word. A packet holds at most 64 words and never splits a UMP message;
//! a whole list is at most 65536 bytes ("Large sysex messages must be sent in multiple event
//! lists", MIDIServices.h).

use crate::ump::words_in;

const MAX_PACKET_WORDS: usize = 64;
/// 65536 bytes, as words.
const MAX_LIST_WORDS: usize = 65_536 / 4;
const LIST_HEADER: usize = 2;
const PACKET_HEADER: usize = 3;

/// `kMIDIProtocol_1_0`.
pub(crate) const PROTOCOL_1_0: u32 = 1;

/// Fills one reusable buffer with event lists for one timestamp.
pub(crate) struct Builder {
    list: Vec<u32>,
    /// Index of the open packet's header, or 0 when no packet is open.
    open: usize,
}

impl Builder {
    pub fn new() -> Self {
        Self {
            list: Vec::with_capacity(MAX_LIST_WORDS),
            open: 0,
        }
    }

    /// Calls `send` with each event list carrying `ump` (whole UMP messages) at `timestamp`, as
    /// few lists as the size limit allows. Stops at the first error `send` reports.
    pub fn build<E>(
        &mut self,
        timestamp: u64,
        ump: &[u32],
        mut send: impl FnMut(&[u32]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.begin();
        let mut i = 0;
        while i < ump.len() {
            let n = words_in(ump[i]).min(ump.len() - i);
            if self.list.len() + PACKET_HEADER + n > MAX_LIST_WORDS {
                send(&self.list)?;
                self.begin();
            }
            if self.open == 0 || self.open_words() + n > MAX_PACKET_WORDS {
                self.open_packet(timestamp);
            }
            self.list.extend_from_slice(&ump[i..i + n]);
            self.list[self.open + 2] += n as u32;
            i += n;
        }
        if self.open != 0 {
            send(&self.list)?;
        }
        Ok(())
    }

    fn begin(&mut self) {
        self.list.clear();
        self.list.extend_from_slice(&[PROTOCOL_1_0, 0]);
        self.open = 0;
    }

    fn open_packet(&mut self, timestamp: u64) {
        self.list[1] += 1;
        self.open = self.list.len();
        self.list
            .extend_from_slice(&[timestamp as u32, (timestamp >> 32) as u32, 0]);
    }

    fn open_words(&self) -> usize {
        self.list[self.open + 2] as usize
    }
}

/// Calls `each(timestamp, words)` for every packet of an event list.
///
/// # Safety
/// `list` points at a `MIDIEventList` CoreMIDI handed over, valid for the duration of the call.
pub(crate) unsafe fn for_each_packet(list: *const u32, mut each: impl FnMut(u64, &[u32])) {
    let packets = unsafe { *list.add(1) };
    let mut at = LIST_HEADER;
    for _ in 0..packets {
        let (lo, hi, count) = unsafe { (*list.add(at), *list.add(at + 1), *list.add(at + 2)) };
        let count = (count as usize).min(MAX_PACKET_WORDS);
        let words = unsafe { std::slice::from_raw_parts(list.add(at + PACKET_HEADER), count) };
        each(u64::from(lo) | u64::from(hi) << 32, words);
        at += PACKET_HEADER + count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_midi::{MIDIEventList, MIDIEventPacket};

    #[test]
    fn the_word_layout_matches_the_c_structs() {
        assert_eq!(std::mem::offset_of!(MIDIEventList, packet), LIST_HEADER * 4);
        assert_eq!(std::mem::offset_of!(MIDIEventPacket, wordCount), 8);
        assert_eq!(
            std::mem::offset_of!(MIDIEventPacket, words),
            PACKET_HEADER * 4
        );
    }

    fn lists(timestamp: u64, ump: &[u32]) -> Vec<Vec<u32>> {
        let mut out = Vec::new();
        Builder::new()
            .build::<()>(timestamp, ump, |l| {
                out.push(l.to_vec());
                Ok(())
            })
            .unwrap();
        out
    }

    fn walk(list: &[u32]) -> Vec<(u64, Vec<u32>)> {
        let mut got = Vec::new();
        unsafe { for_each_packet(list.as_ptr(), |t, w| got.push((t, w.to_vec()))) };
        got
    }

    #[test]
    fn one_message_is_one_packet_with_the_timestamp() {
        let t = 0x1_2345_6789u64;
        let l = lists(t, &[0x2090_3C64]);
        assert_eq!(
            l,
            vec![vec![1, 1, 0x2345_6789, 1, 1, 0x2090_3C64]],
            "{l:08X?}"
        );
        assert_eq!(walk(&l[0]), vec![(t, vec![0x2090_3C64])]);
    }

    #[test]
    fn a_packet_never_splits_a_message_or_exceeds_64_words() {
        // 33 two-word SysEx packets: 32 fit in the first 64-word packet, the 33rd opens another.
        let ump: Vec<u32> = (0..33).flat_map(|_| [0x3026_0102, 0x0304_0506]).collect();
        let l = lists(7, &ump);
        assert_eq!(l.len(), 1);
        let packets = walk(&l[0]);
        let sizes: Vec<usize> = packets.iter().map(|p| p.1.len()).collect();
        assert_eq!(sizes, vec![64, 2], "{sizes:?}");
        assert_eq!(packets.concat_words(), ump);
    }

    #[test]
    fn a_large_sysex_spans_lists_of_at_most_65536_bytes() {
        let ump: Vec<u32> = (0..20_000)
            .flat_map(|_| [0x3026_0102, 0x0304_0506])
            .collect();
        let l = lists(1, &ump);
        let bytes: Vec<usize> = l.iter().map(|l| l.len() * 4).collect();
        assert!(l.len() >= 3, "40000 words need at least 3 lists: {bytes:?}");
        assert!(bytes.iter().all(|&b| b <= 65_536), "{bytes:?}");
        let words: Vec<u32> = l.iter().flat_map(|l| walk(l).concat_words()).collect();
        assert_eq!(words, ump, "every word arrives, in order");
    }

    trait ConcatWords {
        fn concat_words(&self) -> Vec<u32>;
    }

    impl ConcatWords for Vec<(u64, Vec<u32>)> {
        fn concat_words(&self) -> Vec<u32> {
            self.iter().flat_map(|p| p.1.clone()).collect()
        }
    }
}
