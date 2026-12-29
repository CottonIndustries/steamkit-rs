//! `DepotManifest` tests.
//!
//! File names in a manifest use the platform's path separator, so the
//! expected names are built with [`MAIN_SEPARATOR_STR`].

mod common;

use std::path::MAIN_SEPARATOR_STR;
use std::time::{Duration, UNIX_EPOCH};

use steamkit::error::SteamError;
use steamkit::types::depot_manifest::{ChunkData, DepotManifest, FileData};

/// The decryption key of depot 440.
const DEPOT440_DECRYPTION_KEY: [u8; 32] = [
    0x44, 0xCE, 0x5C, 0x52, 0x97, 0xA4, 0x15, 0xA1, 0xA6, 0xF6, 0x9C, 0x85, 0x60, 0x37, 0xA5, 0xA2,
    0xFD, 0xD8, 0x2C, 0xD4, 0x74, 0xFA, 0x65, 0x9E, 0xDF, 0xB4, 0xD5, 0x9B, 0x2A, 0xBC, 0x55, 0xFC,
];

/// The creation time of the depot 440 manifest: 2013-04-17T20:39:24Z.
const CREATION_TIME_UNIX_SECONDS: u64 = 1_366_231_164;

/// The magic that starts the signature section of a manifest (`0x1B81B817`,
/// little endian).
const SIGNATURE_MAGIC: [u8; 4] = [0x17, 0xB8, 0x81, 0x1B];

/// Reads one of the manifest test assets.
fn read_manifest(name: &str) -> Vec<u8> {
    common::read_data_file(name)
}

/// Finds the first occurrence of `needle` in `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }

    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Checks the decrypted depot 440 manifest.
fn assert_decrypted_manifest(manifest: &DepotManifest) {
    assert!(!manifest.filenames_encrypted());
    assert_eq!(440u32, manifest.depot_id());
    assert_eq!(1118032470228587934u64, manifest.manifest_gid());
    assert_eq!(825745u64, manifest.total_uncompressed_size());
    assert_eq!(43168u64, manifest.total_compressed_size());

    let files = manifest
        .files()
        .expect("the decrypted manifest holds its files");

    assert_eq!(7usize, files.len());

    assert_eq!(
        UNIX_EPOCH + Duration::from_secs(CREATION_TIME_UNIX_SECONDS),
        manifest.creation_time()
    );

    let expected_names = [
        format!("bin{MAIN_SEPARATOR_STR}dxsupport.cfg"),
        format!("bin{MAIN_SEPARATOR_STR}dxsupport.csv"),
        format!("bin{MAIN_SEPARATOR_STR}dxsupport_episodic.cfg"),
        format!("bin{MAIN_SEPARATOR_STR}dxsupport_sp.cfg"),
        format!("bin{MAIN_SEPARATOR_STR}vidcfg.bin"),
        format!("hl2{MAIN_SEPARATOR_STR}media{MAIN_SEPARATOR_STR}startupvids.txt"),
        format!("tf{MAIN_SEPARATOR_STR}media{MAIN_SEPARATOR_STR}startupvids.txt"),
    ];

    for (index, expected_name) in expected_names.iter().enumerate() {
        assert_eq!(expected_name, &files[index].file_name);
    }

    assert_eq!(0u32, files[0].flags);
    assert_eq!(398709u64, files[0].total_size);
    assert_eq!(
        hex::decode("BAC8E2657470B2EB70D6DDCD6C07004BE8738697")
            .expect("the file hash is valid hex"),
        files[2].file_hash
    );

    for file in files {
        // The name hash is the SHA-1 of the name with backslashes.
        let name_hash = common::sha1(file.file_name.replace('/', "\\").as_bytes());
        assert_eq!(name_hash.to_vec(), file.file_name_hash);

        assert!(file.link_target.is_some());
        assert_eq!(1usize, file.chunks.len());
    }

    let chunk = &files[6].chunks[0];
    assert_eq!(963249608u32, chunk.checksum);
    assert_eq!(144u32, chunk.compressed_length);
    assert_eq!(17u32, chunk.uncompressed_length);
    assert_eq!(0u64, chunk.offset);

    let expected_chunk_id =
        hex::decode("94020BDE145A521EDEC9A9424E7A90FD042481E9").expect("the chunk id is valid hex");

    assert_eq!(
        expected_chunk_id.as_slice(),
        chunk.chunk_id.as_deref().unwrap_or(&[])
    );
}

