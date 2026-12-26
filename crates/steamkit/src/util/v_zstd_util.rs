//! Valve's "VZstd" container, used for zstd-compressed depot chunks.

use std::io::Read;

use crate::error::SteamError;

/// The magic that starts a VZstd stream.
const VZSTD_HEADER: u32 = 0x615A_5356;

/// Magic, CRC.
const HEADER_LENGTH: usize = 8;

/// CRC, decompressed size, unknown, magic.
const FOOTER_LENGTH: usize = 15;

/// The largest decompressed output accepted, in bytes. Real depot chunks are a
/// few MiB at most; this is a sanity ceiling against hostile frames.
const MAX_DECOMPRESSED_SIZE: usize = 64 * 1024 * 1024;

/// The VZstd container format.
#[derive(Debug)]
pub struct VZstdUtil;

impl VZstdUtil {
    /// Decompresses a VZstd buffer into `destination` and returns how many
    /// bytes were written.
    pub fn decompress(
        buffer: &[u8],
        destination: &mut [u8],
        verify_checksum: bool,
    ) -> Result<i32, SteamError> {
        if buffer.len() < HEADER_LENGTH + FOOTER_LENGTH {
            return Err(SteamError::Decompression(format!(
                "VZstd data is too short (was {} bytes).",
                buffer.len()
            )));
        }

        if u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) != VZSTD_HEADER {
            return Err(SteamError::Decompression(
                "Expecting VZstdHeader at start of stream".to_string(),
            ));
        }

        let crc32 = u32::from_le_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]);
        let footer = buffer.len() - FOOTER_LENGTH;
        let crc32_footer = u32::from_le_bytes([
            buffer[footer],
            buffer[footer + 1],
            buffer[footer + 2],
            buffer[footer + 3],
        ]);
        let size_decompressed = i32::from_le_bytes([
            buffer[footer + 4],
            buffer[footer + 5],
            buffer[footer + 6],
            buffer[footer + 7],
        ]);

        // The CRC is stored twice, in the header and in the footer.
        if crc32 != crc32_footer {
            return Err(SteamError::Decompression(
                "VZstd header and footer CRCs do not match.".to_string(),
            ));
        }

        if buffer[buffer.len() - 3] != b'z'
            || buffer[buffer.len() - 2] != b's'
            || buffer[buffer.len() - 1] != b'v'
        {
            return Err(SteamError::Decompression(
                "Expecting VZstdFooter at end of stream".to_string(),
            ));
        }

        if size_decompressed < 0 {
            return Err(SteamError::Decompression(format!(
                "VZstd decompressed size is negative (was {size_decompressed})."
            )));
        }

        let declared = size_decompressed as usize;

        if declared > MAX_DECOMPRESSED_SIZE {
            return Err(SteamError::Decompression(format!(
                "VZstd decompressed size is too large (was {declared}, maximum is {MAX_DECOMPRESSED_SIZE} bytes)."
            )));
        }

        if destination.len() < declared {
            return Err(SteamError::InvalidArgument(
                "The destination buffer is smaller than the decompressed data size.".to_string(),
            ));
        }

        let input = &buffer[HEADER_LENGTH..footer];

        let mut decoder = zstd::stream::read::Decoder::with_buffer(input)
            .map_err(|_| SteamError::Decompression("Failed to decompress Zstd.".to_string()))?;
        decoder
            .window_log_max(zstd_window_log_max(declared))
            .map_err(|_| SteamError::Decompression("Failed to decompress Zstd.".to_string()))?;

        let mut decompressed = Vec::with_capacity(declared.min(input.len().saturating_mul(4)));

        // Inflate at most one byte past the declared size so an over-long frame
        // is detected without following the expansion.
        decoder
            .take(declared as u64 + 1)
            .read_to_end(&mut decompressed)
            .map_err(|_| SteamError::Decompression("Failed to decompress Zstd.".to_string()))?;

        if decompressed.len() > declared {
            return Err(SteamError::Decompression(format!(
                "The Zstd frame inflates beyond its declared size of {declared} bytes."
            )));
        }

        if decompressed.len() != declared {
            return Err(SteamError::Decompression(format!(
                "Failed to decompress Zstd (expected {size_decompressed} bytes, got {}).",
                decompressed.len()
            )));
        }

        destination[..declared].copy_from_slice(&decompressed);

        if verify_checksum && crc32fast::hash(&destination[..declared]) != crc32_footer {
            return Err(SteamError::Decompression(
                "CRC does not match decompressed data. VZstd data may be corrupted.".to_string(),
            ));
        }

        Ok(size_decompressed)
    }
}

