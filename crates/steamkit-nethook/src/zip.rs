//! Gzip decompression for multi messages.
//!
//! Only gzip is accepted; a zlib stream is rejected.

use std::io::Read;

use flate2::read::GzDecoder;

/// Largest buffer the inflater will allocate. The caller's wire frame is
/// capped at 16 MiB, so a larger declared size is hostile or corrupt.
const MAX_DECOMPRESSED_LEN: u32 = 64 * 1024 * 1024;

/// Decompresses a gzip stream into a buffer of exactly `decompressed_len` bytes.
///
/// Returns `None` when the stream is truncated, corrupt, declares an
/// unreasonable length, or doesn't decompress to exactly `decompressed_len`
/// bytes.
pub fn inflate(compressed: &[u8], decompressed_len: u32) -> Option<Vec<u8>> {
    // The declared length comes from the peer: check it before allocating.
    if decompressed_len > MAX_DECOMPRESSED_LEN {
        return None;
    }

    let mut decoder = GzDecoder::new(compressed);
    let mut out = vec![0u8; decompressed_len as usize];

    let mut filled = 0usize;
    while filled < out.len() {
        match decoder.read(&mut out[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(_) => return None,
        }
    }

    // The stream has to end exactly at `decompressed_len` bytes. One more
    // read tells us whether it did.
    let mut probe = [0u8; 1];
    match decoder.read(&mut probe) {
        Ok(0) => Some(out),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::GzEncoder;
    use flate2::Compression;

    use super::*;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn inflates_a_stream_to_its_exact_length() {
        assert_eq!(Some(vec![1, 2, 3]), inflate(&gzip(&[1, 2, 3]), 3));
    }

    #[test]
    fn rejects_an_oversized_declared_length_before_allocating() {
        let compressed = gzip(&[1, 2, 3]);
        assert_eq!(None, inflate(&compressed, MAX_DECOMPRESSED_LEN + 1));
        assert_eq!(None, inflate(&compressed, u32::MAX));
    }
}
