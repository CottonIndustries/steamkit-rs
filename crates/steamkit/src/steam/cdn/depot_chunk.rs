//! Decrypting and decompressing depot chunks.
//!
//! A chunk has no header of its own. On the wire it looks like this:
//!
//! ```text
//! chunk := iv[16] ciphertext[..]
//! iv    := AES-256-ECB(depotKey, iv)      // the IV is stored ECB encrypted
//! ciphertext := AES-256-CBC(depotKey, iv, plaintext) with PKCS#7 padding
//! plaintext := "VSZa" zstd-frame           // Valve zstd container
//!            | "VZa"  lzma-frame           // Valve LZMA container ("VZ" + version 'a')
//!            | "PK\x03\x04" zip           // a plain PKzip archive
//! ```
//!
//! What describes a chunk (SHA-1 id, Adler32 of the decompressed data, offset,
//! compressed and uncompressed size) is in the manifest, see
//! [`ChunkData`].
//! [`DepotChunk::process`] decrypts and decompresses a chunk and checks it
//! against that.

use std::io::Read;

use aes::cipher::{
    block_padding::Pkcs7, Block, BlockCipherDecrypt, BlockModeDecrypt, KeyInit, KeyIvInit,
};

use crate::error::SteamError;
use crate::types::depot_manifest::ChunkData;
use crate::util::v_zip_util::VZipUtil;

/// The size of an AES block, in bytes.
const AES_BLOCK_SIZE: usize = 16;

/// The required size of a depot decryption key, in bytes.
const DEPOT_KEY_SIZE: usize = 32;

/// The largest decompressed depot chunk accepted, in bytes. Real chunks are a
/// few MiB at most; this is a sanity ceiling against hostile manifests.
///
/// The same ceiling is enforced when a manifest is decoded
/// (`MAX_MANIFEST_CHUNK_SIZE` in [`crate::types::depot_manifest`]), so a chunk
/// declaring more is rejected before an embedder sizes a buffer from
/// `uncompressed_length`. Embedders that allocate from
/// [`ChunkData::uncompressed_length`] can use this constant as their bound.
pub const MAX_DECOMPRESSED_CHUNK_SIZE: usize = 1024 * 1024 * 1024;

/// Decrypts and decompresses depot chunks.
pub struct DepotChunk;