/// The zstd window log cap for a frame of at most `cap` output bytes: small
/// frames never get a large decoder window, and the cap is at most 2^27.
fn zstd_window_log_max(cap: usize) -> u32 {
    let ceil_log = usize::BITS - (cap.max(1) - 1).leading_zeros();

    (ceil_log + 1).clamp(23, 27)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_bit_crc_is_parsed_as_unsigned() {
        let payload = b"hello";
        let compressed = zstd::stream::encode_all(&payload[..], 0).expect("compress the payload");
        let crc = 0x8000_0001u32;

        let mut buffer = Vec::new();
        buffer.extend_from_slice(&VZSTD_HEADER.to_le_bytes());
        buffer.extend_from_slice(&crc.to_le_bytes());
        buffer.extend_from_slice(&compressed);
        buffer.extend_from_slice(&crc.to_le_bytes());
        buffer.extend_from_slice(&(payload.len() as i32).to_le_bytes());
        buffer.extend_from_slice(&0u32.to_le_bytes());
        buffer.extend_from_slice(b"zsv");

        let mut destination = vec![0u8; payload.len()];
        let written = VZstdUtil::decompress(&buffer, &mut destination, false)
            .expect("a high-bit CRC must not be rejected");

        assert_eq!(payload.len() as i32, written);
        assert_eq!(payload, &destination[..]);
    }

    fn vzstd_frame(payload: &[u8], declared_size: i32, crc: u32) -> Vec<u8> {
        let compressed = zstd::stream::encode_all(payload, 0).expect("compress the payload");

        let mut buffer = Vec::new();
        buffer.extend_from_slice(&VZSTD_HEADER.to_le_bytes());
        buffer.extend_from_slice(&crc.to_le_bytes());
        buffer.extend_from_slice(&compressed);
        buffer.extend_from_slice(&crc.to_le_bytes());
        buffer.extend_from_slice(&declared_size.to_le_bytes());
        buffer.extend_from_slice(&0u32.to_le_bytes());
        buffer.extend_from_slice(b"zsv");
        buffer
    }

    #[test]
    fn decompresses_a_small_valid_frame() {
        let payload = b"vzstd helper payload".repeat(8);
        let crc = crc32fast::hash(&payload);
        let buffer = vzstd_frame(&payload, payload.len() as i32, crc);
        let mut destination = vec![0u8; payload.len()];

        let written = VZstdUtil::decompress(&buffer, &mut destination, true)
            .expect("a valid VZstd frame decompresses");

        assert_eq!(payload.len() as i32, written);
        assert_eq!(payload, destination);
    }

    #[test]
    fn rejects_a_declared_size_above_the_cap() {
        let payload = b"small";
        let crc = crc32fast::hash(payload);

        for declared in [(MAX_DECOMPRESSED_SIZE as i32) + 1, i32::MAX] {
            let buffer = vzstd_frame(payload, declared, crc);
            let mut destination = vec![0u8; payload.len()];

            match VZstdUtil::decompress(&buffer, &mut destination, false) {
                Err(SteamError::Decompression(message)) => {
                    assert!(message.contains("too large"), "got: {message}")
                }
                other => panic!("expected a decompression error, got: {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_a_negative_declared_size() {
        let payload = b"small";
        let buffer = vzstd_frame(payload, -1, crc32fast::hash(payload));
        let mut destination = vec![0u8; payload.len()];

        match VZstdUtil::decompress(&buffer, &mut destination, false) {
            Err(SteamError::Decompression(message)) => {
                assert!(message.contains("negative"), "got: {message}")
            }
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_a_frame_inflating_past_its_declared_size() {
        let expanded = vec![0u8; 2 * 1024 * 1024];
        let declared = 64i32;
        let buffer = vzstd_frame(&expanded, declared, crc32fast::hash(&expanded));
        let mut destination = vec![0u8; declared as usize];

        match VZstdUtil::decompress(&buffer, &mut destination, false) {
            Err(SteamError::Decompression(message)) => {
                assert!(message.contains("inflates beyond"), "got: {message}")
            }
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_mismatched_header_and_footer_crcs() {
        let payload = b"payload";
        let crc = crc32fast::hash(payload);
        let mut buffer = vzstd_frame(payload, payload.len() as i32, crc);
        buffer[4..8].copy_from_slice(&(crc ^ 1).to_le_bytes());
        let mut destination = vec![0u8; payload.len()];

        match VZstdUtil::decompress(&buffer, &mut destination, false) {
            Err(SteamError::Decompression(message)) => {
                assert!(message.contains("CRCs do not match"), "got: {message}")
            }
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }
}