#[test]
fn parses_and_decrypts_manifest_version4() {
    let manifest_data = read_manifest("depot_440_1118032470228587934_v4.manifest");

    let mut manifest = match DepotManifest::deserialize(&manifest_data) {
        Ok(manifest) => manifest,
        Err(error) => panic!("the v4 manifest must be parsed, got: {error}"),
    };

    assert!(manifest.filenames_encrypted());
    assert_eq!(1195249848u32, manifest.encrypted_crc());

    assert!(manifest.decrypt_filenames(&DEPOT440_DECRYPTION_KEY));

    assert_decrypted_manifest(&manifest);
}

#[test]
fn parses_and_decrypts_manifest() {
    let manifest_data = read_manifest("depot_440_1118032470228587934.manifest");

    let mut manifest = match DepotManifest::deserialize(&manifest_data) {
        Ok(manifest) => manifest,
        Err(error) => panic!("the manifest must be parsed, got: {error}"),
    };

    assert!(manifest.filenames_encrypted());
    assert_eq!(1606273976u32, manifest.encrypted_crc());

    assert!(manifest.decrypt_filenames(&DEPOT440_DECRYPTION_KEY));

    assert_decrypted_manifest(&manifest);
}

#[test]
fn parses_decrypted_manifest() {
    let manifest_data = read_manifest("depot_440_1118032470228587934_decrypted.manifest");

    let manifest = match DepotManifest::deserialize(&manifest_data) {
        Ok(manifest) => manifest,
        Err(error) => panic!("the decrypted manifest must be parsed, got: {error}"),
    };

    assert_decrypted_manifest(&manifest);
}

#[test]
fn roundtrip_serializes_manifest_encrypted_manifest() {
    let manifest_data = read_manifest("depot_440_1118032470228587934.manifest");

    let manifest = match DepotManifest::deserialize(&manifest_data) {
        Ok(manifest) => manifest,
        Err(error) => panic!("the manifest must be parsed, got: {error}"),
    };

    let mut actual = Vec::new();
    if let Err(error) = manifest.serialize(&mut actual) {
        panic!("the manifest must be serialized, got: {error}");
    }

    // We are unable to write signatures, so validate everything except for the signature
    let expected = manifest_data;

    let actual_offset = find_subslice(&actual, &SIGNATURE_MAGIC)
        .unwrap_or_else(|| panic!("the serialized manifest must hold a signature section"));
    let expected_offset = find_subslice(&expected, &SIGNATURE_MAGIC)
        .unwrap_or_else(|| panic!("the manifest must hold a signature section"));

    assert!(actual_offset > 0);
    assert!(expected_offset > 0);
    assert_eq!(&expected[..expected_offset], &actual[..actual_offset]);

    let expected_signature_length = i32::from_le_bytes(
        expected[expected_offset + 4..expected_offset + 8]
            .try_into()
            .expect("the signature length is readable"),
    );
    let actual_signature_length = i32::from_le_bytes(
        actual[actual_offset + 4..actual_offset + 8]
            .try_into()
            .expect("the signature length is readable"),
    );

    assert_eq!(131, expected_signature_length);
    assert_eq!(0, actual_signature_length);

    let expected_tail = expected_offset + expected_signature_length as usize + 8;
    let actual_tail = actual_offset + 8;

    assert_eq!(&expected[expected_tail..], &actual[actual_tail..]);
}

