//! Depot manifests: the list of files (and their chunks) in a depot.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, MAIN_SEPARATOR};
use std::time::UNIX_EPOCH;

use aes::cipher::block_padding::Pkcs7;
use aes::cipher::BlockModeDecrypt;
use aes::cipher::KeyInit;
use aes::Aes256;
use base64::Engine;
use cbc::cipher::KeyIvInit;
use prost::Message;
use sha1::{Digest, Sha1};
use steamkit_protos::steam::content_manifest_payload::file_mapping::ChunkData as ProtoChunkData;
use steamkit_protos::steam::content_manifest_payload::FileMapping as ProtoFileMapping;
use steamkit_protos::steam::{
    ContentManifestMetadata, ContentManifestPayload, ContentManifestSignature,
};

use crate::error::SteamError;
use crate::types::manifest::{
    date_time_from_unix_time, date_time_to_unix_time, ByteReader, Steam3Manifest,
};

/// The directory separator of the current platform.
const DIRECTORY_SEPARATOR: char = MAIN_SEPARATOR;

/// The directory separator of the current platform, as a string.
const DIRECTORY_SEPARATOR_STR: &str = if MAIN_SEPARATOR == '\\' { "\\" } else { "/" };

/// The separator Valve uses in depot manifests: the opposite of the platform one.
const ALT_DIR_CHAR: char = if MAIN_SEPARATOR == '\\' { '/' } else { '\\' };

/// The separator Valve uses in depot manifests, as a string.
const ALT_DIR_CHAR_STR: &str = if MAIN_SEPARATOR == '\\' { "/" } else { "\\" };

/// The magic value that introduces a protobuf payload section.
const PROTOBUF_PAYLOAD_MAGIC: u32 = 0x71F6_17D0;
/// The magic value that introduces a protobuf metadata section.
const PROTOBUF_METADATA_MAGIC: u32 = 0x1F48_12BE;
/// The magic value that introduces a protobuf signature section.
const PROTOBUF_SIGNATURE_MAGIC: u32 = 0x1B81_B817;
/// The magic value that marks the end of the manifest.
const PROTOBUF_ENDOFMANIFEST_MAGIC: u32 = 0x32C4_15AB;

/// The maximum number of file mappings accepted in one manifest.
const MAX_MANIFEST_FILE_MAPPINGS: usize = 1_000_000;

/// The maximum number of chunks accepted across all mappings of one manifest.
const MAX_MANIFEST_CHUNKS: usize = 10_000_000;

/// The largest file a manifest may declare, in bytes (64 GiB). Real depot files
/// are far below this; the ceiling stops a hostile manifest from declaring a
/// multi-gigabyte file that an embedder then allocates from `total_size`.
const MAX_MANIFEST_FILE_SIZE: u64 = 64 * 1024 * 1024 * 1024;

/// The largest single chunk a manifest may declare, in bytes (1 GiB). Matches
/// `MAX_DECOMPRESSED_CHUNK_SIZE` in `crate::steam::cdn::depot_chunk`, the
/// per-chunk decompression ceiling; a unit test keeps the two in sync.
const MAX_MANIFEST_CHUNK_SIZE: u64 = 1024 * 1024 * 1024;

/// The maximum estimated resident size of a decoded manifest: the serialized
/// payload plus one decoded record per mapping and chunk. Keeps a hostile
/// payload of tiny entries from amplifying into GiB of memory.
const MAX_MANIFEST_DECODED_SIZE: usize = 256 * 1024 * 1024;

/// `ContentManifestPayload.mappings`, a repeated length-delimited message.
const PAYLOAD_MAPPINGS_FIELD: u64 = 1;

/// `ContentManifestPayload.FileMapping.chunks`, a repeated length-delimited message.
const MAPPING_CHUNKS_FIELD: u64 = 6;

const PROTOBUF_WIRE_VARINT: u8 = 0;
const PROTOBUF_WIRE_SIXTY_FOUR_BIT: u8 = 1;
const PROTOBUF_WIRE_LENGTH_DELIMITED: u8 = 2;
const PROTOBUF_WIRE_START_GROUP: u8 = 3;
const PROTOBUF_WIRE_END_GROUP: u8 = 4;
const PROTOBUF_WIRE_THIRTY_TWO_BIT: u8 = 5;

/// Matches prost's default recursion limit for nested groups.
const PROTOBUF_MAX_GROUP_DEPTH: usize = 100;

/// The largest valid protobuf field number: the top 3 bits of a tag hold the
/// wire type, leaving 29 bits for the field number.
const PROTOBUF_MAX_FIELD_NUMBER: u64 = (1 << 29) - 1;

/// A single chunk of a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkData {
    /// The SHA-1 chunk id.
    pub chunk_id: Option<Vec<u8>>,
    /// The expected Adler32 checksum.
    pub checksum: u32,
    /// The offset of the chunk in the file.
    pub offset: u64,
    /// The compressed length.
    pub compressed_length: u32,
    /// The uncompressed length.
    pub uncompressed_length: u32,
}

impl ChunkData {
    /// Creates an empty chunk.
    pub fn new() -> ChunkData {
        ChunkData::default()
    }

    /// Creates a chunk with the given values.
    pub fn with_values(
        id: Vec<u8>,
        checksum: u32,
        offset: u64,
        comp_length: u32,
        uncomp_length: u32,
    ) -> ChunkData {
        ChunkData {
            chunk_id: Some(id),
            checksum,
            offset,
            compressed_length: comp_length,
            uncompressed_length: uncomp_length,
        }
    }
}

/// A single file in a manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileData {
    /// The file name.
    pub file_name: String,
    /// SHA-1 hash of the file name.
    pub file_name_hash: Vec<u8>,
    /// The chunks the file is made of.
    pub chunks: Vec<ChunkData>,
    /// The `EDepotFileFlag` flags, as raw bits since a file can have several.
    pub flags: u32,
    /// The total size of the file.
    pub total_size: u64,
    /// SHA-1 hash of the file.
    pub file_hash: Vec<u8>,
    /// The symlink target, if it's a symlink.
    pub link_target: Option<String>,
}

