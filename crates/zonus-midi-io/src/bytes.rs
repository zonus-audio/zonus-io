//! Plain MIDI 1.0 bytes, for the systems whose calls take them: whole messages out of a byte
//! string, short messages in one word, and SysEx put together from the pieces it arrives in.

use crate::ump::{EncodeError, data_len};

/// The messages of `bytes`, which may hold several back to back; each starts with its status byte.
pub(crate) fn split(bytes: &[u8]) -> Result<Vec<&[u8]>, EncodeError> {
    let mut messages = Vec::with_capacity(1);
    let mut rest = bytes;
    while let Some(&status) = rest.first() {
        let length = match status {
            0..0x80 => return Err(EncodeError::NoStatus),
            0xF0 => {
                1 + rest
                    .iter()
                    .position(|&b| b == 0xF7)
                    .ok_or(EncodeError::UnterminatedSysex)?
            }
            _ => 1 + data_len(status),
        };
        let (message, after) = rest
            .split_at_checked(length)
            .ok_or(EncodeError::Truncated)?;
        messages.push(message);
        rest = after;
    }
    Ok(messages)
}

/// A message of up to three bytes in one word, the status byte lowest.
pub(crate) fn pack(message: &[u8]) -> u32 {
    let byte = |i: usize| u32::from(message.get(i).copied().unwrap_or(0));
    byte(0) | (byte(1) & 0x7F) << 8 | (byte(2) & 0x7F) << 16
}

/// The bytes of a packed short message and how many of them count; `None` where the word does not
/// start with a status byte or is a stray end of a SysEx.
pub(crate) fn unpack(word: u32) -> Option<([u8; 3], usize)> {
    let [status, d1, d2, _] = word.to_le_bytes();
    (status >= 0x80 && status != 0xF0 && status != 0xF7)
        .then(|| ([status, d1 & 0x7F, d2 & 0x7F], 1 + data_len(status)))
}

/// Puts a SysEx that arrives in pieces together. Its buffer is kept between messages, so a steady
/// stream allocates nothing.
pub(crate) struct Assembler {
    sysex: Vec<u8>,
}

impl Assembler {
    pub fn new() -> Self {
        Self {
            // The usual large dump (a synth's patch bank) fits without growing.
            sysex: Vec::with_capacity(64 * 1024),
        }
    }

    /// Takes the next piece, calling `emit` with each SysEx it completes. A clock tick inside a
    /// SysEx is not part of it; any other status byte ends it unfinished, and bytes outside one
    /// belong to a message whose beginning was never seen.
    pub fn push(&mut self, piece: &[u8], mut emit: impl FnMut(&[u8])) {
        for &b in piece {
            match b {
                0xF0 => {
                    self.sysex.clear();
                    self.sysex.push(b);
                }
                0xF7 if !self.sysex.is_empty() => {
                    self.sysex.push(b);
                    emit(&self.sysex);
                    self.sysex.clear();
                }
                0xF8..=0xFF => {}
                0x80..=0xF7 => self.sysex.clear(),
                _ if !self.sysex.is_empty() => self.sysex.push(b),
                _ => {}
            }
        }
    }

    /// Forgets an unfinished SysEx.
    pub fn reset(&mut self) {
        self.sysex.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_byte_string_splits_into_its_messages() {
        let bytes = [0x91, 60, 100, 0xC2, 7, 0xF8, 0xF0, 1, 2, 0xF7, 0xF2, 3, 4];
        assert_eq!(
            split(&bytes).unwrap(),
            [
                &[0x91, 60, 100][..],
                &[0xC2, 7],
                &[0xF8],
                &[0xF0, 1, 2, 0xF7],
                &[0xF2, 3, 4]
            ]
        );
        assert!(split(&[]).unwrap().is_empty());
    }

    #[test]
    fn malformed_output_is_refused() {
        assert_eq!(split(&[60, 100]), Err(EncodeError::NoStatus));
        assert_eq!(split(&[0x90, 60]), Err(EncodeError::Truncated));
        assert_eq!(split(&[0xF0, 1, 2]), Err(EncodeError::UnterminatedSysex));
    }

    #[test]
    fn short_messages_pack_into_a_word_and_back() {
        for message in [&[0x91, 60, 100][..], &[0xC5, 7], &[0xF8], &[0xE0, 0, 64]] {
            let (bytes, n) = unpack(pack(message)).unwrap();
            assert_eq!(&bytes[..n], message);
        }
        assert_eq!(pack(&[0x91, 60, 100]), 0x0064_3C91);
        for word in [0x0000_003C, 0xF0, 0xF7] {
            assert_eq!(unpack(word), None, "{word:X}");
        }
        // Drivers leave rubbish above the message.
        assert_eq!(unpack(0xAB64_3CF8), Some(([0xF8, 0x3C, 0x64], 1)));
    }

    fn assemble(pieces: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut assembler = Assembler::new();
        let mut got = Vec::new();
        for piece in pieces {
            assembler.push(piece, |m| got.push(m.to_vec()));
        }
        got
    }

    #[test]
    fn a_sysex_in_pieces_is_put_together() {
        let whole: Vec<u8> = [0xF0]
            .into_iter()
            .chain((0..70_000u32).map(|i| (i % 128) as u8))
            .chain([0xF7])
            .collect();
        let pieces: Vec<&[u8]> = whole.chunks(1024).collect();
        assert_eq!(assemble(&pieces), std::slice::from_ref(&whole));
        assert_eq!(
            assemble(&[&[0xF0, 1, 0xF7, 0xF0, 2], &[0xF7]]),
            [[0xF0, 1, 0xF7], [0xF0, 2, 0xF7]],
            "two in two pieces"
        );
    }

    #[test]
    fn unfinished_and_orphaned_pieces_are_dropped() {
        assert_eq!(
            assemble(&[&[0xF0, 1, 2], &[0xF0, 3, 0xF7]]),
            [[0xF0, 3, 0xF7]]
        );
        assert_eq!(assemble(&[&[1, 2, 0xF7]]), Vec::<Vec<u8>>::new());
        assert_eq!(
            assemble(&[&[0xF0, 1, 0x90, 2, 0xF7]]),
            Vec::<Vec<u8>>::new()
        );
        assert_eq!(assemble(&[&[0xF0, 1, 0xF8, 2, 0xF7]]), [[0xF0, 1, 2, 0xF7]]);
        let mut assembler = Assembler::new();
        assembler.push(&[0xF0, 1], |_| panic!("unfinished"));
        assembler.reset();
        assembler.push(&[2, 0xF7], |_| panic!("was forgotten"));
    }
}
