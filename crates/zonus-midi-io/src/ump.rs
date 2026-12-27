//! MIDI 1.0 messages in and out of Universal MIDI Packets.
//!
//! CoreMIDI's current API (and ALSA's and Windows MIDI Services' UMP paths) carries MIDI 1.0 as
//! UMP words: a channel voice message is one word of message type 2, a system message one word of
//! type 1, and SysEx travels as type-3 packets of two words carrying up to six data bytes each,
//! marked complete, start, continue or end. `zonus-io-api` speaks plain MIDI 1.0 bytes, so this
//! converts both ways. MIDI 2.0 messages are not decoded here (M7 comes later, as an addition).

/// Words in a UMP message, by message type (the top nibble of its first word).
pub(crate) fn words_in(first: u32) -> usize {
    match first >> 28 {
        0x0..=0x2 | 0x6 | 0x7 => 1,
        0x3 | 0x4 | 0x8..=0xA => 2,
        0xB | 0xC => 3,
        _ => 4,
    }
}

/// Data bytes after a status byte, for the statuses that travel in types 1 and 2.
pub(crate) fn data_len(status: u8) -> usize {
    match status {
        0x80..=0xBF | 0xE0..=0xEF => 2,
        0xC0..=0xDF => 1,
        0xF1 | 0xF3 => 1,
        0xF2 => 2,
        _ => 0,
    }
}

/// Turns UMP words into complete MIDI 1.0 messages. A SysEx split over many packets (and over
/// many event lists) is assembled into one `F0 … F7` message; its buffer is kept between
/// messages so a steady stream allocates nothing.
pub(crate) struct Decoder {
    sysex: Vec<u8>,
    in_sysex: bool,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            // The usual large dump (a synth's patch bank) fits without growing.
            sysex: Vec::with_capacity(64 * 1024),
            in_sysex: false,
        }
    }

    /// Decodes `words`, calling `emit` with each complete message. Words that are not MIDI 1.0
    /// (utility messages, MIDI 2.0, stream messages) are skipped by their length.
    pub fn push(&mut self, words: &[u32], mut emit: impl FnMut(&[u8])) {
        let mut i = 0;
        while i < words.len() {
            let first = words[i];
            let n = words_in(first);
            match first >> 28 {
                0x1 | 0x2 => {
                    let status = (first >> 16) as u8;
                    let bytes = [status, (first >> 8) as u8 & 0x7F, first as u8 & 0x7F];
                    if status >= 0x80 && status != 0xF0 && status != 0xF7 {
                        emit(&bytes[..1 + data_len(status)]);
                    }
                }
                0x3 if i + 1 < words.len() => self.sysex7(first, words[i + 1], &mut emit),
                _ => {}
            }
            i += n;
        }
    }

    fn sysex7(&mut self, w0: u32, w1: u32, emit: &mut impl FnMut(&[u8])) {
        let kind = (w0 >> 20) & 0xF;
        let count = (((w0 >> 16) & 0xF) as usize).min(6);
        let all = [
            (w0 >> 8) as u8,
            w0 as u8,
            (w1 >> 24) as u8,
            (w1 >> 16) as u8,
            (w1 >> 8) as u8,
            w1 as u8,
        ];
        let data = &all[..count];
        match kind {
            // Complete in one packet.
            0 => {
                self.sysex.clear();
                self.sysex.push(0xF0);
                self.sysex.extend_from_slice(data);
                self.sysex.push(0xF7);
                self.in_sysex = false;
                emit(&self.sysex);
            }
            // Start: a start inside an unfinished SysEx drops the unfinished one.
            1 => {
                self.sysex.clear();
                self.sysex.push(0xF0);
                self.sysex.extend_from_slice(data);
                self.in_sysex = true;
            }
            2 if self.in_sysex => self.sysex.extend_from_slice(data),
            3 if self.in_sysex => {
                self.sysex.extend_from_slice(data);
                self.sysex.push(0xF7);
                self.in_sysex = false;
                emit(&self.sysex);
            }
            // A continue or end without a start belongs to a message we never saw begin.
            _ => {}
        }
    }
}

/// Why a byte string cannot be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EncodeError {
    /// It does not start with a status byte (running status is not accepted on output).
    NoStatus,
    /// A message is cut short.
    Truncated,
    /// A SysEx does not end with `F7`.
    UnterminatedSysex,
}

/// Appends the UMP words (group 0) of `bytes` to `out`. `bytes` may hold several messages back to
/// back; each must start with its status byte.
pub(crate) fn encode(bytes: &[u8], out: &mut Vec<u32>) -> Result<(), EncodeError> {
    let mut i = 0;
    while i < bytes.len() {
        let status = bytes[i];
        if status < 0x80 {
            return Err(EncodeError::NoStatus);
        }
        if status == 0xF0 {
            let end = bytes[i..]
                .iter()
                .position(|&b| b == 0xF7)
                .ok_or(EncodeError::UnterminatedSysex)?;
            sysex7(&bytes[i + 1..i + end], out);
            i += end + 1;
            continue;
        }
        let n = data_len(status);
        if i + n >= bytes.len() && n > 0 {
            return Err(EncodeError::Truncated);
        }
        let d1 = if n >= 1 { bytes[i + 1] & 0x7F } else { 0 };
        let d2 = if n >= 2 { bytes[i + 2] & 0x7F } else { 0 };
        let kind: u32 = if status >= 0xF0 { 0x1 } else { 0x2 };
        out.push(kind << 28 | u32::from(status) << 16 | u32::from(d1) << 8 | u32::from(d2));
        i += 1 + n;
    }
    Ok(())
}