impl FileData {
    /// Creates an empty file entry.
    pub fn new() -> FileData {
        FileData::default()
    }

    /// Creates a file entry with the given values.
    pub fn with_values(
        filename: &str,
        filename_hash: Vec<u8>,
        flags: u32,
        size: u64,
        hash: Vec<u8>,
        link_target: &str,
        encrypted: bool,
        num_chunks: usize,
    ) -> FileData {
        let file_name = if encrypted {
            filename.to_string()
        } else {
            filename.replace(ALT_DIR_CHAR_STR, DIRECTORY_SEPARATOR_STR)
        };

        FileData {
            file_name,
            file_name_hash: filename_hash,
            flags,
            total_size: size,
            file_hash: hash,
            chunks: Vec::with_capacity(num_chunks),
            link_target: Some(link_target.to_string()),
        }
    }
}

/// A Steam3 depot manifest, from the CDN or a `Steam/depotcache/` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepotManifest {
    files: Option<Vec<FileData>>,
    filenames_encrypted: bool,
    depot_id: u32,
    manifest_gid: u64,
    creation_time: std::time::SystemTime,
    total_uncompressed_size: u64,
    total_compressed_size: u64,
    encrypted_crc: u32,
}

impl Default for DepotManifest {
    fn default() -> DepotManifest {
        DepotManifest {
            files: None,
            filenames_encrypted: false,
            depot_id: 0,
            manifest_gid: 0,
            creation_time: UNIX_EPOCH,
            total_uncompressed_size: 0,
            total_compressed_size: 0,
            encrypted_crc: 0,
        }
    }
}

impl DepotManifest {
    /// Creates an empty manifest.
    pub fn new() -> DepotManifest {
        DepotManifest::default()
    }

    /// The files in this manifest.
    pub fn files(&self) -> Option<&[FileData]> {
        self.files.as_deref()
    }

    /// Sets the files in this manifest.
    pub fn set_files(&mut self, files: Option<Vec<FileData>>) {
        self.files = files;
    }

    /// Whether the file names are encrypted.
    pub fn filenames_encrypted(&self) -> bool {
        self.filenames_encrypted
    }

    /// Sets whether the file names are encrypted.
    pub fn set_filenames_encrypted(&mut self, filenames_encrypted: bool) {
        self.filenames_encrypted = filenames_encrypted;
    }

    /// The depot id.
    pub fn depot_id(&self) -> u32 {
        self.depot_id
    }

    /// Sets the depot id.
    pub fn set_depot_id(&mut self, depot_id: u32) {
        self.depot_id = depot_id;
    }

    /// The manifest id.
    pub fn manifest_gid(&self) -> u64 {
        self.manifest_gid
    }

    /// Sets the manifest id.
    pub fn set_manifest_gid(&mut self, manifest_gid: u64) {
        self.manifest_gid = manifest_gid;
    }

    /// When the manifest was created.
    pub fn creation_time(&self) -> std::time::SystemTime {
        self.creation_time
    }

    /// Sets when the manifest was created.
    pub fn set_creation_time(&mut self, creation_time: std::time::SystemTime) {
        self.creation_time = creation_time;
    }

    /// The total uncompressed size of all files.
    pub fn total_uncompressed_size(&self) -> u64 {
        self.total_uncompressed_size
    }

    /// Sets the total uncompressed size of all files.
    pub fn set_total_uncompressed_size(&mut self, total_uncompressed_size: u64) {
        self.total_uncompressed_size = total_uncompressed_size;
    }

    /// The total compressed size of all files.
    pub fn total_compressed_size(&self) -> u64 {
        self.total_compressed_size
    }

    /// Sets the total compressed size of all files.
    pub fn set_total_compressed_size(&mut self, total_compressed_size: u64) {
        self.total_compressed_size = total_compressed_size;
    }

    /// The CRC-32 of the encrypted manifest payload.
    pub fn encrypted_crc(&self) -> u32 {
        self.encrypted_crc
    }

    /// Sets the CRC-32 of the encrypted manifest payload.
    pub fn set_encrypted_crc(&mut self, encrypted_crc: u32) {
        self.encrypted_crc = encrypted_crc;
    }

    /// Parses a manifest from bytes.
    pub fn deserialize(data: &[u8]) -> Result<DepotManifest, SteamError> {
        let mut reader = ByteReader::new(data);
        DepotManifest::internal_deserialize(&mut reader)
    }

    /// Parses a manifest from a stream.
    pub fn deserialize_from_stream(stream: &mut dyn Read) -> Result<DepotManifest, SteamError> {
        let mut data = Vec::new();
        stream.read_to_end(&mut data)?;
        DepotManifest::deserialize(&data)
    }

