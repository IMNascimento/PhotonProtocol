//! Run-length encoding within the existing Brotli stream (RFC 7932 §§3.4, 9).
//! A meta-block with one literal symbol needs no bits per occurrence. Its
//! insert length gives the count, so a standard decoder can expand the run.

use brotli::enc::command::{Command, GetInsertLengthCode};
use brotli::enc::constants::{kInsBase, kInsExtra};

// Short runs rarely pay for their header and a split literal block.
const MIN_RUN: usize = 16;
const MAX_BLOCK: usize = 1 << 24;

pub(super) struct RleEncoder {
    bytes: Vec<u8>,
    used: u8,
}

impl RleEncoder {
    /// Stop once even the literal bytes alone would exceed the budget.
    pub(super) fn encode(data: &[u8], budget: usize) -> Option<Vec<u8>> {
        // A few equal bytes in a JPEG header should not trigger a full encode.
        // Every run covers at least one aligned group of eight, plus at most
        // seven bytes on each side. Even saving all 22 bytes per group must
        // be enough to reach the budget.
        let needed = data.len().saturating_sub(budget).div_ceil(8 + 2 * 7);
        let groups = data.as_chunks::<8>().0.iter().filter(|&&group| group == [group[0]; 8]);
        if groups.take(needed).count() < needed {
            return None;
        }

        let mut encoder = Self { bytes: Vec::new(), used: 0 };
        encoder.bits(0, 1); // WBITS = 16. No back-references are needed.

        let mut start = 0;
        let mut end = 0;
        for run in data.chunk_by(|a, b| a == b) {
            if run.len() >= MIN_RUN {
                encoder.literals(&data[start..end], budget)?;
                for block in run.chunks(MAX_BLOCK) {
                    encoder.repeat(block[0], block.len());
                }
                start = end + run.len();
            }
            end += run.len();
        }
        encoder.literals(&data[start..], budget)?;
        encoder.bits(0b11, 2); // Empty final meta-block.
        (encoder.bytes.len() <= budget).then_some(encoder.bytes)
    }

    fn literals(&mut self, data: &[u8], budget: usize) -> Option<()> {
        if self.bytes.len() + data.len() > budget {
            return None;
        }
        for block in data.chunks(MAX_BLOCK) {
            self.header(block.len(), true);
            self.used = 0; // Uncompressed blocks start on the next byte.
            self.bytes.extend_from_slice(block);
        }
        Some(())
    }

    fn repeat(&mut self, byte: u8, len: usize) {
        self.header(len, false);
        // One block type per category, default distance parameters, one
        // literal tree and one distance tree. No context maps are needed.
        self.bits(0, 13);

        let mut command = Command::default();
        command.init_insert(len);
        self.single_symbol(usize::from(byte), 8);
        self.single_symbol(usize::from(command.cmd_prefix_), 10);
        self.single_symbol(0, 6); // The insert fills the block, so no distance follows.

        let code = usize::from(GetInsertLengthCode(len));
        self.bits(len - kInsBase[code] as usize, kInsExtra[code] as usize);
    }

    fn header(&mut self, len: usize, uncompressed: bool) {
        let extra = usize::from(len > 1 << 16) + usize::from(len > 1 << 20);
        self.bits(0, 1); // Non-final block.
        self.bits(extra, 2);
        self.bits(len - 1, 16 + 4 * extra);
        self.bits(usize::from(uncompressed), 1);
    }

    fn single_symbol(&mut self, symbol: usize, width: usize) {
        self.bits(1, 4); // Simple prefix code, NSYM = 1.
        self.bits(symbol, width);
    }

    /// Brotli writes fields least significant bit first.
    fn bits(&mut self, value: usize, count: usize) {
        for bit in 0..count {
            if self.used == 0 {
                self.bytes.push(0);
            }
            let last = self.bytes.len() - 1;
            self.bytes[last] |= u8::from(value & (1 << bit) != 0) << self.used;
            self.used = (self.used + 1) % 8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::file::{Compression, decompress};

    #[test]
    fn an_unaligned_run_can_meet_the_exact_budget() {
        for offset in 0..8 {
            let mut data = [1; 30];
            data[offset..offset + 22].fill(0);
            let packed = RleEncoder::encode(&data, data.len()).unwrap();
            assert!(packed.len() < data.len());
            assert_eq!(RleEncoder::encode(&data, packed.len()).unwrap(), packed);
            assert_eq!(decompress(Compression::Brotli, &packed, data.len()).unwrap(), data);
        }
    }

    #[test]
    fn literal_and_repeated_blocks_round_trip_at_length_boundaries() {
        let mut data = Vec::new();
        for len in [16, 17, 18, 129, 130, 2114, 6210, 22594, 65536, 65537, 1 << 20, (1 << 20) + 1] {
            data.extend_from_slice(b"abc");
            data.extend(std::iter::repeat_n(0, len));
            data.extend(std::iter::repeat_n(255, len));
        }
        data.extend(b"xyz".iter().cycle().take(65537));

        let packed = RleEncoder::encode(&data, data.len()).unwrap();
        assert_eq!(decompress(Compression::Brotli, &packed, data.len()).unwrap(), data);
        assert!(RleEncoder::encode(&data, packed.len() - 1).is_none());
        assert_eq!(RleEncoder::encode(&data, packed.len()).unwrap(), packed);
    }

    #[test]
    fn a_run_can_span_more_than_one_meta_block() {
        let data = vec![42; MAX_BLOCK + 1];
        let packed = RleEncoder::encode(&data, 32).unwrap();
        assert_eq!(decompress(Compression::Brotli, &packed, data.len()).unwrap(), data);
    }

    #[test]
    fn a_truncated_stream_or_an_incorrect_length_is_rejected() {
        let mut data = vec![0; 256];
        data.extend_from_slice(b"tail");
        let packed = RleEncoder::encode(&data, data.len()).unwrap();
        for cut in 0..packed.len() {
            assert_eq!(
                decompress(Compression::Brotli, &packed[..cut], data.len()),
                Err(Error::DecompressionFailed)
            );
        }
        for len in [data.len() - 1, data.len() + 1] {
            assert_eq!(
                decompress(Compression::Brotli, &packed, len),
                Err(Error::DecompressionFailed)
            );
        }
    }
}