impl DepotChunk {
    /// Decrypts `data` with the depot key, decompresses it into `destination`
    /// and verifies it against `info`.
    ///
    /// Returns the number of bytes written to `destination`.
    pub fn process(
        info: &ChunkData,
        data: &[u8],
        destination: &mut [u8],
        depot_key: &[u8],
    ) -> Result<usize, SteamError> {
        let expected_length = usize::try_from(info.uncompressed_length).map_err(|_| {
            SteamError::InvalidArgument(format!(
                "The chunk UncompressedLength ({}) does not fit in memory on this platform.",
                info.uncompressed_length
            ))
        })?;

        if expected_length > MAX_DECOMPRESSED_CHUNK_SIZE {
            return Err(SteamError::Decompression(format!(
                "The chunk UncompressedLength ({}) exceeds the maximum allowed size of {MAX_DECOMPRESSED_CHUNK_SIZE} bytes.",
                info.uncompressed_length
            )));
        }

        if destination.len() < expected_length {
            return Err(SteamError::InvalidArgument(format!(
                "The destination buffer must be longer than the chunk UncompressedLength ({}).",
                info.uncompressed_length
            )));
        }

        if depot_key.len() != DEPOT_KEY_SIZE {
            return Err(SteamError::InvalidArgument(format!(
                "Tried to decrypt depot chunk with non {DEPOT_KEY_SIZE} byte key!"
            )));
        }

        if data.len() < AES_BLOCK_SIZE {
            return Err(SteamError::Malformed(format!(
                "Not enough data in the depot chunk (was {} bytes).",
                data.len()
            )));
        }

        let cipher = aes::Aes256::new_from_slice(depot_key)
            .map_err(|_| SteamError::Crypto("Invalid depot key.".to_string()))?;

        // The first 16 bytes are the ECB-encrypted IV.
        let mut iv = [0u8; AES_BLOCK_SIZE];
        {
            let mut block = Block::<aes::Aes256>::default();
            block.copy_from_slice(&data[..AES_BLOCK_SIZE]);
            cipher.decrypt_block(&mut block);
            iv.copy_from_slice(block.as_slice());
        }

        // With CBC and padding, the plaintext is always smaller than the input.
        let ciphertext = &data[AES_BLOCK_SIZE..];
        if ciphertext.is_empty() || ciphertext.len() % AES_BLOCK_SIZE != 0 {
            return Err(SteamError::Malformed(format!(
                "The depot chunk has an invalid length (was {} bytes).",
                data.len()
            )));
        }

        let mut buffer = ciphertext.to_vec();
        let written = {
            let decryptor = cbc::Decryptor::<aes::Aes256>::new_from_slices(depot_key, &iv)
                .map_err(|_| SteamError::Crypto("Invalid depot key.".to_string()))?;

            let plaintext = decryptor
                .decrypt_padded::<Pkcs7>(&mut buffer)
                .map_err(|_| {
                    SteamError::Crypto("Failed to decrypt the depot chunk.".to_string())
                })?;

            plaintext.len()
        };

        if written < 16 {
            return Err(SteamError::Decompression(format!(
                "Not enough data in the decrypted depot chunk (was {written} bytes)."
            )));
        }

        let plaintext = &buffer[..written];

        let written_decompressed: i32 = if plaintext.starts_with(b"VSZa") {
            // Zstd
            decompress_vzstd_capped(plaintext, destination, expected_length)?
        } else if plaintext.starts_with(b"VZa") {
            // LZMA
            decompress_vzip_capped(plaintext, destination, expected_length)?
        } else if plaintext.starts_with(b"PK\x03\x04") {
            // PKzip
            decompress_pkzip_capped(plaintext, destination, expected_length)?
        } else {
            return Err(SteamError::Decompression(format!(
                "Unexpected depot chunk compression (first four bytes are {}).",
                hex::encode_upper(&plaintext[..4])
            )));
        };

        if info.uncompressed_length as i32 != written_decompressed {
            return Err(SteamError::Decompression(format!(
                "Processed data checksum failed to decompressed to the expected chunk uncompressed length. (was {written_decompressed}, should be {})",
                info.uncompressed_length
            )));
        }

        let written_decompressed = usize::try_from(written_decompressed).map_err(|_| {
            SteamError::Decompression(
                "The decompressed depot chunk has a negative length.".to_string(),
            )
        })?;

        let data_crc = DepotChunk::adler_hash(&destination[..written_decompressed]);

        if data_crc != info.checksum {
            return Err(SteamError::Decompression(
                "Processed data checksum is incorrect! Downloaded depot chunk is corrupt or invalid/wrong depot key?".to_string(),
            ));
        }

        Ok(written_decompressed)
    }

    /// Adler32 of `input` with a seed of zero.
    ///
    /// Note: with a zero seed, `s1` starts at 0 rather than the 1 that RFC 1950
    /// uses. That's what Steam's chunk checksums expect.
    pub fn adler_hash(input: &[u8]) -> u32 {
        // See https://www.rfc-editor.org/rfc/rfc1950.html
        //
        // Largest prime below 65536.
        const BASE: u32 = 65521;

        let mut s1: u32 = 0;
        let mut s2: u32 = 0;

        for &byte in input {
            s1 = (s1 + u32::from(byte)) % BASE;
            s2 = (s2 + s1) % BASE;
        }

        (s2 << 16) | s1
    }
}

/// The version byte of the VZip container accepted for depot chunks.
const VZIP_VERSION: u8 = b'a';

