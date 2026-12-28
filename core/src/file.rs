//! The session layer: what is being sent, how it was packed, and whether it
//! arrived intact.
//!
//! The manifest (`SPEC.md` §7.1) is small and everything else is meaningless
//! without it, so it is sent redundantly rather than once. It carries the digest
//! that is the protocol's only end-to-end guarantee: Reed-Solomon, the unit
//! checksums and RaptorQ all protect *throughput*, and only the SHA-256 protects
//! correctness.
//!
//! Everything here treats the manifest as hostile input. It arrives over a
//! channel anyone can film and anyone can replace, and it declares a file name
//! and a decompressed size — one of which will be used to write to a disk and
//! the other to allocate memory.

mod rle;

use std::io::Write;

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::{MANIFEST_MAGIC, MANIFEST_VERSION};

/// Manifest length before the file name (`SPEC.md` §7.1).
pub const MANIFEST_FIXED_LEN: usize = 61;

/// Longest file name the format can express.
pub const MAX_NAME_LEN: usize = 255;

/// Brotli quality used by the emitter.
///
/// The highest setting. Encoder time is not a constraint on this channel: a
/// frame carries a few kilobytes and the display emits about thirty a second,
/// so the compressor finishes long before the channel does, and every byte it
/// saves is a frame nobody has to film.
pub const BROTLI_QUALITY: u32 = 11;

/// Brotli window size, as a base-2 logarithm.
pub const BROTLI_WINDOW: u32 = 22;

/// Save at least one byte per 50 input bytes (2%, `SPEC.md` §7.2).
const BYTES_PER_SAVING: usize = 50;

/// Input above which the search is eased off.
///
/// Brotli's hardest setting is several times slower than the one below it for
/// a percent or two of size. On a small file that is milliseconds; on a large
/// one it is the sender sitting frozen before the first code goes up.
const LARGE_INPUT: usize = 512 * 1024;

/// Limit the search on large files and on samples that barely shrink.
const BROTLI_QUALITY_FAST: u32 = 9;

/// Bytes in each of the samples used to judge whether input will shrink.
const PROBE_LEN: usize = 32 * 1024;

/// A sample can miss repetitions elsewhere in the file. Below 1% try only
/// the cheaper search, and below 0.75% skip it. The final 2% rule still holds.
const MIN_PROBE_GAIN: f64 = 0.0075;
const FULL_SEARCH_GAIN: f64 = 0.01;

/// Compression algorithms (`SPEC.md` §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Stored as-is.
    None,
    /// Brotli, RFC 7932. Required of every implementation.
    Brotli,
    /// Zstandard, RFC 8878. Registered but optional, and not implemented here:
    /// its reference library is C, and both web pages run as WebAssembly.
    Zstd,
}

impl Compression {
    /// The byte written to the manifest.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::None => 0x00,
            Self::Brotli => 0x01,
            Self::Zstd => 0x02,
        }
    }

    /// Parses a compression byte.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Malformed`] for an unregistered algorithm.
    pub const fn from_u8(byte: u8) -> Result<Self> {
        match byte {
            0x00 => Ok(Self::None),
            0x01 => Ok(Self::Brotli),
            0x02 => Ok(Self::Zstd),
            _ => Err(Error::Malformed {
                context: "manifest",
                detail: "unregistered compression algorithm",
            }),
        }
    }

    /// Whether this build can decompress it.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::None | Self::Brotli)
    }
}

