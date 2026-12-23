//! A server list provider that caches the list in a file.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use async_trait::async_trait;

use crate::error::SteamError;

use super::basic_server_list::BasicServerList;
use super::i_server_list_provider::IServerListProvider;
use super::server_record::ServerRecord;

/// The largest cache file that is decoded. A bigger file is ignored: no real
/// server list comes anywhere near it.
const MAX_SERVER_LIST_FILE_SIZE: usize = 4 * 1024 * 1024;

/// The most server entries accepted from a cache file. Keep in sync with
/// `SmartCMServerList`.
const MAX_SERVER_LIST_ENTRIES: usize = 10_000;

/// A server list provider that caches the server list in a file.
#[derive(Clone, Debug)]
pub struct FileStorageServerListProvider {
    filename: PathBuf,
}

impl FileStorageServerListProvider {
    /// Creates a provider that uses the given file.
    pub fn new(filename: impl Into<PathBuf>) -> Self {
        FileStorageServerListProvider {
            filename: filename.into(),
        }
    }

    /// The path of the cache file.
    pub(crate) fn filename(&self) -> &Path {
        &self.filename
    }

    /// Reads the cached server list. Returns an empty list if the file can't
    /// be read.
    pub async fn read_server_list(&self) -> Result<Vec<ServerRecord>, SteamError> {
        let data = match tokio::fs::read(&self.filename).await {
            Ok(data) => data,
            Err(error) => {
                tracing::warn!(
                    "FileStorageServerListProvider: failed to read file {}: {}",
                    self.filename.display(),
                    error
                );
                return Ok(Vec::new());
            }
        };

        if data.len() > MAX_SERVER_LIST_FILE_SIZE {
            tracing::warn!(
                "FileStorageServerListProvider: ignoring file {}: {} bytes is over the {} byte limit",
                self.filename.display(),
                data.len(),
                MAX_SERVER_LIST_FILE_SIZE
            );
            return Ok(Vec::new());
        }

        let server_list = BasicServerList::decode(&data)?;
        let entries = server_list.servers();
        let mut servers = Vec::with_capacity(entries.len().min(MAX_SERVER_LIST_ENTRIES));

        for item in entries.iter().take(MAX_SERVER_LIST_ENTRIES) {
            match item.to_server_record().await {
                Ok(record) => servers.push(record),
                Err(error) => {
                    tracing::warn!(
                        "FileStorageServerListProvider: failed to load server {}: {}",
                        item.address(),
                        error
                    );
                }
            }
        }

        Ok(servers)
    }

    /// Writes the server list to the file.
    pub async fn write_server_list(&self, endpoints: &[ServerRecord]) -> Result<(), SteamError> {
        let server_list = BasicServerList::from_server_records(endpoints);
        let data = server_list.encode();

        match tokio::fs::write(&self.filename, &data).await {
            Ok(()) => Ok(()),
            Err(error) => {
                // Not fatal: just log it.
                tracing::warn!(
                    "FileStorageServerListProvider: failed to write file {}: {}",
                    self.filename.display(),
                    error
                );
                Ok(())
            }
        }
    }
}

#[async_trait]
impl IServerListProvider for FileStorageServerListProvider {
    /// When the file was last written.
    async fn last_server_list_refresh(&self) -> Result<SystemTime, SteamError> {
        match tokio::fs::metadata(&self.filename).await {
            Ok(metadata) => Ok(metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)),
            Err(_) => Ok(SystemTime::UNIX_EPOCH),
        }
    }

    /// Reads the cached server list.
    async fn fetch_server_list(&self) -> Result<Vec<ServerRecord>, SteamError> {
        self.read_server_list().await
    }

    /// Writes the server list to the file.
    async fn update_server_list(&self, endpoints: Vec<ServerRecord>) -> Result<(), SteamError> {
        self.write_server_list(&endpoints).await
    }
}
