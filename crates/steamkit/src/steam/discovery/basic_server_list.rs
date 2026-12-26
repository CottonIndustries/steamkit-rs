//! The server list as stored by `FileStorageServerListProvider` and
//! `IsolatedStorageServerListProvider`.
//!
//! It is the repeated field 1 of the protobuf message, written as a bare
//! sequence of length-prefixed entries:
//!
//! ```text
//! file  := entry*
//! entry := 0x0A varint(len) payload
//! ```
//!
//! This is the same byte stream SteamKit2 writes, so cache files are
//! interchangeable.

use std::path::Path;

use tokio::io::AsyncReadExt;

use crate::error::SteamError;

use super::basic_server_list_proto::{
    write_tag, write_varint, BasicServerListProto, Cursor, WireType,
};
use super::server_record::ServerRecord;

/// The largest cache file that is decoded, in bytes. A bigger file is ignored:
/// no real server list comes anywhere near it. Shared by both file-backed
/// providers.
pub(crate) const MAX_SERVER_LIST_FILE_SIZE: u64 = 4 * 1024 * 1024;

/// The most server entries accepted from a cache file. Keep in sync with
/// `SmartCMServerList`.
pub(crate) const MAX_SERVER_LIST_ENTRIES: usize = 10_000;

/// Why a cache file could not be used.
#[derive(Debug)]
pub(crate) enum CacheFileError {
    /// The file could not be opened or read.
    Io(std::io::Error),
    /// The path is not a regular file.
    NotAFile,
    /// The file is larger than `MAX_SERVER_LIST_FILE_SIZE` bytes.
    TooLarge(u64),
}

/// Reads a server-list cache file without ever buffering more than
/// `MAX_SERVER_LIST_FILE_SIZE` bytes.
///
/// The metadata check refuses an oversized file before it is opened, and the
/// bounded read still refuses a file that grows or is swapped after the
/// check. Anything but a regular file (a symlink, FIFO or device) is refused
/// so a planted path cannot block or feed the reader.
pub(crate) async fn read_server_list_file(path: &Path) -> Result<Vec<u8>, CacheFileError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(CacheFileError::Io)?;

    if !metadata.file_type().is_file() {
        return Err(CacheFileError::NotAFile);
    }

    if metadata.len() > MAX_SERVER_LIST_FILE_SIZE {
        return Err(CacheFileError::TooLarge(metadata.len()));
    }

    let file = tokio::fs::File::open(path)
        .await
        .map_err(CacheFileError::Io)?;
    let mut data = Vec::with_capacity(metadata.len() as usize);
    let mut limited = file.take(MAX_SERVER_LIST_FILE_SIZE + 1);
    limited
        .read_to_end(&mut data)
        .await
        .map_err(CacheFileError::Io)?;

    if data.len() as u64 > MAX_SERVER_LIST_FILE_SIZE {
        return Err(CacheFileError::TooLarge(data.len() as u64));
    }

    Ok(data)
}

/// The server list as stored by the file and isolated-storage providers.
pub struct BasicServerList {
    servers: Vec<BasicServerListProto>,
}

impl BasicServerList {
    /// The servers in the list.
    pub fn servers(&self) -> &[BasicServerListProto] {
        &self.servers
    }

    /// Builds the list from server records.
    pub fn from_server_records(endpoints: &[ServerRecord]) -> Self {
        BasicServerList {
            servers: endpoints
                .iter()
                .map(BasicServerListProto::from_server_record)
                .collect(),
        }
    }

    /// Encodes the list as repeated message field 1.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();

        for item in &self.servers {
            let payload = item.encode();
            write_tag(&mut out, 1, WireType::LengthDelimited);
            write_varint(&mut out, payload.len() as u64);
            out.extend_from_slice(&payload);
        }

        out
    }

    /// Decodes a list written as repeated message field 1. At most
    /// `MAX_SERVER_LIST_ENTRIES` entries are decoded; any entries after that
    /// are ignored so a large cache file cannot materialize more records than
    /// the list keeps.
    pub fn decode(data: &[u8]) -> Result<Self, SteamError> {
        let mut servers = Vec::new();
        let mut cursor = Cursor::new(data);

        while !cursor.is_empty() && servers.len() < MAX_SERVER_LIST_ENTRIES {
            let tag = cursor.read_varint()?;
            let field = tag >> 3;
            let wire_type = WireType::from_tag(tag)?;

            if field == 1 && wire_type == WireType::LengthDelimited {
                let length = cursor.read_varint()? as usize;
                let bytes = cursor.read_bytes(length)?;
                servers.push(BasicServerListProto::decode(bytes)?);
            } else {
                cursor.skip(wire_type)?;
            }
        }

        Ok(BasicServerList { servers })
    }
}