/// The SHA-256 of a byte slice.
#[must_use]
pub fn digest(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Keeps the smallest lossless payload that meets the protocol's 2% minimum.
///
/// The sample can miss entire runs between its three windows. The RLE encoder
/// checks the full input even when the general Brotli search is skipped. Both
/// produce standard Brotli streams, so the receiver needs no extra codec.
#[must_use]
pub fn compress(data: &[u8]) -> (Compression, Vec<u8>) {
    let limit = data.len() - data.len().div_ceil(BYTES_PER_SAVING);
    let packed = compression_quality(data)
        .and_then(|quality| brotli_compress(data, quality))
        .filter(|out| out.len() <= limit);
    let budget = packed.as_ref().map_or(limit, |out| out.len() - 1);
    match rle::RleEncoder::encode(data, budget).or(packed) {
        Some(out) => (Compression::Brotli, out),
        None => (Compression::None, data.to_vec()),
    }
}

fn brotli_compress(mut data: &[u8], quality: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let params = brotli::enc::BrotliEncoderParams {
        quality: i32::try_from(quality).unwrap_or(11),
        lgwin: i32::try_from(BROTLI_WINDOW).unwrap_or(22),
        ..Default::default()
    };

    brotli::BrotliCompress(&mut data, &mut out, &params).ok()?;
    Some(out)
}

/// Pick a Brotli quality from a cheap sample of the start, middle and end.
fn compression_quality(data: &[u8]) -> Option<u32> {
    let quality = if data.len() > LARGE_INPUT { BROTLI_QUALITY_FAST } else { BROTLI_QUALITY };
    if data.len() <= 3 * PROBE_LEN {
        return Some(quality);
    }

    let middle = data.len() / 2 - PROBE_LEN / 2;
    let samples =
        [&data[..PROBE_LEN], &data[middle..middle + PROBE_LEN], &data[data.len() - PROBE_LEN..]];

    let mut packed = 0usize;
    for sample in samples {
        let Some(out) = brotli_compress(sample, 4) else {
            return Some(quality);
        };
        packed += out.len();
    }

    let gain = 1.0 - packed as f64 / (3 * PROBE_LEN) as f64;
    if gain < MIN_PROBE_GAIN {
        None
    } else if gain < FULL_SEARCH_GAIN {
        Some(BROTLI_QUALITY_FAST)
    } else {
        Some(quality)
    }
}

/// Decompresses a payload, refusing to exceed `expected_len`.
///
/// The bound is load-bearing rather than defensive tidiness. A decompressor
/// asked to expand a hostile or corrupted stream will happily allocate until the
/// process dies, and the size it is told to expect arrives over the same channel
/// as the data.
///
/// # Errors
///
/// Returns [`Error::DecompressionFailed`] if the stream is invalid, if it
/// expands past `expected_len`, or if the algorithm is one this build does not
/// implement.
pub fn decompress(compression: Compression, data: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    match compression {
        Compression::None => {
            if data.len() == expected_len {
                Ok(data.to_vec())
            } else {
                Err(Error::DecompressionFailed)
            }
        }
        Compression::Brotli => {
            let mut sink = BoundedSink::new(expected_len);
            {
                let mut writer = brotli::DecompressorWriter::new(&mut sink, 4096);
                if writer.write_all(data).is_err() || writer.close().is_err() {
                    return Err(Error::DecompressionFailed);
                }
            }
            let out = sink.into_inner();
            if out.len() == expected_len { Ok(out) } else { Err(Error::DecompressionFailed) }
        }
        Compression::Zstd => Err(Error::DecompressionFailed),
    }
}

/// A sink that refuses to grow past a limit, so a decompressor cannot be used to
/// exhaust memory.
struct BoundedSink {
    buffer: Vec<u8>,
    limit: usize,
}

impl BoundedSink {
    fn new(limit: usize) -> Self {
        Self { buffer: Vec::new(), limit }
    }

    fn into_inner(self) -> Vec<u8> {
        self.buffer
    }
}

impl Write for BoundedSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.buffer.len() + buf.len() > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "decompressed output exceeds the declared size",
            ));
        }
        self.buffer.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Everything a receiver needs to know about the transfer (`SPEC.md` §7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// How the payload was packed.
    pub compression: Compression,
    /// Size of the file before compression.
    pub original_size: u64,
    /// SHA-256 of the file before compression.
    pub sha256: [u8; 32],
    /// RaptorQ Object Transmission Information, RFC 6330 byte order.
    pub oti: [u8; 12],
    /// File name, UTF-8, no path separators.
    pub name: String,
}

