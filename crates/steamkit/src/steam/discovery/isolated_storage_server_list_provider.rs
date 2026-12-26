//! A server list provider that caches the list in a per-user directory.
//!
//! The file is `<temp dir>/steamkit/serverlist.protobuf`, in the same format
//! SteamKit2 uses.

use std::path::PathBuf;
use std::time::SystemTime;

use async_trait::async_trait;

use crate::error::SteamError;

use super::basic_server_list::{
    read_server_list_file, BasicServerList, CacheFileError, MAX_SERVER_LIST_ENTRIES,
    MAX_SERVER_LIST_FILE_SIZE,
};
use super::i_server_list_provider::IServerListProvider;
use super::server_record::ServerRecord;

/// The name of the cache file.
const FILE_NAME: &str = "serverlist.protobuf";

/// The name of the directory that holds the cache file.
const DIRECTORY_NAME: &str = "steamkit";

/// A server list provider that caches the server list in a per-user directory.
#[derive(Clone, Debug)]
pub struct IsolatedStorageServerListProvider {
    filename: PathBuf,
}

impl IsolatedStorageServerListProvider {
    /// Creates a provider that uses `<temp dir>/steamkit/serverlist.protobuf`.
    pub fn new() -> Self {
        IsolatedStorageServerListProvider {
            filename: default_filename(),
        }
    }

    /// The path of the cache file.
    pub(crate) fn filename(&self) -> &std::path::Path {
        &self.filename
    }