#[test]
fn rejects_a_chunk_that_lies_outside_the_file() {
    let mut manifest = DepotManifest::new();
    manifest.set_files(Some(vec![FileData {
        file_name: "file.bin".to_string(),
        total_size: 10,
        chunks: vec![ChunkData::with_values(vec![0], 0, 11, 0, 1)],
        ..Default::default()
    }]));

    let mut data = Vec::new();
    manifest
        .serialize(&mut data)
        .expect("the manifest serializes");

    match DepotManifest::deserialize(&data) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("file.bin"), "got: {message}");
            assert!(message.contains("chunk 0"), "got: {message}");
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn rejects_overlapping_chunks() {
    let mut manifest = DepotManifest::new();
    manifest.set_files(Some(vec![FileData {
        file_name: "file.bin".to_string(),
        total_size: 15,
        chunks: vec![
            ChunkData::with_values(vec![0], 0, 0, 0, 10),
            ChunkData::with_values(vec![1], 0, 5, 0, 5),
        ],
        ..Default::default()
    }]));

    let mut data = Vec::new();
    manifest
        .serialize(&mut data)
        .expect("the manifest serializes");

    match DepotManifest::deserialize(&data) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("overlaps"), "got: {message}")
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn rejects_chunks_that_do_not_add_up_to_the_file_size() {
    let mut manifest = DepotManifest::new();
    manifest.set_files(Some(vec![FileData {
        file_name: "file.bin".to_string(),
        total_size: 20,
        chunks: vec![ChunkData::with_values(vec![0], 0, 0, 0, 10)],
        ..Default::default()
    }]));

    let mut data = Vec::new();
    manifest
        .serialize(&mut data)
        .expect("the manifest serializes");

    match DepotManifest::deserialize(&data) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("add up to"), "got: {message}")
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn accepts_a_file_with_contiguous_chunks() {
    let mut manifest = DepotManifest::new();
    manifest.set_files(Some(vec![FileData {
        file_name: "file.bin".to_string(),
        total_size: 15,
        chunks: vec![
            ChunkData::with_values(vec![0], 0, 0, 0, 10),
            ChunkData::with_values(vec![1], 0, 10, 0, 5),
        ],
        ..Default::default()
    }]));

    let mut data = Vec::new();
    manifest
        .serialize(&mut data)
        .expect("the manifest serializes");

    let parsed = DepotManifest::deserialize(&data).expect("the manifest is valid");
    let files = parsed.files().expect("the files are present");

    assert_eq!(2, files[0].chunks.len());
    assert_eq!(15, files[0].total_size);
}