impl Manifest {
    /// Serialises the manifest.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Malformed`] if the file name is longer than the format
    /// allows or is not a bare name.
    pub fn encode(&self) -> Result<Vec<u8>> {
        validate_name(&self.name)?;
        let name = self.name.as_bytes();

        let mut out = Vec::with_capacity(MANIFEST_FIXED_LEN + name.len());
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.push(MANIFEST_VERSION);
        out.push(self.compression.as_u8());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.original_size.to_le_bytes());
        out.extend_from_slice(&self.sha256);
        out.extend_from_slice(&self.oti);
        out.push(u8::try_from(name.len()).map_err(|_| Error::Malformed {
            context: "manifest",
            detail: "file name exceeds 255 bytes",
        })?);
        out.extend_from_slice(name);
        Ok(out)
    }

    /// Parses a manifest.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Malformed`] for a bad magic, a truncated body, an
    /// unknown version, an unregistered compression algorithm, or a file name
    /// that is not a bare, valid UTF-8 name.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let Some(fixed) = bytes.get(..MANIFEST_FIXED_LEN) else {
            return Err(Error::Malformed { context: "manifest", detail: "too short" });
        };
        if fixed[0..4] != MANIFEST_MAGIC {
            return Err(Error::Malformed { context: "manifest", detail: "bad magic" });
        }
        if fixed[4] != MANIFEST_VERSION {
            return Err(Error::Malformed { context: "manifest", detail: "unknown version" });
        }

        let compression = Compression::from_u8(fixed[5])?;
        let original_size = u64::from_le_bytes(
            fixed[8..16]
                .try_into()
                .map_err(|_| Error::Malformed { context: "manifest", detail: "truncated size" })?,
        );
        let sha256: [u8; 32] = fixed[16..48]
            .try_into()
            .map_err(|_| Error::Malformed { context: "manifest", detail: "truncated digest" })?;
        let oti: [u8; 12] = fixed[48..60].try_into().map_err(|_| Error::Malformed {
            context: "manifest",
            detail: "truncated transmission information",
        })?;

        let name_len = usize::from(fixed[60]);
        let Some(name_bytes) = bytes.get(MANIFEST_FIXED_LEN..MANIFEST_FIXED_LEN + name_len) else {
            return Err(Error::Malformed { context: "manifest", detail: "truncated file name" });
        };
        let name = core::str::from_utf8(name_bytes)
            .map_err(|_| Error::Malformed {
                context: "manifest",
                detail: "file name is not UTF-8",
            })?
            .to_owned();
        validate_name(&name)?;

        Ok(Self { compression, original_size, sha256, oti, name })
    }

    /// File bytes carried by RaptorQ after compression, before error correction.
    #[must_use]
    pub fn payload_size(&self) -> u64 {
        raptorq::ObjectTransmissionInformation::deserialize(&self.oti).transfer_length()
    }

    /// Bytes this manifest occupies.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        MANIFEST_FIXED_LEN + self.name.len()
    }

    /// Checks a reconstructed file against the manifest (`SPEC.md` §7.3).
    ///
    /// # Errors
    ///
    /// Returns [`Error::HashMismatch`] if the size or the digest disagrees.
    /// Nothing may be shown to the user when this fails: it is the protocol's
    /// only end-to-end check.
    pub fn verify(&self, file: &[u8]) -> Result<()> {
        if file.len() as u64 != self.original_size || digest(file) != self.sha256 {
            return Err(Error::HashMismatch);
        }
        Ok(())
    }
}