/// Decompresses a VZip (LZMA) buffer, rejecting it before decoding when the
/// container's declared output size differs from the chunk's expected size.
///
/// The footer size is server-controlled; checking it up front keeps a small
/// hostile chunk from driving a CPU-bound LZMA decode before being rejected.
fn decompress_vzip_capped(
    buffer: &[u8],
    destination: &mut [u8],
    expected_length: usize,
) -> Result<i32, SteamError> {
    let frame = VZipUtil::read_frame(buffer, VZIP_VERSION)?;

    if frame.decompressed_size as usize != expected_length {
        return Err(SteamError::Decompression(format!(
            "VZip data declares {} bytes, but the chunk is {expected_length} bytes long.",
            frame.decompressed_size
        )));
    }

    if destination.len() < expected_length {
        return Err(SteamError::InvalidArgument(
            "The destination buffer is smaller than the decompressed data size.".to_string(),
        ));
    }

    VZipUtil::decompress(buffer, &mut destination[..expected_length], false)
}

/// The magic that starts a VZstd stream.
const VZSTD_HEADER: u32 = 0x615A_5356;

/// Magic and CRC.
const VZSTD_HEADER_LENGTH: usize = 8;

/// CRC, decompressed size, unknown and magic.
const VZSTD_FOOTER_LENGTH: usize = 15;

/// Decompresses a VZstd buffer, inflating at most to the chunk's expected size.
fn decompress_vzstd_capped(
    buffer: &[u8],
    destination: &mut [u8],
    expected_length: usize,
) -> Result<i32, SteamError> {
    if buffer.len() < VZSTD_HEADER_LENGTH + VZSTD_FOOTER_LENGTH {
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

    let footer = buffer.len() - VZSTD_FOOTER_LENGTH;
    let size_decompressed = i32::from_le_bytes([
        buffer[footer + 4],
        buffer[footer + 5],
        buffer[footer + 6],
        buffer[footer + 7],
    ]);

    if &buffer[buffer.len() - 3..] != b"zsv" {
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

    if destination.len() < declared {
        return Err(SteamError::InvalidArgument(
            "The destination buffer is smaller than the decompressed data size.".to_string(),
        ));
    }

    // Never inflate past the smaller of the manifest's expected length and the
    // container's declaration; the extra byte detects an over-long frame.
    let cap = declared.min(expected_length);
    let input = &buffer[VZSTD_HEADER_LENGTH..footer];
    let mut decoder = zstd::stream::read::Decoder::with_buffer(input)
        .map_err(|_| SteamError::Decompression("Failed to decompress Zstd.".to_string()))?;
    decoder
        .window_log_max(zstd_window_log_max(cap))
        .map_err(|_| SteamError::Decompression("Failed to decompress Zstd.".to_string()))?;

    let mut decompressed = Vec::with_capacity(cap.min(input.len().saturating_mul(4)));

    decoder
        .take(cap as u64 + 1)
        .read_to_end(&mut decompressed)
        .map_err(|_| SteamError::Decompression("Failed to decompress Zstd.".to_string()))?;

    if decompressed.len() > cap {
        return Err(SteamError::Decompression(format!(
            "The Zstd frame inflates beyond its declared size of {cap} bytes."
        )));
    }

    if decompressed.len() != declared {
        return Err(SteamError::Decompression(format!(
            "Failed to decompress Zstd (expected {size_decompressed} bytes, got {}).",
            decompressed.len()
        )));
    }

    destination[..declared].copy_from_slice(&decompressed);

    Ok(size_decompressed)
}

/// The zstd window log cap for a chunk of at most `cap` output bytes: small
/// chunks never get a large decoder window, and the cap is at most 2^27.
fn zstd_window_log_max(cap: usize) -> u32 {
    let ceil_log = usize::BITS - (cap.max(1) - 1).leading_zeros();

    (ceil_log + 1).clamp(23, 27)
}

/// End of central directory signature.
const ZIP_END_OF_CENTRAL_DIRECTORY: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];

/// Central directory file header signature.
const ZIP_CENTRAL_FILE_HEADER: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];

/// Local file header signature.
const ZIP_LOCAL_FILE_HEADER: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];

/// Compression method: stored.
const ZIP_COMPRESSION_STORED: u16 = 0;

