//! Decoding blobs that start with the "LZMA" magic header.

use std::io::{Read, Write};

use crate::error::SteamError;

use super::lzma_decoder::LzmaDecoder;

/// The "LZMA" magic that marks a blob with the LZMA header.
const LZMA_MAGIC: u32 = 0x4C5A_4D41;

/// The largest decompressed output accepted, in bytes. Real LZMA blobs are a
/// few MiB at most; this is a sanity ceiling against hostile headers.
const MAX_DECOMPRESSED_SIZE: usize = 64 * 1024 * 1024;

/// The largest compressed input accepted, in bytes. Compressed data is
/// normally smaller than its output, so it shares the output ceiling.
const MAX_COMPRESSED_SIZE: usize = MAX_DECOMPRESSED_SIZE;

/// Decodes blobs that start with the "LZMA" magic header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LzmaUtil;

impl LzmaUtil {
    /// Whether `data` starts with the LZMA magic.
    pub fn has_lzma_header(data: &[u8]) -> bool {
        if data.len() < std::mem::size_of::<u32>() {
            return false;
        }

        let magic = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        magic == LZMA_MAGIC
    }

    /// Decompresses an LZMA stream.
    ///
    /// * `input` - the LZMA stream.
    /// * `output` - where to write the decompressed data.
    /// * `compressed_length` - the expected compressed length.
    /// * `uncompressed_length` - the expected decompressed length.
    pub fn decompress(
        input: &mut dyn Read,
        output: &mut dyn Write,
        compressed_length: usize,
        uncompressed_length: usize,
    ) -> Result<(), SteamError> {
        validate_declared_lengths(compressed_length, uncompressed_length)?;

        let mut properties = [0u8; LzmaDecoder::PROPERTIES_SIZE];
        input.read_exact(&mut properties)?;

        let mut compressed = vec![0u8; compressed_length];
        input.read_exact(&mut compressed)?;

        let mut decompressed = vec![0u8; uncompressed_length];
        LzmaDecoder::decode(&properties, &compressed, &mut decompressed, 0)?;

        output.write_all(&decompressed)?;
        Ok(())
    }

    /// Decompresses a blob with the LZMA header into a buffer from
    /// `output_factory`, which gets the expected decompressed length. The
    /// buffer is cleared first, so it ends up holding exactly the decompressed
    /// data.
    ///
    /// Returns `None` if the data doesn't start with the LZMA header.
    pub fn try_decompress(
        input: &mut dyn Read,
        output_factory: &mut dyn FnMut(usize) -> Vec<u8>,
    ) -> Result<Option<Vec<u8>>, SteamError> {
        let mut buffer = [0u8; std::mem::size_of::<u32>()];

        if !try_read_exactly(input, &mut buffer)? {
            return Ok(None);
        }

        let magic = u32::from_be_bytes(buffer);
        if magic != LZMA_MAGIC {
            return Ok(None);
        }

        if !try_read_exactly(input, &mut buffer)? {
            return Ok(None);
        }

        let uncompressed_length = i32::from_le_bytes(buffer);

        if !try_read_exactly(input, &mut buffer)? {
            return Ok(None);
        }

        let compressed_length = i32::from_le_bytes(buffer);

        if compressed_length < 0 || uncompressed_length < 0 {
            return Err(SteamError::Decompression(format!(
                "LZMA lengths must not be negative (compressed {compressed_length}, uncompressed {uncompressed_length})."
            )));
        }

        // Non-negative i32 values always fit in usize on the supported targets.
        let compressed_length = compressed_length as usize;
        let uncompressed_length = uncompressed_length as usize;
        validate_declared_lengths(compressed_length, uncompressed_length)?;

        let mut output = output_factory(uncompressed_length);

        // Start from an empty buffer so it holds only the decompressed data.
        output.clear();

        Self::decompress(input, &mut output, compressed_length, uncompressed_length)?;

        Ok(Some(output))
    }
}

fn try_read_exactly(stream: &mut dyn Read, buffer: &mut [u8]) -> Result<bool, SteamError> {
    let mut read = 0;
    while read < buffer.len() {
        let count = stream.read(&mut buffer[read..])?;
        if count == 0 {
            return Ok(false);
        }

        read += count;
    }

    Ok(true)
}