/// SysEx data bytes (without `F0` and `F7`) as type-3 packets of up to six bytes.
fn sysex7(data: &[u8], out: &mut Vec<u32>) {
    let chunks = data.len().div_ceil(6).max(1);
    for (k, chunk) in data
        .chunks(6)
        .chain(data.is_empty().then_some(&[][..]))
        .enumerate()
    {
        let kind: u32 = match (k == 0, k == chunks - 1) {
            (true, true) => 0,
            (true, false) => 1,
            (false, false) => 2,
            (false, true) => 3,
        };
        let mut b = [0u8; 6];
        for (dst, &src) in b.iter_mut().zip(chunk) {
            *dst = src & 0x7F;
        }
        out.push(
            0x3 << 28
                | kind << 20
                | (chunk.len() as u32) << 16
                | u32::from(b[0]) << 8
                | u32::from(b[1]),
        );
        out.push(u32::from_be_bytes([b[2], b[3], b[4], b[5]]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(bytes: &[u8]) -> (Vec<u32>, Vec<Vec<u8>>) {
        let mut words = Vec::new();
        encode(bytes, &mut words).unwrap();
        let mut got = Vec::new();
        Decoder::new().push(&words, |m| got.push(m.to_vec()));
        (words, got)
    }

    #[test]
    fn channel_messages_are_one_word_of_type_2() {
        let (words, got) = round_trip(&[0x91, 60, 100]);
        assert_eq!(words, vec![0x2091_3C64], "{words:08X?}");
        assert_eq!(got, vec![vec![0x91, 60, 100]]);
        let (words, got) = round_trip(&[0xC5, 7]);
        assert_eq!(words, vec![0x20C5_0700], "program change: {words:08X?}");
        assert_eq!(got, vec![vec![0xC5, 7]]);
    }

    #[test]
    fn system_messages_are_one_word_of_type_1() {
        let (words, got) = round_trip(&[0xF8, 0xF2, 0x10, 0x20, 0xFE]);
        assert_eq!(
            words,
            vec![0x10F8_0000, 0x10F2_1020, 0x10FE_0000],
            "{words:08X?}"
        );
        assert_eq!(got, vec![vec![0xF8], vec![0xF2, 0x10, 0x20], vec![0xFE]]);
    }

    #[test]
    fn short_sysex_is_one_complete_packet() {
        let (words, got) = round_trip(&[0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7]);
        assert_eq!(words, vec![0x3004_7E7F, 0x0601_0000], "{words:08X?}");
        assert_eq!(got, vec![vec![0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7]]);
        let (words, got) = round_trip(&[0xF0, 0xF7]);
        assert_eq!(words, vec![0x3000_0000, 0], "empty SysEx: {words:08X?}");
        assert_eq!(got, vec![vec![0xF0, 0xF7]]);
    }

    #[test]
    fn long_sysex_splits_into_start_continue_end() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i % 128) as u8).collect();
        let mut msg = vec![0xF0];
        msg.extend_from_slice(&data);
        msg.push(0xF7);
        let (words, got) = round_trip(&msg);
        let packets = words.len() / 2;
        assert_eq!(packets, 70_000usize.div_ceil(6), "packets for 70000 bytes");
        assert_eq!((words[0] >> 20) & 0xF, 1, "first is a start");
        assert_eq!((words[2] >> 20) & 0xF, 2, "then continues");
        assert_eq!((words[words.len() - 2] >> 20) & 0xF, 3, "last is an end");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].len(), 70_002, "F0 + 70000 + F7");
        assert_eq!(got[0], msg);
    }

    #[test]
    fn sysex_split_across_event_lists_is_assembled() {
        let msg: Vec<u8> = [0xF0].into_iter().chain(1..=20).chain([0xF7]).collect();
        let mut words = Vec::new();
        encode(&msg, &mut words).unwrap();
        let mut decoder = Decoder::new();
        let mut got = Vec::new();
        for pair in words.chunks(2) {
            decoder.push(pair, |m| got.push(m.to_vec()));
        }
        assert_eq!(got, vec![msg]);
    }

    #[test]
    fn a_new_start_drops_an_unfinished_sysex_and_orphans_are_ignored() {
        let mut decoder = Decoder::new();
        let mut got = Vec::new();
        let start = [0x3016_0102, 0x0304_0506];
        let orphan_end = [0x3032_0708, 0];
        decoder.push(&orphan_end, |m| got.push(m.to_vec()));
        decoder.push(&start, |m| got.push(m.to_vec()));
        decoder.push(&[0x3002_0A0B, 0], |m| got.push(m.to_vec()));
        assert_eq!(got, vec![vec![0xF0, 0x0A, 0x0B, 0xF7]]);
    }

    #[test]
    fn non_midi1_words_are_skipped_by_length() {
        // A JR timestamp (type 0), a MIDI 2.0 note on (type 4, two words), then a clock.
        let words = [0x0020_1234, 0x4090_3C00, 0xFFFF_0000, 0x10F8_0000];
        let mut got = Vec::new();
        Decoder::new().push(&words, |m| got.push(m.to_vec()));
        assert_eq!(got, vec![vec![0xF8]]);
    }

    #[test]
    fn malformed_output_is_refused() {
        let mut w = Vec::new();
        assert_eq!(encode(&[60, 100], &mut w), Err(EncodeError::NoStatus));
        assert_eq!(encode(&[0x90, 60], &mut w), Err(EncodeError::Truncated));
        assert_eq!(
            encode(&[0xF0, 1, 2], &mut w),
            Err(EncodeError::UnterminatedSysex)
        );
    }
}