/// Compression method: deflate.
const ZIP_COMPRESSION_DEFLATE: u16 = 8;

/// Decompresses a single-entry PKzip buffer, inflating at most to the entry's
/// declared size (which must not exceed the chunk's expected size).
fn decompress_pkzip_capped(
    data: &[u8],
    destination: &mut [u8],
    expected_length: usize,
) -> Result<i32, SteamError> {
    let eocd = find_zip_end_of_central_directory(data).ok_or_else(|| {
        SteamError::Decompression(
            "The zip archive has no end of central directory record.".to_string(),
        )
    })?;

    // `find_zip_end_of_central_directory` only returns offsets with 22 bytes left.
    let total_entries = u16::from_le_bytes([data[eocd + 10], data[eocd + 11]]) as usize;
    let central_offset = u32::from_le_bytes([
        data[eocd + 16],
        data[eocd + 17],
        data[eocd + 18],
        data[eocd + 19],
    ]) as usize;

    if total_entries != 1 {
        return Err(SteamError::Decompression(
            "Expected the zip to contain only one file.".to_string(),
        ));
    }

    let central_end = central_offset.checked_add(46).ok_or_else(|| {
        SteamError::Decompression("The zip central directory is truncated.".to_string())
    })?;
    let header = data.get(central_offset..central_end).ok_or_else(|| {
        SteamError::Decompression("The zip central directory is truncated.".to_string())
    })?;

    if header[..4] != ZIP_CENTRAL_FILE_HEADER {
        return Err(SteamError::Decompression(
            "Expecting a central directory file header in the zip archive.".to_string(),
        ));
    }

    let method = u16::from_le_bytes([header[10], header[11]]);
    let compressed_size =
        u32::from_le_bytes([header[20], header[21], header[22], header[23]]) as usize;
    let uncompressed_size =
        u32::from_le_bytes([header[24], header[25], header[26], header[27]]) as usize;
    let local_header_offset =
        u32::from_le_bytes([header[42], header[43], header[44], header[45]]) as usize;

    if compressed_size == u32::MAX as usize || uncompressed_size == u32::MAX as usize {
        return Err(SteamError::Decompression(
            "Zip64 archives are not supported.".to_string(),
        ));
    }

    if uncompressed_size > expected_length {
        return Err(SteamError::Decompression(format!(
            "The zip entry declares {uncompressed_size} bytes, but the chunk is {expected_length} bytes long."
        )));
    }

    if destination.len() < uncompressed_size {
        return Err(SteamError::InvalidArgument(
            "The destination buffer is smaller than the decompressed data size.".to_string(),
        ));
    }

    let local_end = local_header_offset.checked_add(30).ok_or_else(|| {
        SteamError::Decompression("The zip local file header is truncated.".to_string())
    })?;
    let local = data.get(local_header_offset..local_end).ok_or_else(|| {
        SteamError::Decompression("The zip local file header is truncated.".to_string())
    })?;

    if local[..4] != ZIP_LOCAL_FILE_HEADER {
        return Err(SteamError::Decompression(
            "Expecting a local file header in the zip archive.".to_string(),
        ));
    }

    let name_length = u16::from_le_bytes([local[26], local[27]]) as usize;
    let extra_length = u16::from_le_bytes([local[28], local[29]]) as usize;
    let start = local_end
        .checked_add(name_length)
        .and_then(|offset| offset.checked_add(extra_length))
        .ok_or_else(|| SteamError::Decompression("The zip entry data is truncated.".to_string()))?;
    let end = start
        .checked_add(compressed_size)
        .ok_or_else(|| SteamError::Decompression("The zip entry data is truncated.".to_string()))?;
    let compressed = data
        .get(start..end)
        .ok_or_else(|| SteamError::Decompression("The zip entry data is truncated.".to_string()))?;

    match method {
        ZIP_COMPRESSION_STORED => {
            if compressed.len() != uncompressed_size {
                return Err(SteamError::Decompression(format!(
                    "The zip entry is {} bytes long, but the archive declares {uncompressed_size} bytes.",
                    compressed.len()
                )));
            }

            destination[..uncompressed_size].copy_from_slice(compressed);

            Ok(uncompressed_size as i32)
        }
        ZIP_COMPRESSION_DEFLATE => {
            // Never reserve what the archive claims; inflate at most one byte
            // past the declared size so an over-long stream is detected.
            let mut decompressed =
                Vec::with_capacity(uncompressed_size.min(compressed.len().saturating_mul(4)));
            let decoder = flate2::read::DeflateDecoder::new(compressed);

            decoder
                .take(uncompressed_size as u64 + 1)
                .read_to_end(&mut decompressed)
                .map_err(|error| {
                    SteamError::Decompression(format!("Failed to inflate zip entry: {error}"))
                })?;

            if decompressed.len() > uncompressed_size {
                return Err(SteamError::Decompression(
                    "The zip entry inflates beyond its declared size.".to_string(),
                ));
            }

            if decompressed.len() != uncompressed_size {
                return Err(SteamError::Decompression(format!(
                    "The zip entry is {} bytes long, but the archive declares {uncompressed_size} bytes.",
                    decompressed.len()
                )));
            }

            destination[..uncompressed_size].copy_from_slice(&decompressed);

            Ok(uncompressed_size as i32)
        }
        other => Err(SteamError::Decompression(format!(
            "The zip entry uses the unsupported compression method {other}."
        ))),
    }
}