/// Rejects zero or over-cap declared lengths before anything is allocated.
fn validate_declared_lengths(
    compressed_length: usize,
    uncompressed_length: usize,
) -> Result<(), SteamError> {
    if uncompressed_length == 0 {
        return Err(SteamError::Decompression(format!(
            "LZMA decompressed size must be positive (was {uncompressed_length})."
        )));
    }

    if uncompressed_length > MAX_DECOMPRESSED_SIZE {
        return Err(SteamError::Decompression(format!(
            "LZMA decompressed size is too large (was {uncompressed_length}, maximum is {MAX_DECOMPRESSED_SIZE} bytes)."
        )));
    }

    if compressed_length == 0 {
        return Err(SteamError::Decompression(format!(
            "LZMA compressed size must be positive (was {compressed_length})."
        )));
    }

    if compressed_length > MAX_COMPRESSED_SIZE {
        return Err(SteamError::Decompression(format!(
            "LZMA compressed size is too large (was {compressed_length}, maximum is {MAX_COMPRESSED_SIZE} bytes)."
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn blob_header(uncompressed_length: i32, compressed_length: i32) -> Vec<u8> {
        let mut blob = Vec::new();
        blob.extend_from_slice(&LZMA_MAGIC.to_be_bytes());
        blob.extend_from_slice(&uncompressed_length.to_le_bytes());
        blob.extend_from_slice(&compressed_length.to_le_bytes());
        blob
    }

    fn try_decompress_rejected(blob: &[u8]) -> SteamError {
        let mut cursor = Cursor::new(blob);
        let mut factory = |_capacity: usize| -> Vec<u8> {
            panic!("a rejected declared size must not reach the output factory")
        };

        match LzmaUtil::try_decompress(&mut cursor, &mut factory) {
            Err(error) => error,
            Ok(_) => panic!("the blob must be rejected"),
        }
    }

    #[test]
    fn a_tiny_blob_with_a_huge_declared_size_is_rejected_before_allocating() {
        for (uncompressed, compressed) in [(i32::MAX, 16), (16, i32::MAX), (i32::MAX, i32::MAX)] {
            let blob = blob_header(uncompressed, compressed);
            assert_eq!(12, blob.len());

            match try_decompress_rejected(&blob) {
                SteamError::Decompression(message) => {
                    assert!(message.contains("too large"), "got: {message}")
                }
                error => panic!("expected a decompression error, got: {error}"),
            }
        }
    }

    #[test]
    fn declared_sizes_above_the_cap_are_rejected() {
        for (uncompressed, compressed) in [
            ((MAX_DECOMPRESSED_SIZE as i32) + 1, 16),
            (16, (MAX_COMPRESSED_SIZE as i32) + 1),
        ] {
            let blob = blob_header(uncompressed, compressed);

            match try_decompress_rejected(&blob) {
                SteamError::Decompression(message) => {
                    assert!(message.contains("too large"), "got: {message}")
                }
                error => panic!("expected a decompression error, got: {error}"),
            }
        }
    }

    #[test]
    fn non_positive_declared_sizes_are_rejected() {
        for (uncompressed, compressed, expected) in [
            (0, 16, "positive"),
            (-1, 16, "negative"),
            (16, 0, "positive"),
            (16, -1, "negative"),
        ] {
            let blob = blob_header(uncompressed, compressed);

            match try_decompress_rejected(&blob) {
                SteamError::Decompression(message) => {
                    assert!(message.contains(expected), "got: {message}")
                }
                error => panic!("expected a decompression error, got: {error}"),
            }
        }
    }

    #[test]
    fn decompress_rejects_invalid_declared_lengths_before_reading() {
        for (compressed, uncompressed, expected) in [
            (16, 0, "positive"),
            (0, 16, "positive"),
            (MAX_COMPRESSED_SIZE + 1, 16, "too large"),
            (16, MAX_DECOMPRESSED_SIZE + 1, "too large"),
            (16, usize::MAX, "too large"),
        ] {
            let mut input = Cursor::new(Vec::new());
            let mut output = Vec::new();

            match LzmaUtil::decompress(&mut input, &mut output, compressed, uncompressed) {
                Err(SteamError::Decompression(message)) => {
                    assert!(message.contains(expected), "got: {message}")
                }
                other => panic!("expected a decompression error, got: {other:?}"),
            }
            assert!(output.is_empty());
        }
    }
}