    /// Reads the cached server list. Returns an empty list if the file can't
    /// be read, is over the size limit or is corrupt.
    pub async fn read_server_list(&self) -> Result<Vec<ServerRecord>, SteamError> {
        let data = match read_server_list_file(&self.filename).await {
            Ok(data) => data,
            Err(CacheFileError::TooLarge(size)) => {
                tracing::warn!(
                    "IsolatedStorageServerListProvider: ignoring file {}: {} bytes is over the {} byte limit",
                    self.filename.display(),
                    size,
                    MAX_SERVER_LIST_FILE_SIZE
                );
                return Ok(Vec::new());
            }
            Err(CacheFileError::NotAFile) => {
                tracing::warn!(
                    "IsolatedStorageServerListProvider: ignoring {}: not a regular file",
                    self.filename.display()
                );
                return Ok(Vec::new());
            }
            Err(CacheFileError::Io(error)) => {
                tracing::warn!(
                    "IsolatedStorageServerListProvider: failed to read file {}: {}",
                    self.filename.display(),
                    error
                );
                return Ok(Vec::new());
            }
        };

        let server_list = match BasicServerList::decode(&data) {
            Ok(server_list) => server_list,
            Err(error) => {
                tracing::warn!(
                    "IsolatedStorageServerListProvider: ignoring corrupt cache file {}: {}",
                    self.filename.display(),
                    error
                );
                return Ok(Vec::new());
            }
        };
        let entries = server_list.servers();
        let mut servers = Vec::with_capacity(entries.len().min(MAX_SERVER_LIST_ENTRIES));

        for item in entries.iter().take(MAX_SERVER_LIST_ENTRIES) {
            match item.to_server_record().await {
                Ok(record) => servers.push(record),
                Err(error) => {
                    tracing::warn!(
                        "IsolatedStorageServerListProvider: failed to load server {}: {}",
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

        if let Some(parent) = self.filename.parent() {
            if let Err(error) = tokio::fs::create_dir_all(parent).await {
                tracing::warn!(
                    "IsolatedStorageServerListProvider: failed to create directory {}: {}",
                    parent.display(),
                    error
                );
                return Ok(());
            }

            // The cache directory sits under the shared temp directory; make
            // it owner-only on Unix so other local accounts cannot plant the
            // cache file.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                if let Err(error) =
                    tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).await
                {
                    tracing::warn!(
                        "IsolatedStorageServerListProvider: failed to restrict directory {}: {}",
                        parent.display(),
                        error
                    );
                }
            }
        }

        match tokio::fs::write(&self.filename, &data).await {
            Ok(()) => Ok(()),
            Err(error) => {
                // Not fatal: just log it.
                tracing::warn!(
                    "IsolatedStorageServerListProvider: failed to write file {}: {}",
                    self.filename.display(),
                    error
                );
                Ok(())
            }
        }
    }
}

impl Default for IsolatedStorageServerListProvider {
    fn default() -> Self {
        IsolatedStorageServerListProvider::new()
    }
}

/// The default path of the cache file.
fn default_filename() -> PathBuf {
    let mut directory = std::env::temp_dir();
    if directory.as_os_str().is_empty() {
        directory = PathBuf::from(".");
    }

    directory.join(DIRECTORY_NAME).join(FILE_NAME)
}

#[async_trait]
impl IServerListProvider for IsolatedStorageServerListProvider {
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

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::networking::steam3::protocol_type::ProtocolTypes;
    use crate::steam::discovery::basic_server_list_proto::BasicServerListProto;
    use crate::steam::discovery::server_record::MAX_HOST_LENGTH;

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    /// A provider pointing at a uniquely named file in the temp directory.
    fn temporary_provider() -> IsolatedStorageServerListProvider {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let filename = std::env::temp_dir().join(format!(
            "steamkit-rs-isolated-test-{}-{id}.protobuf",
            std::process::id()
        ));

        IsolatedStorageServerListProvider { filename }
    }

    fn socket_record(port: u16) -> ServerRecord {
        ServerRecord::create_socket_server(SocketAddr::from(([127, 0, 0, 1], port)))
    }

    #[tokio::test]
    async fn reads_a_valid_cache_file() {
        let provider = temporary_provider();

        provider
            .write_server_list(&[socket_record(1234), socket_record(4321)])
            .await
            .expect("the cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("the cache file can be read");

        assert_eq!(2, servers.len());
        assert_eq!("127.0.0.1", servers[0].get_host());
        assert_eq!(1234, servers[0].get_port());
        assert_eq!(
            ProtocolTypes::TCP | ProtocolTypes::UDP,
            servers[0].protocol_types()
        );

        let _ = tokio::fs::remove_file(&provider.filename).await;
    }

    #[tokio::test]
    async fn ignores_an_oversized_cache_file() {
        let provider = temporary_provider();
        let oversized = vec![0u8; MAX_SERVER_LIST_FILE_SIZE as usize + 1];

        tokio::fs::write(&provider.filename, &oversized)
            .await
            .expect("the oversized cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("an oversized file is ignored rather than decoded");

        assert!(servers.is_empty());

        let _ = tokio::fs::remove_file(&provider.filename).await;
    }

    #[tokio::test]
    async fn reads_at_most_max_server_list_entries() {
        let provider = temporary_provider();
        let records: Vec<ServerRecord> = (0..=MAX_SERVER_LIST_ENTRIES)
            .map(|port| socket_record(port as u16))
            .collect();

        provider
            .write_server_list(&records)
            .await
            .expect("the cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("the cache file can be read");

        assert_eq!(MAX_SERVER_LIST_ENTRIES, servers.len());

        let _ = tokio::fs::remove_file(&provider.filename).await;
    }

    #[tokio::test]
    async fn treats_a_corrupt_cache_file_as_empty() {
        let provider = temporary_provider();

        tokio::fs::write(&provider.filename, [0xFFu8; 32])
            .await
            .expect("the corrupt cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("a corrupt file fails closed to an empty list");

        assert!(servers.is_empty());

        let _ = tokio::fs::remove_file(&provider.filename).await;
    }

    #[tokio::test]
    async fn rejects_an_overlong_address_entry() {
        let provider = temporary_provider();
        let overlong = "a".repeat(MAX_HOST_LENGTH + 1);
        let list = BasicServerList::from_server_records(&[ServerRecord::create_server(
            &overlong,
            443,
            ProtocolTypes::WEB_SOCKET,
        )]);

        tokio::fs::write(&provider.filename, list.encode())
            .await
            .expect("the cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("an overlong entry fails closed to an empty list");

        assert!(servers.is_empty());

        let _ = tokio::fs::remove_file(&provider.filename).await;
    }

    #[tokio::test]
    async fn skips_an_entry_with_unknown_protocol_bits() {
        let provider = temporary_provider();
        let invalid = BasicServerListProto::new(
            "cmp1.steamserver.net".to_string(),
            443,
            ProtocolTypes(1 << 20),
        );
        let valid = BasicServerListProto::new(
            "cmp2.steamserver.net".to_string(),
            443,
            ProtocolTypes::WEB_SOCKET,
        );
        let mut data = Vec::new();

        for entry in [invalid.encode(), valid.encode()] {
            data.push(0x0A);
            let mut length = entry.len() as u64;
            loop {
                let byte = (length & 0x7F) as u8;
                length >>= 7;
                if length == 0 {
                    data.push(byte);
                    break;
                }
                data.push(byte | 0x80);
            }
            data.extend_from_slice(&entry);
        }

        tokio::fs::write(&provider.filename, data)
            .await
            .expect("the cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("an invalid protocol mask is skipped, not fatal");

        assert_eq!(1, servers.len());
        assert_eq!("cmp2.steamserver.net", servers[0].get_host());

        let _ = tokio::fs::remove_file(&provider.filename).await;
    }
}