/// Rejects anything that is not a bare file name (`SPEC.md` §7.1).
///
/// The name arrives over a channel with no authentication whatsoever and is
/// destined for a filesystem, so `../../.ssh/authorized_keys` has to stop here
/// rather than at whichever caller forgets to check.
fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Malformed { context: "manifest", detail: "empty file name" });
    }
    if name.len() > MAX_NAME_LEN {
        return Err(Error::Malformed {
            context: "manifest",
            detail: "file name exceeds 255 bytes",
        });
    }
    if name == "." || name == ".." {
        return Err(Error::Malformed {
            context: "manifest",
            detail: "file name is a directory reference",
        });
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(Error::Malformed {
            context: "manifest",
            detail: "file name contains a path separator",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> Manifest {
        Manifest {
            compression: Compression::Brotli,
            original_size: 1_048_576,
            sha256: digest(b"abc"),
            oti: [0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x04, 0x80, 0x01, 0x00, 0x01, 0x08],
            name: "report.pdf".to_owned(),
        }
    }

    #[test]
    fn the_digest_matches_the_published_vector() {
        // SHA-256 of "abc", the standard FIPS 180-4 example, and the value the
        // specification's manifest vector is built from.
        let expected = hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(digest(b"abc").to_vec(), expected);
    }

    #[test]
    fn the_manifest_matches_the_published_test_vector() {
        // SPEC.md 10.3, byte for byte.
        let encoded = sample_manifest().encode().unwrap();
        let expected = hex(concat!(
            "504854 4D01010000 000010000000 0000",
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
            "000008000000048001000108",
            "0A",
            "7265706F72742E706466",
        ));
        assert_eq!(encoded.len(), 71);
        assert_eq!(encoded, expected, "encoded manifest does not match SPEC.md 10.3");

        assert_eq!(
            digest(&encoded).to_vec(),
            hex("8349301C214A9CF5B0BDF5A1F1A25CA102000C6DD64FD0AD4299E561CE723D68"),
            "manifest digest does not match SPEC.md 10.3"
        );
    }

    #[test]
    fn the_manifest_unit_matches_the_published_test_vector() {
        // SPEC.md 10.4: the same manifest wrapped in a payload unit.
        use crate::codec::{PayloadUnit, encode_units, unit_type};

        let manifest = sample_manifest().encode().unwrap();
        let unit = PayloadUnit::new(unit_type::MANIFEST, manifest);
        let encoded = encode_units(&[unit], 256).unwrap();

        assert_eq!(encoded.len(), 78);
        assert_eq!(&encoded[..8], &hex("0147005048544D01")[..]);
        assert_eq!(&encoded[70..], &hex("2E706466C8E70067")[..]);
        assert_eq!(
            digest(&encoded).to_vec(),
            hex("5E2E9845F4CBFA4DA69021CFD8B5CDF4E56647A907C75A165469E1FA93CC9799"),
            "unit digest does not match SPEC.md 10.4"
        );
    }

    #[test]
    fn manifests_round_trip() {
        let manifest = sample_manifest();
        let encoded = manifest.encode().unwrap();
        assert_eq!(Manifest::decode(&encoded).unwrap(), manifest);
        assert_eq!(manifest.encoded_len(), encoded.len());
        assert_eq!(manifest.payload_size(), 524_288);
    }

    #[test]
    fn a_truncated_manifest_is_refused_rather_than_read_past() {
        let encoded = sample_manifest().encode().unwrap();
        for cut in 0..encoded.len() {
            assert!(Manifest::decode(&encoded[..cut]).is_err(), "accepted a {cut}-byte manifest");
        }
    }

    #[test]
    fn path_traversal_in_the_file_name_is_refused() {
        // The name arrives over an unauthenticated channel and is headed for a
        // filesystem. Every one of these has to stop in the parser, not in
        // whichever caller remembers to check.
        for hostile in ["../secrets", "..\\secrets", "/etc/passwd", "a/b", "..", ".", ""] {
            let mut manifest = sample_manifest();
            manifest.name = hostile.to_owned();
            assert!(manifest.encode().is_err(), "encoder accepted {hostile:?}");
        }

        // And on the way in, where the bytes were not written by us.
        let mut encoded = sample_manifest().encode().unwrap();
        encoded[60] = 3;
        encoded.truncate(MANIFEST_FIXED_LEN);
        encoded.extend_from_slice(b"../");
        assert!(Manifest::decode(&encoded).is_err(), "decoder accepted a traversal");
    }

    #[test]
    fn a_non_utf8_file_name_is_refused() {
        let mut encoded = sample_manifest().encode().unwrap();
        encoded.truncate(MANIFEST_FIXED_LEN);
        encoded[60] = 2;
        encoded.extend_from_slice(&[0xFF, 0xFE]);
        assert!(Manifest::decode(&encoded).is_err());
    }

    #[test]
    fn compressible_input_is_compressed_and_comes_back() {
        let data: Vec<u8> = (0..20_000).map(|i| b"photon protocol "[i % 16]).collect();
        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::Brotli);
        assert!(packed.len() < data.len() / 10, "repetitive input barely shrank");
        assert_eq!(decompress(algorithm, &packed, data.len()).unwrap(), data);
    }

    fn noise(len: usize, mut state: u32) -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                u8::try_from(state >> 24).unwrap_or(0)
            })
            .collect()
    }

    #[test]
    fn a_clear_gain_uses_the_usual_quality_on_each_side_of_the_size_limit() {
        assert_eq!(compression_quality(&vec![0; LARGE_INPUT]), Some(BROTLI_QUALITY));
        assert_eq!(compression_quality(&vec![0; LARGE_INPUT + 1]), Some(BROTLI_QUALITY_FAST));
    }

    #[test]
    fn a_modest_probe_gain_can_hide_a_repeated_block() {
        // Only a short run of zeros is visible to the probe. The repeated
        // block between samples is where most of the savings come from.
        let mut data = noise(6 * PROBE_LEN, 0x1234_5678);
        data[..900].fill(0);
        data.copy_within(..PROBE_LEN, PROBE_LEN);

        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::Brotli);
        assert!(packed.len() < data.len() - PROBE_LEN / 2);
        assert_eq!(decompress(algorithm, &packed, data.len()).unwrap(), data);
    }

    #[test]
    fn a_small_probe_gain_does_not_lower_the_minimum_for_the_file() {
        let mut data = noise(6 * PROBE_LEN, 0x1234_5678);
        data[..900].fill(0);

        assert_eq!(compression_quality(&data), Some(BROTLI_QUALITY_FAST));
        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::None);
        assert_eq!(packed, data);
    }

    #[test]
    fn runs_outside_the_probe_can_still_shrink_the_file() {
        let mut data = noise(6 * PROBE_LEN, 42);
        data[PROBE_LEN..2 * PROBE_LEN].fill(0xff);
        assert_eq!(compression_quality(&data), None);

        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::Brotli);
        assert!(packed.len() < data.len() - PROBE_LEN + 64);
        assert_eq!(decompress(algorithm, &packed, data.len()).unwrap(), data);
    }

    #[test]
    fn the_smaller_brotli_stream_wins() {
        let mut data = vec![0; 100_000];
        for byte in [0, 1] {
            data[50_000..].fill(byte);
            let general = brotli_compress(&data, BROTLI_QUALITY).unwrap();
            let runs = rle::RleEncoder::encode(&data, data.len()).unwrap();
            let (algorithm, packed) = compress(&data);
            assert_eq!(packed.len(), general.len().min(runs.len()));
            assert_eq!(decompress(algorithm, &packed, data.len()).unwrap(), data);
        }
    }

    #[test]
    fn incompressible_input_is_left_alone() {
        // Most of what people actually send is already compressed. Declaring an
        // algorithm that gains nothing would only add a way to fail.
        let data = noise(20_000, 0x1234_5678);
        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::None);
        assert_eq!(packed, data);
        assert_eq!(decompress(algorithm, &packed, data.len()).unwrap(), data);
    }

    #[test]
    fn decompression_will_not_exceed_the_declared_size() {
        // A decompression bomb is a manifest that declares a small file and
        // carries a stream that expands without bound. The limit has to be
        // enforced while decompressing, not checked afterwards.
        let data = vec![0u8; 4_000_000];
        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::Brotli);
        assert!(packed.len() < 10_000, "a zero-filled megabyte should compress hard");

        assert_eq!(decompress(algorithm, &packed, 1024), Err(Error::DecompressionFailed));
        assert_eq!(decompress(algorithm, &packed, data.len()).unwrap().len(), data.len());
    }

    #[test]
    fn an_unimplemented_algorithm_fails_rather_than_returning_rubbish() {
        assert!(!Compression::Zstd.is_supported());
        assert_eq!(decompress(Compression::Zstd, &[1, 2, 3], 3), Err(Error::DecompressionFailed));
    }

    #[test]
    fn verification_rejects_a_file_that_does_not_match() {
        let file = b"the original bytes".to_vec();
        let manifest = Manifest {
            compression: Compression::None,
            original_size: file.len() as u64,
            sha256: digest(&file),
            oti: [0; 12],
            name: "a.bin".to_owned(),
        };

        assert!(manifest.verify(&file).is_ok());

        let mut altered = file.clone();
        altered[0] ^= 0x01;
        assert_eq!(manifest.verify(&altered), Err(Error::HashMismatch));
        assert_eq!(manifest.verify(&file[..file.len() - 1]), Err(Error::HashMismatch));
    }

    #[test]
    fn a_large_file_that_will_not_shrink_is_not_searched() {
        // Three megabytes of photograph take Brotli many seconds to find
        // nothing in, with the sending page frozen. A look at three samples
        // says the same thing in milliseconds.
        let data = noise(400_000, 0x9E37_79B9);
        assert_eq!(compression_quality(&data), None);
        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::None);
        assert_eq!(packed, data);
    }

    #[test]
    fn a_large_file_that_will_shrink_still_does() {
        let data: Vec<u8> =
            (0..700_000).map(|i| b"the quick brown fox jumps over "[i % 31]).collect();
        assert_eq!(compression_quality(&data), Some(BROTLI_QUALITY_FAST));

        let (algorithm, packed) = compress(&data);
        assert_eq!(algorithm, Compression::Brotli);
        assert!(packed.len() < data.len() / 20);
        assert_eq!(decompress(algorithm, &packed, data.len()).unwrap(), data);
    }

    fn hex(text: &str) -> Vec<u8> {
        let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        (0..cleaned.len() / 2)
            .map(|i| u8::from_str_radix(&cleaned[i * 2..i * 2 + 2], 16).unwrap())
            .collect()
    }
}