    /// Loads a binary manifest from a file.
    pub async fn load_from_file(
        filename: impl AsRef<Path>,
    ) -> Result<Option<DepotManifest>, SteamError> {
        match tokio::fs::read(filename).await {
            Ok(data) => Ok(Some(DepotManifest::deserialize(&data)?)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Serializes the manifest to a file.
    pub async fn save_to_file(&self, filename: impl AsRef<Path>) -> Result<(), SteamError> {
        let mut buffer = Vec::new();
        self.serialize(&mut buffer)?;
        tokio::fs::write(filename, buffer).await?;
        Ok(())
    }

    /// Serializes the manifest into `output`.
    pub fn serialize(&self, output: &mut dyn Write) -> Result<(), SteamError> {
        let mut payload = ContentManifestPayload::default();
        let mut unique_chunks: HashSet<Vec<u8>> = HashSet::new();

        for file in self.files.iter().flatten() {
            let mut protofile = ProtoFileMapping::default();
            protofile.size = Some(file.total_size);
            protofile.flags = Some(file.flags);

            if self.filenames_encrypted {
                // Assume the name is unmodified.
                protofile.filename = Some(file.file_name.clone());
                protofile.sha_filename = Some(file.file_name_hash.clone());
            } else {
                let filename = file.file_name.replace('/', "\\");
                protofile.filename = Some(filename.clone());
                protofile.sha_filename = Some(
                    Sha1::digest(filename.to_lowercase().as_bytes())
                        .as_slice()
                        .to_vec(),
                );
            }

            protofile.sha_content = Some(file.file_hash.clone());

            if let Some(link_target) = file.link_target.as_ref() {
                if !link_target.trim().is_empty() {
                    protofile.linktarget = Some(link_target.clone());
                }
            }

            for chunk in &file.chunks {
                let mut protochunk = ProtoChunkData::default();
                protochunk.sha = chunk.chunk_id.clone();
                protochunk.crc = Some(chunk.checksum);
                protochunk.offset = Some(chunk.offset);
                protochunk.cb_original = Some(chunk.uncompressed_length);
                protochunk.cb_compressed = Some(chunk.compressed_length);

                protofile.chunks.push(protochunk);

                if let Some(chunk_id) = chunk.chunk_id.as_ref() {
                    unique_chunks.insert(chunk_id.clone());
                }
            }

            payload.mappings.push(protofile);
        }

        let mut metadata = ContentManifestMetadata::default();
        metadata.depot_id = Some(self.depot_id);
        metadata.gid_manifest = Some(self.manifest_gid);
        metadata.creation_time = Some(date_time_to_unix_time(self.creation_time) as u32);
        metadata.filenames_encrypted = Some(self.filenames_encrypted);
        metadata.cb_disk_original = Some(self.total_uncompressed_size);
        metadata.cb_disk_compressed = Some(self.total_compressed_size);
        metadata.unique_chunks = Some(unique_chunks.len() as u32);

        let payload_bytes = payload.encode_to_vec();

        // The payload CRC covers the length-prefixed payload.
        let mut crc_data = Vec::with_capacity(4 + payload_bytes.len());
        crc_data.extend_from_slice(&(payload_bytes.len() as i32).to_le_bytes());
        crc_data.extend_from_slice(&payload_bytes);
        let crc32 = crc32fast::hash(&crc_data);

        if self.filenames_encrypted {
            metadata.crc_encrypted = Some(crc32);
            metadata.crc_clear = Some(0);
        } else {
            metadata.crc_encrypted = Some(self.encrypted_crc);
            metadata.crc_clear = Some(crc32);
        }

        let metadata_bytes = metadata.encode_to_vec();

        // Protobuf payload
        output.write_all(&PROTOBUF_PAYLOAD_MAGIC.to_le_bytes())?;
        output.write_all(&(payload_bytes.len() as i32).to_le_bytes())?;
        output.write_all(&payload_bytes)?;

        // Protobuf metadata
        output.write_all(&PROTOBUF_METADATA_MAGIC.to_le_bytes())?;
        output.write_all(&(metadata_bytes.len() as i32).to_le_bytes())?;
        output.write_all(&metadata_bytes)?;

        // Empty signature section
        output.write_all(&PROTOBUF_SIGNATURE_MAGIC.to_le_bytes())?;
        output.write_all(&0i32.to_le_bytes())?;

        // End marker
        output.write_all(&PROTOBUF_ENDOFMANIFEST_MAGIC.to_le_bytes())?;

        Ok(())
    }

    /// Tries to decrypt the file names with the given key. Returns `false` if
    /// that fails.
    pub fn decrypt_filenames(&mut self, encryption_key: &[u8]) -> bool {
        if !self.filenames_encrypted {
            return true;
        }

        if encryption_key.len() != 32 {
            tracing::error!("Decrypt filenames used with non 32 byte key!");
            return false;
        }

        {
            let Some(files) = self.files.as_mut() else {
                tracing::error!("Files was null when attempting to decrypt filenames.");
                return false;
            };

            for file in files.iter_mut() {
                let Some(name) = decrypt_name(&file.file_name, encryption_key) else {
                    tracing::error!("Failed to decrypt the filename.");
                    return false;
                };

                file.file_name = name;

                if let Some(link_target) = file.link_target.as_ref() {
                    if !link_target.is_empty() {
                        let Some(link_name) = decrypt_name(link_target, encryption_key) else {
                            tracing::error!("Failed to decrypt the filename.");
                            return false;
                        };

                        file.link_target = Some(link_name);
                    }
                }
            }

            // Sort the files alphabetically, like Steam does.
            files.sort_by(|left, right| cmp_ordinal_ignore_case(&left.file_name, &right.file_name));
        }

        self.filenames_encrypted = false;
        true
    }

    /// Parses a manifest in either format.
    fn internal_deserialize(reader: &mut ByteReader<'_>) -> Result<DepotManifest, SteamError> {
        let mut payload: Option<ContentManifestPayload> = None;
        let mut metadata: Option<ContentManifestMetadata> = None;
        let mut signature: Option<ContentManifestSignature> = None;
        let mut payload_crc: Option<u32> = None;

        loop {
            let magic = reader.read_u32()?;

            if magic == PROTOBUF_ENDOFMANIFEST_MAGIC {
                break;
            }

            match magic {
                Steam3Manifest::MAGIC => {
                    let mut binary_manifest = Steam3Manifest::default();
                    binary_manifest.deserialize(reader)?;

                    let mut manifest = DepotManifest::new();
                    manifest.parse_binary_manifest(&binary_manifest)?;

                    let marker = reader.read_u32()?;
                    if marker != magic {
                        return Err(SteamError::Malformed(
                            "Unable to find end of message marker for depot manifest".to_string(),
                        ));
                    }

                    // Return early on purpose: a v4 manifest has no separate
                    // sections, and `parse_binary_manifest` handles it.
                    return Ok(manifest);
                }
                PROTOBUF_PAYLOAD_MAGIC => {
                    let length = reader.read_u32()? as usize;
                    let bytes = reader.read_bytes(length);

                    // Reject amplifying entry counts before prost materializes them.
                    validate_protobuf_manifest_payload(&bytes)?;

                    // Same layout `serialize` hashes: the length prefix and the payload.
                    let mut crc_data = Vec::with_capacity(4 + bytes.len());
                    crc_data.extend_from_slice(&(length as u32).to_le_bytes());
                    crc_data.extend_from_slice(&bytes);
                    payload_crc = Some(crc32fast::hash(&crc_data));

                    payload = Some(ContentManifestPayload::decode(bytes.as_slice())?);
                }
                PROTOBUF_METADATA_MAGIC => {
                    let length = reader.read_u32()? as usize;
                    let bytes = reader.read_bytes(length);
                    metadata = Some(ContentManifestMetadata::decode(bytes.as_slice())?);
                }
                PROTOBUF_SIGNATURE_MAGIC => {
                    let length = reader.read_u32()? as usize;
                    let bytes = reader.read_bytes(length);
                    signature = Some(ContentManifestSignature::decode(bytes.as_slice())?);
                }
                other => {
                    return Err(SteamError::Malformed(format!(
                        "Unrecognized magic value {other:X} in depot manifest."
                    )))
                }
            }
        }

        match (payload, metadata, signature) {
            (Some(payload), Some(metadata), Some(_)) => {
                verify_payload_crc(&metadata, payload_crc)?;

                let mut manifest = DepotManifest::new();
                manifest.parse_protobuf_manifest_metadata(&metadata);
                manifest.parse_protobuf_manifest_payload(&payload)?;
                Ok(manifest)
            }
            _ => Err(SteamError::Malformed(
                "Missing ContentManifest sections required for parsing depot manifest".to_string(),
            )),
        }
    }

    /// Fills this in from a v4 (binary) manifest.
    fn parse_binary_manifest(&mut self, manifest: &Steam3Manifest) -> Result<(), SteamError> {
        let filenames_encrypted = manifest.are_file_names_encrypted;
        let total_chunks = manifest
            .mapping
            .iter()
            .try_fold(0usize, |total, mapping| {
                total.checked_add(mapping.chunks.len())
            })
            .ok_or_else(|| {
                SteamError::Malformed("Depot manifest chunk count overflows.".to_string())
            })?;
        check_manifest_budget(
            manifest.mapping.len(),
            total_chunks,
            manifest.file_mapping_size as usize,
        )?;

        let mut files = Vec::with_capacity(manifest.mapping.len());

        for file_mapping in &manifest.mapping {
            let mut file_data = FileData::with_values(
                file_mapping.file_name.as_deref().unwrap_or(""),
                file_mapping.hash_file_name.clone().unwrap_or_default(),
                file_mapping.flags,
                file_mapping.total_size,
                file_mapping.hash_content.clone().unwrap_or_default(),
                "",
                filenames_encrypted,
                file_mapping.chunks.len(),
            );

            for chunk in &file_mapping.chunks {
                file_data.chunks.push(ChunkData::with_values(
                    chunk.chunk_gid.clone().unwrap_or_default(),
                    chunk.checksum,
                    chunk.offset,
                    chunk.compressed_size,
                    chunk.decompressed_size,
                ));
            }

            validate_chunk_layout(
                &file_data.file_name,
                file_data.total_size,
                &file_data.chunks,
            )?;

            files.push(file_data);
        }

        self.files = Some(files);
        self.filenames_encrypted = filenames_encrypted;
        self.depot_id = manifest.depot_id;
        self.manifest_gid = manifest.manifest_gid;
        self.creation_time = manifest.creation_time;
        self.total_uncompressed_size = manifest.total_uncompressed_size;
        self.total_compressed_size = manifest.total_compressed_size;
        self.encrypted_crc = manifest.encrypted_crc;

        Ok(())
    }

    /// Fills this in from a protobuf manifest payload.
    fn parse_protobuf_manifest_payload(
        &mut self,
        payload: &ContentManifestPayload,
    ) -> Result<(), SteamError> {
        // The serialized payload is checked before decoding; keep the count
        // check here as defense in depth for an already-built payload.
        let total_chunks = payload
            .mappings
            .iter()
            .try_fold(0usize, |total, mapping| {
                total.checked_add(mapping.chunks.len())
            })
            .ok_or_else(|| {
                SteamError::Malformed("Depot manifest chunk count overflows.".to_string())
            })?;
        check_manifest_budget(payload.mappings.len(), total_chunks, 0)?;

        let mut files = Vec::with_capacity(payload.mappings.len());

        for file_mapping in &payload.mappings {
            let mut file_data = FileData::with_values(
                file_mapping.filename.as_deref().unwrap_or(""),
                file_mapping.sha_filename.clone().unwrap_or_default(),
                file_mapping.flags.unwrap_or(0),
                file_mapping.size.unwrap_or(0),
                file_mapping.sha_content.clone().unwrap_or_default(),
                file_mapping.linktarget.as_deref().unwrap_or(""),
                self.filenames_encrypted,
                file_mapping.chunks.len(),
            );

            for chunk in &file_mapping.chunks {
                file_data.chunks.push(ChunkData::with_values(
                    chunk.sha.clone().unwrap_or_default(),
                    chunk.crc.unwrap_or(0),
                    chunk.offset.unwrap_or(0),
                    chunk.cb_compressed.unwrap_or(0),
                    chunk.cb_original.unwrap_or(0),
                ));
            }

            validate_chunk_layout(
                &file_data.file_name,
                file_data.total_size,
                &file_data.chunks,
            )?;

            files.push(file_data);
        }

        self.files = Some(files);

        Ok(())
    }

    /// Fills this in from protobuf manifest metadata.
    fn parse_protobuf_manifest_metadata(&mut self, metadata: &ContentManifestMetadata) {
        self.filenames_encrypted = metadata.filenames_encrypted.unwrap_or(false);
        self.depot_id = metadata.depot_id.unwrap_or(0);
        self.manifest_gid = metadata.gid_manifest.unwrap_or(0);
        self.creation_time = date_time_from_unix_time(metadata.creation_time.unwrap_or(0) as u64);
        self.total_uncompressed_size = metadata.cb_disk_original.unwrap_or(0);
        self.total_compressed_size = metadata.cb_disk_compressed.unwrap_or(0);
        self.encrypted_crc = metadata.crc_encrypted.unwrap_or(0);
    }
}

/// Checks the payload CRC against the metadata when the metadata carries one.
/// A zero field means the manifest doesn't carry that CRC.
fn verify_payload_crc(
    metadata: &ContentManifestMetadata,
    payload_crc: Option<u32>,
) -> Result<(), SteamError> {
    let Some(computed) = payload_crc else {
        return Ok(());
    };

    let expected = if metadata.filenames_encrypted.unwrap_or(false) {
        metadata.crc_encrypted.unwrap_or(0)
    } else {
        metadata.crc_clear.unwrap_or(0)
    };

    if expected != 0 && expected != computed {
        return Err(SteamError::Malformed(format!(
            "Depot manifest payload CRC mismatch: the metadata says {expected:X}, the payload is {computed:X}."
        )));
    }

    Ok(())
}

/// Builds a malformed-payload error.
fn malformed_payload(message: impl Into<String>) -> SteamError {
    SteamError::Malformed(format!(
        "Invalid depot manifest payload: {}",
        message.into()
    ))
}

/// Rejects mapping and chunk counts, or an estimated decoded size, that are
/// implausible against the manifest budget.
fn check_manifest_budget(
    mappings: usize,
    chunks: usize,
    serialized_bytes: usize,
) -> Result<(), SteamError> {
    if mappings > MAX_MANIFEST_FILE_MAPPINGS {
        return Err(SteamError::Malformed(format!(
            "Depot manifest declares {mappings} file mappings, more than the limit of {MAX_MANIFEST_FILE_MAPPINGS}."
        )));
    }

    if chunks > MAX_MANIFEST_CHUNKS {
        return Err(SteamError::Malformed(format!(
            "Depot manifest declares {chunks} chunks, more than the limit of {MAX_MANIFEST_CHUNKS}."
        )));
    }

    // Count the larger of the wire record and the decoded record for each
    // entry, plus the serialized payload that stays alive while decoding.
    let mapping_size = std::mem::size_of::<FileData>().max(std::mem::size_of::<ProtoFileMapping>());
    let chunk_size = std::mem::size_of::<ChunkData>().max(std::mem::size_of::<ProtoChunkData>());
    let estimated = mappings
        .checked_mul(mapping_size)
        .and_then(|bytes| {
            chunks
                .checked_mul(chunk_size)
                .and_then(|chunk_bytes| bytes.checked_add(chunk_bytes))
        })
        .and_then(|bytes| bytes.checked_add(serialized_bytes))
        .ok_or_else(|| {
            SteamError::Malformed("Depot manifest decoded size is too large.".to_string())
        })?;

    if estimated > MAX_MANIFEST_DECODED_SIZE {
        return Err(SteamError::Malformed(format!(
            "Depot manifest decoded size (~{estimated} bytes for {mappings} file mappings and {chunks} chunks) exceeds the limit of {MAX_MANIFEST_DECODED_SIZE} bytes."
        )));
    }

    Ok(())
}

/// Counts the mappings and chunks of a serialized `ContentManifestPayload`
/// without decoding it, rejecting a payload that exceeds the manifest budget
/// before prost can materialize its repeated fields.
fn validate_protobuf_manifest_payload(bytes: &[u8]) -> Result<(), SteamError> {
    let mut mappings = 0usize;
    let mut chunks = 0usize;
    let mut position = 0usize;

    while position < bytes.len() {
        let key = read_protobuf_varint(bytes, &mut position)?;
        let field = key >> 3;
        let wire_type = (key & 0x07) as u8;

        validate_protobuf_field_number(field)?;

        if field == PAYLOAD_MAPPINGS_FIELD && wire_type == PROTOBUF_WIRE_LENGTH_DELIMITED {
            let mapping = read_protobuf_length_delimited(bytes, &mut position)?;
            mappings += 1;
            check_manifest_budget(mappings, chunks, bytes.len())?;
            scan_mapping_chunks(mapping, mappings, &mut chunks, bytes.len())?;
        } else {
            skip_protobuf_field(bytes, &mut position, field, wire_type, 0)?;
        }
    }

    Ok(())
}

/// Counts the chunks inside one serialized `FileMapping`, enforcing the
/// manifest budget as each chunk is seen.
fn scan_mapping_chunks(
    mapping: &[u8],
    mappings: usize,
    chunks: &mut usize,
    serialized_bytes: usize,
) -> Result<(), SteamError> {
    let mut position = 0usize;

    while position < mapping.len() {
        let key = read_protobuf_varint(mapping, &mut position)?;
        let field = key >> 3;
        let wire_type = (key & 0x07) as u8;

        validate_protobuf_field_number(field)?;

        if field == MAPPING_CHUNKS_FIELD && wire_type == PROTOBUF_WIRE_LENGTH_DELIMITED {
            read_protobuf_length_delimited(mapping, &mut position)?;
            *chunks = chunks
                .checked_add(1)
                .ok_or_else(|| malformed_payload("chunk count overflows"))?;
            check_manifest_budget(mappings, *chunks, serialized_bytes)?;
        } else {
            skip_protobuf_field(mapping, &mut position, field, wire_type, 0)?;
        }
    }

    Ok(())
}

/// Reads a base-128 varint, rejecting truncated or overlong encodings.
fn read_protobuf_varint(data: &[u8], position: &mut usize) -> Result<u64, SteamError> {
    let mut value = 0u64;

    for shift in (0..64).step_by(7) {
        let byte = *data
            .get(*position)
            .ok_or_else(|| malformed_payload("truncated varint"))?;
        *position += 1;

        if shift == 63 && byte > 1 {
            return Err(malformed_payload("varint overflows 64 bits"));
        }

        value |= u64::from(byte & 0x7F) << shift;

        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }

    Err(malformed_payload("varint is too long"))
}

/// Reads a length-delimited field and returns its contents.
fn read_protobuf_length_delimited<'a>(
    data: &'a [u8],
    position: &mut usize,
) -> Result<&'a [u8], SteamError> {
    let length = read_protobuf_varint(data, position)?;
    let length =
        usize::try_from(length).map_err(|_| malformed_payload("length does not fit in memory"))?;
    let end = (*position)
        .checked_add(length)
        .ok_or_else(|| malformed_payload("length overflows"))?;
    let slice = data
        .get(*position..end)
        .ok_or_else(|| malformed_payload("length-delimited field is truncated"))?;
    *position = end;
    Ok(slice)
}

/// Rejects field numbers outside protobuf's valid range.
fn validate_protobuf_field_number(field: u64) -> Result<(), SteamError> {
    if field == 0 || field > PROTOBUF_MAX_FIELD_NUMBER {
        return Err(malformed_payload(format!(
            "invalid field number {field} (must be between 1 and {PROTOBUF_MAX_FIELD_NUMBER})"
        )));
    }

    Ok(())
}

/// Skips one protobuf field without interpreting it. `field` is the tag's
/// field number, used to match an END_GROUP tag to its START_GROUP.
fn skip_protobuf_field(
    data: &[u8],
    position: &mut usize,
    field: u64,
    wire_type: u8,
    depth: usize,
) -> Result<(), SteamError> {
    match wire_type {
        PROTOBUF_WIRE_VARINT => {
            read_protobuf_varint(data, position)?;
            Ok(())
        }
        PROTOBUF_WIRE_SIXTY_FOUR_BIT => skip_protobuf_bytes(data, position, 8),
        PROTOBUF_WIRE_LENGTH_DELIMITED => {
            read_protobuf_length_delimited(data, position)?;
            Ok(())
        }
        PROTOBUF_WIRE_START_GROUP => {
            if depth >= PROTOBUF_MAX_GROUP_DEPTH {
                return Err(malformed_payload("groups are nested too deeply"));
            }

            loop {
                let key = read_protobuf_varint(data, position)?;
                let inner_field = key >> 3;
                let inner_wire_type = (key & 0x07) as u8;

                validate_protobuf_field_number(inner_field)?;

                if inner_wire_type == PROTOBUF_WIRE_END_GROUP {
                    if inner_field != field {
                        return Err(malformed_payload(format!(
                            "end-group tag for field {inner_field} does not match the group for field {field}"
                        )));
                    }
                    return Ok(());
                }

                skip_protobuf_field(data, position, inner_field, inner_wire_type, depth + 1)?;
            }
        }
        PROTOBUF_WIRE_END_GROUP => Err(malformed_payload(
            "unexpected end-group tag without an open group",
        )),
        PROTOBUF_WIRE_THIRTY_TWO_BIT => skip_protobuf_bytes(data, position, 4),
        _ => Err(malformed_payload("invalid wire type")),
    }
}

/// Advances `position` by `count` bytes, rejecting a truncated field.
fn skip_protobuf_bytes(data: &[u8], position: &mut usize, count: usize) -> Result<(), SteamError> {
    let end = (*position)
        .checked_add(count)
        .ok_or_else(|| malformed_payload("field overflows"))?;

    if end > data.len() {
        return Err(malformed_payload("field is truncated"));
    }

    *position = end;
    Ok(())
}

/// Rejects a file whose chunks don't exactly cover it: every chunk must lie
/// inside the file, chunks must be in ascending non-overlapping order and
/// their lengths must add up to the file size. Also rejects a file larger than
/// `MAX_MANIFEST_FILE_SIZE` and any chunk larger than `MAX_MANIFEST_CHUNK_SIZE`,
/// so a decoded manifest can never declare a size an embedder would be tempted
/// to allocate before `DepotChunk::process` checks it.
fn validate_chunk_layout(
    file_name: &str,
    total_size: u64,
    chunks: &[ChunkData],
) -> Result<(), SteamError> {
    if total_size > MAX_MANIFEST_FILE_SIZE {
        return Err(SteamError::Malformed(format!(
            "Depot manifest file {file_name:?} declares {total_size} bytes, more than the limit of {MAX_MANIFEST_FILE_SIZE} bytes."
        )));
    }

    let mut next_offset = 0u64;
    let mut chunks_total = 0u64;

    for (index, chunk) in chunks.iter().enumerate() {
        if u64::from(chunk.uncompressed_length) > MAX_MANIFEST_CHUNK_SIZE {
            return Err(SteamError::Malformed(format!(
                "Depot manifest chunk {index} of file {file_name:?} is {} bytes, more than the limit of {MAX_MANIFEST_CHUNK_SIZE} bytes.",
                chunk.uncompressed_length
            )));
        }

        if chunk.offset < next_offset {
            return Err(SteamError::Malformed(format!(
                "Depot manifest chunk {index} of file {file_name:?} overlaps the previous chunk."
            )));
        }

        let end = chunk
            .offset
            .checked_add(u64::from(chunk.uncompressed_length))
            .ok_or_else(|| {
                SteamError::Malformed(format!(
                    "Depot manifest chunk {index} of file {file_name:?} has an overflowing range."
                ))
            })?;

        if end > total_size {
            return Err(SteamError::Malformed(format!(
                "Depot manifest chunk {index} of file {file_name:?} ends at {end}, past the file size {total_size}."
            )));
        }

        next_offset = end;
        chunks_total = chunks_total.saturating_add(u64::from(chunk.uncompressed_length));
    }

    if chunks_total != total_size {
        return Err(SteamError::Malformed(format!(
            "Depot manifest chunks of file {file_name:?} add up to {chunks_total} bytes, but the file is {total_size} bytes."
        )));
    }

    Ok(())
}

/// Decrypts a single base64-encoded, encrypted file name.
fn decrypt_name(name: &str, encryption_key: &[u8]) -> Option<String> {
    use base64::prelude::BASE64_STANDARD;

    // The encrypted names have a trailing newline, which strict base64 decoding
    // rejects, so drop whitespace first.
    let encoded: String = name.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = BASE64_STANDARD.decode(encoded.as_bytes()).ok()?;

    // The first block is the encrypted IV, the rest is the encrypted name.
    if decoded.len() < 16 {
        return None;
    }

    let cipher = Aes256::new_from_slice(encryption_key).ok()?;

    let mut iv = aes::cipher::Block::<Aes256>::default();
    iv.copy_from_slice(&decoded[..16]);
    <Aes256 as aes::cipher::BlockCipherDecrypt>::decrypt_block(&cipher, &mut iv);

    let decryptor = cbc::Decryptor::<Aes256>::new_from_slices(encryption_key, &iv).ok()?;

    let mut buffer = decoded[16..].to_vec();
    let plaintext_len = decryptor.decrypt_padded::<Pkcs7>(&mut buffer).ok()?.len();

    // Trim the trailing null byte of the plaintext.
    let mut filename_length = plaintext_len;
    if filename_length > 0 && buffer[filename_length - 1] == 0 {
        filename_length -= 1;
    }

    // ASCII is a subset of UTF-8, so replacing the raw bytes is safe.
    for byte in buffer.iter_mut() {
        if *byte == ALT_DIR_CHAR as u8 {
            *byte = DIRECTORY_SEPARATOR as u8;
        }
    }

    Some(String::from_utf8_lossy(&buffer[..filename_length]).into_owned())
}

/// Ordinal, case-insensitive string comparison.
fn cmp_ordinal_ignore_case(left: &str, right: &str) -> Ordering {
    let mut left_chars = left
        .chars()
        .map(|ch| ch.to_uppercase().next().unwrap_or(ch));
    let mut right_chars = right
        .chars()
        .map(|ch| ch.to_uppercase().next().unwrap_or(ch));

    loop {
        match (left_chars.next(), right_chars.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(left_char), Some(right_char)) => match left_char.cmp(&right_char) {
                Ordering::Equal => continue,
                other => return other,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let mut byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    #[test]
    fn manifest_budget_rejects_oversized_counts() {
        assert!(check_manifest_budget(MAX_MANIFEST_FILE_MAPPINGS + 1, 0, 0).is_err());
        assert!(check_manifest_budget(0, MAX_MANIFEST_CHUNKS + 1, 0).is_err());
        // The decoded-size budget is tighter than the raw chunk cap.
        assert!(check_manifest_budget(0, MAX_MANIFEST_CHUNKS, 0).is_err());
        assert!(check_manifest_budget(MAX_MANIFEST_FILE_MAPPINGS, 0, 0).is_ok());
        assert!(check_manifest_budget(10, 10, 1024).is_ok());
    }

    #[test]
    fn validates_a_small_payload() {
        // One mapping holding one empty chunk.
        let payload = [0x0A, 0x02, 0x32, 0x00];
        validate_protobuf_manifest_payload(&payload).expect("the payload is within limits");
    }

    #[test]
    fn rejects_a_truncated_payload() {
        let payload = [0x0A, 0x05, 0x32];
        assert!(matches!(
            validate_protobuf_manifest_payload(&payload),
            Err(SteamError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_too_many_mappings_before_decoding() {
        let mut payload = Vec::with_capacity((MAX_MANIFEST_FILE_MAPPINGS + 1) * 2);
        for _ in 0..=MAX_MANIFEST_FILE_MAPPINGS {
            // Field 1 (mappings), length-delimited, empty FileMapping.
            payload.extend_from_slice(&[0x0A, 0x00]);
        }

        match validate_protobuf_manifest_payload(&payload) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("file mappings"), "got: {message}")
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_an_amplifying_chunk_count_before_decoding() {
        // Each empty chunk is 2 wire bytes but a decoded record is much larger,
        // so five million of them exceed the decoded-size budget.
        const CHUNKS: usize = 5_000_000;
        let mapping_len = CHUNKS * 2;
        let mut payload = Vec::with_capacity(mapping_len + 10);
        payload.push(0x0A);
        encode_varint(mapping_len as u64, &mut payload);
        let mapping_start = payload.len();
        payload.resize(mapping_start + mapping_len, 0);
        for pair in payload[mapping_start..].chunks_exact_mut(2) {
            pair[0] = 0x32; // Field 6 (chunks), length-delimited.
            pair[1] = 0x00; // Empty ChunkData.
        }

        match validate_protobuf_manifest_payload(&payload) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("decoded size"), "got: {message}")
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    fn encode_tag(field: u64, wire_type: u64, out: &mut Vec<u8>) {
        encode_varint((field << 3) | wire_type, out);
    }

    #[test]
    fn accepts_groups_with_matching_end_tags() {
        let mut payload = Vec::new();
        encode_tag(2, 3, &mut payload); // START_GROUP field 2
        encode_tag(1, 0, &mut payload); // varint field 1
        payload.push(0x01);
        encode_tag(5, 3, &mut payload); // START_GROUP field 5
        encode_tag(5, 4, &mut payload); // END_GROUP field 5
        encode_tag(2, 4, &mut payload); // END_GROUP field 2

        validate_protobuf_manifest_payload(&payload).expect("matched groups are skipped");
    }

    #[test]
    fn rejects_a_mismatched_end_group_field_number() {
        let mut payload = Vec::new();
        encode_tag(2, 3, &mut payload); // START_GROUP field 2
        encode_tag(3, 4, &mut payload); // END_GROUP field 3

        match validate_protobuf_manifest_payload(&payload) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("end-group"), "got: {message}")
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_a_stray_end_group_tag() {
        let mut payload = Vec::new();
        encode_tag(1, 4, &mut payload); // END_GROUP field 1 at top level

        match validate_protobuf_manifest_payload(&payload) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("end-group"), "got: {message}")
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    #[test]
    fn rejects_a_group_without_an_end_tag() {
        let mut payload = Vec::new();
        encode_tag(2, 3, &mut payload); // START_GROUP field 2
        encode_tag(1, 0, &mut payload); // varint field 1
        payload.push(0x01);

        assert!(matches!(
            validate_protobuf_manifest_payload(&payload),
            Err(SteamError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_out_of_range_field_numbers() {
        // Field number 0.
        let mut zero = Vec::new();
        encode_tag(0, 0, &mut zero);
        zero.push(0x00);
        assert!(matches!(
            validate_protobuf_manifest_payload(&zero),
            Err(SteamError::Malformed(_))
        ));

        // One past the maximum field number (1 << 29).
        let mut too_large = Vec::new();
        encode_tag(1 << 29, 0, &mut too_large);
        too_large.push(0x00);
        assert!(matches!(
            validate_protobuf_manifest_payload(&too_large),
            Err(SteamError::Malformed(_))
        ));

        // One past the maximum field number inside a mapping submessage.
        let mut inner = Vec::new();
        encode_tag(1 << 29, 0, &mut inner);
        inner.push(0x00);
        let mut payload = Vec::new();
        encode_tag(1, 2, &mut payload); // mappings field 1, length-delimited
        encode_varint(inner.len() as u64, &mut payload);
        payload.extend_from_slice(&inner);
        assert!(matches!(
            validate_protobuf_manifest_payload(&payload),
            Err(SteamError::Malformed(_))
        ));

        // The maximum field number itself is valid.
        let mut boundary = Vec::new();
        encode_tag(PROTOBUF_MAX_FIELD_NUMBER, 0, &mut boundary);
        boundary.push(0x00);
        validate_protobuf_manifest_payload(&boundary).expect("the maximum field number is valid");
    }

    #[test]
    fn manifest_chunk_size_matches_the_decompression_ceiling() {
        assert_eq!(
            MAX_MANIFEST_CHUNK_SIZE,
            crate::steam::cdn::depot_chunk::MAX_DECOMPRESSED_CHUNK_SIZE as u64
        );
    }

    #[test]
    fn validate_chunk_layout_rejects_a_file_above_the_size_limit() {
        // One byte over the 64 GiB file ceiling is rejected before the chunk
        // layout is checked, even when the chunks would add up to it.
        let oversized = MAX_MANIFEST_FILE_SIZE + 1;
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, 0, 1);
        match validate_chunk_layout("huge.bin", oversized, &[chunk.clone()]) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("huge.bin"), "got: {message}");
                assert!(message.contains("more than the limit"), "got: {message}");
                assert!(message.contains(&oversized.to_string()), "got: {message}");
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }

        // The same total is rejected even with no chunks at all.
        match validate_chunk_layout("empty.bin", oversized, &[]) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("empty.bin"), "got: {message}");
                assert!(message.contains("more than the limit"), "got: {message}");
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    #[test]
    fn validate_chunk_layout_rejects_a_chunk_above_the_size_limit() {
        // One chunk of 1 GiB + 1 in a matching file: only the per-chunk
        // ceiling can reject it.
        let just_over = MAX_MANIFEST_CHUNK_SIZE + 1;
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, 0, just_over as u32);
        match validate_chunk_layout("big-chunk.bin", just_over, &[chunk]) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("chunk 0"), "got: {message}");
                assert!(message.contains("big-chunk.bin"), "got: {message}");
                assert!(message.contains(&just_over.to_string()), "got: {message}");
                assert!(message.contains("limit"), "got: {message}");
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }

        // The shape reported for the samples: a 0xFFFF_FFFF file filled by one
        // 0xFFFF_FFFF chunk is under the file ceiling but over the chunk one.
        let max_u32 = u64::from(u32::MAX);
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, 0, u32::MAX);
        match validate_chunk_layout("four-gib.bin", max_u32, &[chunk]) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("chunk 0"), "got: {message}");
                assert!(message.contains("limit"), "got: {message}");
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    #[test]
    fn validate_chunk_layout_allows_the_exact_size_limits() {
        let one_gib = MAX_MANIFEST_CHUNK_SIZE;

        // One chunk of exactly 1 GiB in a 1 GiB file.
        let chunk = ChunkData::with_values(Vec::new(), 0, 0, 0, one_gib as u32);
        validate_chunk_layout("one-gib.bin", one_gib, &[chunk])
            .expect("a 1 GiB chunk is within the chunk ceiling");

        // An empty file is valid.
        validate_chunk_layout("empty.bin", 0, &[]).expect("an empty file is valid");

        // A file of exactly 64 GiB made of 64 chunks of exactly 1 GiB each.
        let chunks: Vec<ChunkData> = (0..64u64)
            .map(|index| ChunkData::with_values(Vec::new(), 0, index * one_gib, 0, one_gib as u32))
            .collect();
        validate_chunk_layout("sixty-four-gib.bin", MAX_MANIFEST_FILE_SIZE, &chunks)
            .expect("a file at the 64 GiB ceiling is within the file ceiling");

        // One byte more in the file is rejected.
        assert!(matches!(
            validate_chunk_layout("too-big.bin", MAX_MANIFEST_FILE_SIZE + 1, &chunks),
            Err(SteamError::Malformed(_))
        ));
    }
}