#[test]
fn rejects_a_manifest_whose_payload_does_not_match_its_crc() {
    let mut manifest_data = read_manifest("depot_440_1118032470228587934_decrypted.manifest");

    let offset = find_subslice(&manifest_data, b"dxsupport").expect("the fixture has a file name");
    // Keep the protobuf valid: change the string content, not its framing.
    manifest_data[offset] ^= 0x01;

    match DepotManifest::deserialize(&manifest_data) {
        Err(SteamError::Malformed(message)) => assert!(message.contains("CRC"), "got: {message}"),
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

/// The magic that starts the payload section of a manifest (`0x71F617D0`,
/// little endian).
const PAYLOAD_MAGIC: [u8; 4] = [0xD0, 0x17, 0xF6, 0x71];

#[test]
fn rejects_a_protobuf_manifest_with_too_many_mappings() {
    // Each empty mapping is 2 wire bytes but would decode to a full FileData,
    // so more mappings than the decoder allows must be rejected before decoding.
    let mapping_count = 1_000_001usize;
    let payload_len = mapping_count * 2;
    let mut data = Vec::with_capacity(8 + payload_len);
    data.extend_from_slice(&PAYLOAD_MAGIC);
    data.extend_from_slice(&(payload_len as u32).to_le_bytes());
    for _ in 0..mapping_count {
        data.push(0x0A); // Field 1 (mappings), length-delimited.
        data.push(0x00); // An empty FileMapping.
    }

    match DepotManifest::deserialize(&data) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("file mappings"), "got: {message}")
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn roundtrip_serializes_manifest_byte_identical() {
    let manifest_data = read_manifest("depot_440_1118032470228587934_decrypted.manifest");

    let manifest = match DepotManifest::deserialize(&manifest_data) {
        Ok(manifest) => manifest,
        Err(error) => panic!("the decrypted manifest must be parsed, got: {error}"),
    };

    let mut actual = Vec::new();
    if let Err(error) = manifest.serialize(&mut actual) {
        panic!("the manifest must be serialized, got: {error}");
    }

    assert_eq!(manifest_data, actual);
}

/// The largest file a manifest may declare: 64 GiB.
const MAX_MANIFEST_FILE_SIZE: u64 = 64 * 1024 * 1024 * 1024;

/// The largest chunk a manifest may declare: 1 GiB.
const MAX_MANIFEST_CHUNK_SIZE: u64 = 1024 * 1024 * 1024;

/// Serializes a manifest holding one file and parses it back.
fn roundtrip_manifest(
    total_size: u64,
    chunks: Vec<ChunkData>,
) -> Result<DepotManifest, SteamError> {
    let mut manifest = DepotManifest::new();
    manifest.set_files(Some(vec![FileData {
        file_name: "file.bin".to_string(),
        total_size,
        chunks,
        ..Default::default()
    }]));

    let mut data = Vec::new();
    manifest
        .serialize(&mut data)
        .expect("the manifest serializes");
    DepotManifest::deserialize(&data)
}

#[test]
fn rejects_a_file_above_the_manifest_size_ceiling() {
    let chunk = ChunkData::with_values(vec![0], 0, 0, 0, 1);
    match roundtrip_manifest(MAX_MANIFEST_FILE_SIZE + 1, vec![chunk]) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("file.bin"), "got: {message}");
            assert!(message.contains("more than the limit"), "got: {message}");
            assert!(
                message.contains(&(MAX_MANIFEST_FILE_SIZE + 1).to_string()),
                "got: {message}"
            );
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn rejects_a_chunk_above_the_manifest_chunk_ceiling() {
    // The shape reported for the samples: one chunk filling a 4 GiB - 1 file.
    let file_size = u64::from(u32::MAX);
    let chunk = ChunkData::with_values(vec![0], 0, 0, 0, u32::MAX);
    match roundtrip_manifest(file_size, vec![chunk]) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("chunk 0"), "got: {message}");
            assert!(message.contains("file.bin"), "got: {message}");
            assert!(message.contains("limit"), "got: {message}");
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn rejects_an_oversized_chunk_beyond_the_first_chunk() {
    // The file is within the 64 GiB ceiling and the chunk starts inside it,
    // but the second chunk is 1 GiB + 1 byte.
    let just_over = MAX_MANIFEST_CHUNK_SIZE + 1;
    let chunks = vec![
        ChunkData::with_values(vec![0], 0, 0, 0, MAX_MANIFEST_CHUNK_SIZE as u32),
        ChunkData::with_values(vec![1], 0, MAX_MANIFEST_CHUNK_SIZE, 0, just_over as u32),
    ];
    match roundtrip_manifest(2 * MAX_MANIFEST_CHUNK_SIZE + 1, chunks) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("chunk 1"), "got: {message}");
            assert!(message.contains("file.bin"), "got: {message}");
            assert!(message.contains("limit"), "got: {message}");
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn accepts_files_and_chunks_at_the_manifest_size_limits() {
    // One chunk of exactly 1 GiB in a 1 GiB file.
    let one_gib = vec![ChunkData::with_values(
        vec![0],
        0,
        0,
        0,
        MAX_MANIFEST_CHUNK_SIZE as u32,
    )];
    let parsed =
        roundtrip_manifest(MAX_MANIFEST_CHUNK_SIZE, one_gib).expect("a 1 GiB chunk is allowed");
    assert_eq!(
        MAX_MANIFEST_CHUNK_SIZE,
        parsed.files().expect("the files are present")[0].total_size
    );

    // A 64 GiB file made of 64 chunks of exactly 1 GiB each.
    let chunks: Vec<ChunkData> = (0..64u64)
        .map(|index| {
            ChunkData::with_values(
                vec![index as u8],
                0,
                index * MAX_MANIFEST_CHUNK_SIZE,
                0,
                MAX_MANIFEST_CHUNK_SIZE as u32,
            )
        })
        .collect();
    let parsed = roundtrip_manifest(MAX_MANIFEST_FILE_SIZE, chunks)
        .expect("a file at the 64 GiB ceiling is allowed");
    assert_eq!(
        64,
        parsed.files().expect("the files are present")[0]
            .chunks
            .len()
    );
}

/// Builds a legacy (v4 binary) manifest holding one file with one chunk.
fn legacy_v4_manifest(total_size: u64, chunk_uncompressed: u32) -> Vec<u8> {
    const MAGIC: u32 = 0x1634_9781;

    let mut mapping = Vec::new();
    mapping.extend_from_slice(b"legacy.bin\0");
    mapping.extend_from_slice(&total_size.to_le_bytes());
    mapping.extend_from_slice(&0u32.to_le_bytes()); // flags
    mapping.extend_from_slice(&[0u8; 20]); // content hash
    mapping.extend_from_slice(&[0u8; 20]); // file name hash
    mapping.extend_from_slice(&1u32.to_le_bytes()); // chunk count
    mapping.extend_from_slice(&[0u8; 20]); // chunk gid
    mapping.extend_from_slice(&0u32.to_le_bytes()); // checksum
    mapping.extend_from_slice(&0u64.to_le_bytes()); // offset
    mapping.extend_from_slice(&chunk_uncompressed.to_le_bytes());
    mapping.extend_from_slice(&0u32.to_le_bytes()); // compressed size

    let mut data = Vec::new();
    data.extend_from_slice(&MAGIC.to_le_bytes());
    data.extend_from_slice(&4u32.to_le_bytes()); // version
    data.extend_from_slice(&0u32.to_le_bytes()); // depot id
    data.extend_from_slice(&0u64.to_le_bytes()); // manifest gid
    data.extend_from_slice(&0u32.to_le_bytes()); // creation time
    data.extend_from_slice(&0u32.to_le_bytes()); // file names encrypted
    data.extend_from_slice(&total_size.to_le_bytes()); // total uncompressed
    data.extend_from_slice(&0u64.to_le_bytes()); // total compressed
    data.extend_from_slice(&1u32.to_le_bytes()); // chunk count
    data.extend_from_slice(&1u32.to_le_bytes()); // file entry count
    data.extend_from_slice(&(mapping.len() as u32).to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // encrypted crc
    data.extend_from_slice(&0u32.to_le_bytes()); // decrypted crc
    data.extend_from_slice(&0u32.to_le_bytes()); // flags
    data.extend_from_slice(&mapping);
    data.extend_from_slice(&MAGIC.to_le_bytes()); // end-of-message marker
    data
}

#[test]
fn legacy_v4_manifest_accepts_a_small_file() {
    let data = legacy_v4_manifest(16, 16);
    let manifest = DepotManifest::deserialize(&data).expect("a small v4 manifest is valid");
    let files = manifest.files().expect("the files are present");
    assert_eq!(1, files.len());
    assert_eq!("legacy.bin", files[0].file_name);
    assert_eq!(16, files[0].total_size);
    assert_eq!(1, files[0].chunks.len());
}

#[test]
fn legacy_v4_manifest_rejects_a_file_above_the_size_ceiling() {
    let data = legacy_v4_manifest(MAX_MANIFEST_FILE_SIZE + 1, 1);
    match DepotManifest::deserialize(&data) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("legacy.bin"), "got: {message}");
            assert!(message.contains("more than the limit"), "got: {message}");
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}

#[test]
fn legacy_v4_manifest_rejects_a_chunk_above_the_chunk_ceiling() {
    let data = legacy_v4_manifest(u64::from(u32::MAX), u32::MAX);
    match DepotManifest::deserialize(&data) {
        Err(SteamError::Malformed(message)) => {
            assert!(message.contains("chunk 0"), "got: {message}");
            assert!(message.contains("legacy.bin"), "got: {message}");
            assert!(message.contains("limit"), "got: {message}");
        }
        other => panic!("expected a malformed error, got: {other:?}"),
    }
}