/// Finds the end of central directory record.
fn find_zip_end_of_central_directory(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }

    // The record is at the end, after an optional comment of up to 65535 bytes.
    let maximum = std::cmp::min(data.len(), 0xFFFF + 22);
    let start = data.len() - maximum;

    for offset in (start..=data.len() - 22).rev() {
        if data[offset..offset + 4] == ZIP_END_OF_CENTRAL_DIRECTORY {
            return Some(offset);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use aes::cipher::{BlockCipherEncrypt, BlockModeEncrypt};
    use cbc::Encryptor as CbcEncryptor;

    const TEST_KEY: [u8; 32] = [0x42; 32];

    /// Encrypts `plaintext` as a depot chunk: ECB-encrypted IV followed by
    /// AES-256-CBC ciphertext.
    fn encrypt_chunk(plaintext: &[u8]) -> Vec<u8> {
        let iv = [0x24u8; AES_BLOCK_SIZE];
        let cipher = aes::Aes256::new_from_slice(&TEST_KEY).expect("the test key is 32 bytes");
        let mut encrypted_iv = Block::<aes::Aes256>::default();
        encrypted_iv.copy_from_slice(&iv);
        cipher.encrypt_block(&mut encrypted_iv);

        let encryptor =
            CbcEncryptor::<aes::Aes256>::new_from_slices(&TEST_KEY, &iv).expect("valid key and IV");
        let mut buffer = plaintext.to_vec();
        buffer.resize(plaintext.len() + AES_BLOCK_SIZE, 0);
        let ciphertext = encryptor
            .encrypt_padded::<Pkcs7>(&mut buffer, plaintext.len())
            .expect("the buffer has room for one padding block")
            .to_vec();

        let mut encrypted = Vec::with_capacity(AES_BLOCK_SIZE + ciphertext.len());
        encrypted.extend_from_slice(encrypted_iv.as_slice());
        encrypted.extend_from_slice(&ciphertext);
        encrypted
    }

    fn chunk_info(plaintext: &[u8], encrypted: &[u8]) -> ChunkData {
        ChunkData::with_values(
            Vec::new(),
            DepotChunk::adler_hash(plaintext),
            0,
            encrypted.len() as u32,
            plaintext.len() as u32,
        )
    }

    fn vzstd_payload(plaintext: &[u8], declared_size: i32) -> Vec<u8> {
        let compressed =
            zstd::stream::encode_all(plaintext, 0).expect("in-memory zstd cannot fail");
        let crc = crc32fast::hash(plaintext);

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

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(data)
            .expect("in-memory deflate cannot fail");
        encoder.finish().expect("in-memory deflate cannot fail")
    }

    /// Builds a single-entry ZIP archive around `entry_data`.
    fn zip_with_entry(method: u16, uncompressed_size: u32, entry_data: &[u8]) -> Vec<u8> {
        let name = b"entry";
        let mut data = Vec::new();

        data.extend_from_slice(&ZIP_LOCAL_FILE_HEADER);
        data.extend_from_slice(&20u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&method.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&(entry_data.len() as u32).to_le_bytes());
        data.extend_from_slice(&uncompressed_size.to_le_bytes());
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(name);
        data.extend_from_slice(entry_data);

        let central_offset = data.len();

        data.extend_from_slice(&ZIP_CENTRAL_FILE_HEADER);
        data.extend_from_slice(&20u16.to_le_bytes());
        data.extend_from_slice(&20u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&method.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&(entry_data.len() as u32).to_le_bytes());
        data.extend_from_slice(&uncompressed_size.to_le_bytes());
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(name);

        let central_size = data.len() - central_offset;

        data.extend_from_slice(&ZIP_END_OF_CENTRAL_DIRECTORY);
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&(central_size as u32).to_le_bytes());
        data.extend_from_slice(&(central_offset as u32).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());

        data
    }

    #[test]
    fn processes_a_valid_capped_vzstd_chunk() {
        let plaintext = b"capped vzstd chunk payload".repeat(4);
        let payload = vzstd_payload(&plaintext, plaintext.len() as i32);
        let encrypted = encrypt_chunk(&payload);
        let chunk = chunk_info(&plaintext, &encrypted);
        let mut destination = vec![0u8; plaintext.len()];

        let written = DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY)
            .expect("a valid VZstd chunk processes");

        assert_eq!(plaintext.len(), written);
        assert_eq!(plaintext, destination);
    }

    #[test]
    fn rejects_a_vzstd_chunk_that_inflates_past_its_declared_size() {
        let expanded = vec![0u8; 2 * 1024 * 1024];
        let payload = vzstd_payload(&expanded, 64);
        let encrypted = encrypt_chunk(&payload);
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, encrypted.len() as u32, 64);
        let mut destination = vec![0u8; 64];

        match DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY) {
            Err(SteamError::Decompression(message)) => {
                assert!(message.contains("declared"), "got: {message}")
            }
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }

    #[test]
    fn processes_a_valid_capped_pkzip_chunk() {
        let plaintext = b"capped pkzip chunk payload".repeat(4);
        let payload = zip_with_entry(8, plaintext.len() as u32, &deflate(&plaintext));
        let encrypted = encrypt_chunk(&payload);
        let chunk = chunk_info(&plaintext, &encrypted);
        let mut destination = vec![0u8; plaintext.len()];

        let written = DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY)
            .expect("a valid PKzip chunk processes");

        assert_eq!(plaintext.len(), written);
        assert_eq!(plaintext, destination);
    }

    #[test]
    fn processes_a_stored_pkzip_chunk() {
        let plaintext = b"stored pkzip chunk payload".repeat(4);
        let payload = zip_with_entry(0, plaintext.len() as u32, &plaintext);
        let encrypted = encrypt_chunk(&payload);
        let chunk = chunk_info(&plaintext, &encrypted);
        let mut destination = vec![0u8; plaintext.len()];

        let written = DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY)
            .expect("a stored PKzip chunk processes");

        assert_eq!(plaintext.len(), written);
        assert_eq!(plaintext, destination);
    }

    #[test]
    fn rejects_a_pkzip_chunk_that_inflates_past_its_declared_size() {
        let expanded = vec![0u8; 2 * 1024 * 1024];
        let payload = zip_with_entry(8, 64, &deflate(&expanded));
        let encrypted = encrypt_chunk(&payload);
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, encrypted.len() as u32, 64);
        let mut destination = vec![0u8; 64];

        match DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY) {
            Err(SteamError::Decompression(message)) => {
                assert!(message.contains("inflates beyond"), "got: {message}")
            }
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_a_pkzip_chunk_whose_declared_size_exceeds_the_chunk_length() {
        let payload = zip_with_entry(8, 4096, &deflate(b"small"));
        let encrypted = encrypt_chunk(&payload);
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, encrypted.len() as u32, 64);
        let mut destination = vec![0u8; 64];

        assert!(matches!(
            DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY),
            Err(SteamError::Decompression(_))
        ));
    }

    #[test]
    fn rejects_a_chunk_above_the_decompression_ceiling() {
        let oversized = (MAX_DECOMPRESSED_CHUNK_SIZE + 1) as u32;
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, 0, oversized);
        let encrypted = vec![0u8; 32];
        let mut destination = Vec::new();

        assert!(matches!(
            DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY),
            Err(SteamError::Decompression(_))
        ));
    }

    fn vzip_with_declared_size(plaintext: &[u8], declared_size: i32) -> Vec<u8> {
        let mut payload =
            VZipUtil::compress(plaintext).expect("in-memory VZip compression cannot fail");
        let offset = payload.len() - 6;
        payload[offset..offset + 4].copy_from_slice(&declared_size.to_le_bytes());
        payload
    }

    #[test]
    fn processes_a_valid_capped_vzip_chunk() {
        let plaintext = b"capped vzip chunk payload".repeat(4);
        let payload = VZipUtil::compress(&plaintext).expect("the test payload compresses");
        let encrypted = encrypt_chunk(&payload);
        let chunk = chunk_info(&plaintext, &encrypted);
        let mut destination = vec![0u8; plaintext.len() + 16];

        let written = DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY)
            .expect("a valid VZip chunk processes");

        assert_eq!(plaintext.len(), written);
        assert_eq!(plaintext, destination[..written]);
    }

    #[test]
    fn rejects_a_vzip_chunk_whose_declared_size_exceeds_the_chunk_length() {
        let plaintext = vec![0u8; 4096];
        let payload = VZipUtil::compress(&plaintext).expect("the test payload compresses");
        let encrypted = encrypt_chunk(&payload);
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, encrypted.len() as u32, 64);
        // Room for the declared size, so an uncapped path would decode all of
        // it before noticing the manifest length mismatch.
        let mut destination = vec![0u8; plaintext.len()];

        match DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY) {
            Err(SteamError::Decompression(message)) => assert!(
                message.contains("VZip data declares 4096 bytes, but the chunk is 64 bytes long"),
                "got: {message}"
            ),
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_a_vzip_chunk_declaring_a_huge_output_before_decoding() {
        let payload = vzip_with_declared_size(b"small", MAX_DECOMPRESSED_CHUNK_SIZE as i32);
        let encrypted = encrypt_chunk(&payload);
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, encrypted.len() as u32, 64);
        let mut destination = vec![0u8; 64];

        match DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY) {
            Err(SteamError::Decompression(message)) => assert!(
                message.contains("declares 1073741824 bytes, but the chunk is 64 bytes long"),
                "got: {message}"
            ),
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_a_vzip_chunk_that_declares_less_than_the_chunk_length() {
        let payload = vzip_with_declared_size(b"small", 4);
        let encrypted = encrypt_chunk(&payload);
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, encrypted.len() as u32, 64);
        let mut destination = vec![0u8; 64];

        match DepotChunk::process(&chunk, &encrypted, &mut destination, &TEST_KEY) {
            Err(SteamError::Decompression(message)) => assert!(
                message.contains("VZip data declares 4 bytes, but the chunk is 64 bytes long"),
                "got: {message}"
            ),
            other => panic!("expected a decompression error, got: {other:?}"),
        }
    }

    #[test]
    fn zstd_window_log_max_is_bounded() {
        assert_eq!(23, zstd_window_log_max(0));
        assert_eq!(23, zstd_window_log_max(1024));
        assert_eq!(27, zstd_window_log_max(MAX_DECOMPRESSED_CHUNK_SIZE));
    }
}
