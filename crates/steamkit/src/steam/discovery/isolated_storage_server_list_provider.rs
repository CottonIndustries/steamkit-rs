//! A server list provider that caches the list in a per-user directory.
//!
//! The file is `<temp dir>/steamkit/serverlist.protobuf`, in the same format
//! SteamKit2 uses.

#[cfg(unix)]
use std::path::Path;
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
        // The cache sits in the shared temp directory; only a cache file and
        // directory that belong to the current user are trusted.
        #[cfg(unix)]
        {
            if !self.cache_owner_is_current_user().await {
                return Ok(Vec::new());
            }
        }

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
            // cache file. A directory in the shared temp directory may have
            // been created by another account, so only a directory owned by
            // the current user is used; anything else is refused, and a
            // failed restriction is fatal for the cache as well.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                match owned_directory_uid(parent).await {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        tracing::warn!(
                            "IsolatedStorageServerListProvider: refusing to use directory {} because it does not belong to the current user",
                            parent.display()
                        );
                        return Ok(());
                    }
                    Err(error) => {
                        tracing::warn!(
                            "IsolatedStorageServerListProvider: refusing to use directory {}: {}",
                            parent.display(),
                            error
                        );
                        return Ok(());
                    }
                }

                if let Err(error) =
                    tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).await
                {
                    tracing::warn!(
                        "IsolatedStorageServerListProvider: failed to restrict directory {}: {}",
                        parent.display(),
                        error
                    );
                    return Ok(());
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

    /// Checks on Unix that the cache directory and the cache file are owned
    /// by the current user and that the directory is not writable by group or
    /// others, so a cache planted by another local account is refused.
    #[cfg(unix)]
    async fn cache_owner_is_current_user(&self) -> bool {
        use std::os::unix::fs::MetadataExt;

        let Some(parent) = self.filename.parent() else {
            return false;
        };

        let uid = match private_directory_uid(parent).await {
            Ok(Some(uid)) => uid,
            Ok(None) => {
                tracing::warn!(
                    "IsolatedStorageServerListProvider: refusing to use cache directory {} because it is not a private directory owned by the current user",
                    parent.display()
                );
                return false;
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "IsolatedStorageServerListProvider: failed to inspect directory {}: {}",
                        parent.display(),
                        error
                    );
                }
                return false;
            }
        };

        match tokio::fs::symlink_metadata(&self.filename).await {
            Ok(metadata) => {
                if metadata.file_type().is_file() && metadata.uid() == uid {
                    true
                } else {
                    tracing::warn!(
                        "IsolatedStorageServerListProvider: ignoring {}: not a regular file owned by the current user",
                        self.filename.display()
                    );
                    false
                }
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "IsolatedStorageServerListProvider: failed to inspect file {}: {}",
                        self.filename.display(),
                        error
                    );
                }
                false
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

/// Returns the current user's effective uid by creating a brand-new probe
/// file in the system temp directory and reading its owner.
///
/// The crate forbids `unsafe`, so `libc::geteuid` is not available. The owner
/// of a file this process creates is the effective uid, and `create_new`
/// never reuses or follows an existing entry. The probe is created in the
/// temp directory rather than in the cache directory so an owner-only
/// read-only cache directory (mode 0500) can still be verified.
#[cfg(unix)]
async fn current_effective_uid() -> std::io::Result<u32> {
    use std::os::unix::fs::MetadataExt;

    let directory = std::env::temp_dir();

    for _ in 0..8 {
        let probe = directory.join(format!(
            ".steamkit-owner-probe-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));

        let file = match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .await
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };

        let metadata = file.metadata().await;
        drop(file);
        let _ = tokio::fs::remove_file(&probe).await;

        return metadata.map(|metadata| metadata.uid());
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique owner probe file in the temp directory",
    ))
}

/// Returns the current user's uid if `directory` is a real directory (not a
/// symlink) owned by the current user.
#[cfg(unix)]
async fn owned_directory_uid(directory: &Path) -> std::io::Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;

    let metadata = tokio::fs::symlink_metadata(directory).await?;
    if !metadata.file_type().is_dir() {
        return Ok(None);
    }

    let current_uid = current_effective_uid().await?;
    if metadata.uid() == current_uid {
        Ok(Some(current_uid))
    } else {
        Ok(None)
    }
}

/// Like [`owned_directory_uid`], and also requires that the directory is not
/// writable by group or others, so no other local account can add or replace
/// entries in it.
#[cfg(unix)]
async fn private_directory_uid(directory: &Path) -> std::io::Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;

    let metadata = tokio::fs::symlink_metadata(directory).await?;
    if !metadata.file_type().is_dir() || metadata.mode() & 0o022 != 0 {
        return Ok(None);
    }

    let current_uid = current_effective_uid().await?;
    if metadata.uid() == current_uid {
        Ok(Some(current_uid))
    } else {
        Ok(None)
    }
}

#[async_trait]
impl IServerListProvider for IsolatedStorageServerListProvider {
    /// When the file was last written.
    async fn last_server_list_refresh(&self) -> Result<SystemTime, SteamError> {
        #[cfg(unix)]
        {
            if !self.cache_owner_is_current_user().await {
                return Ok(SystemTime::UNIX_EPOCH);
            }
        }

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
    use crate::steam::discovery::i_server_list_provider::IServerListProvider;
    use crate::steam::discovery::server_record::MAX_HOST_LENGTH;

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    /// A provider pointing at a uniquely named directory in the temp
    /// directory. The directory itself is created by `write_server_list`.
    fn temporary_provider() -> IsolatedStorageServerListProvider {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "steamkit-rs-isolated-test-{}-{id}",
            std::process::id()
        ));

        IsolatedStorageServerListProvider {
            filename: directory.join(FILE_NAME),
        }
    }

    /// A provider whose unique directory already exists and is owner-only, for
    /// tests that plant the cache file directly.
    async fn temporary_provider_with_directory() -> IsolatedStorageServerListProvider {
        let provider = temporary_provider();
        let parent = provider
            .filename
            .parent()
            .expect("the test cache file has a directory");

        tokio::fs::create_dir_all(parent)
            .await
            .expect("the test directory is created");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .await
                .expect("the test directory is owner-only");
        }

        provider
    }

    /// Removes the cache file and the unique test directory.
    async fn remove_cache(provider: &IsolatedStorageServerListProvider) {
        let _ = tokio::fs::remove_file(&provider.filename).await;
        if let Some(parent) = provider.filename.parent() {
            let _ = tokio::fs::remove_dir(parent).await;
        }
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

        remove_cache(&provider).await;
    }

    #[tokio::test]
    async fn ignores_an_oversized_cache_file() {
        let provider = temporary_provider_with_directory().await;
        let oversized = vec![0u8; MAX_SERVER_LIST_FILE_SIZE as usize + 1];

        tokio::fs::write(&provider.filename, &oversized)
            .await
            .expect("the oversized cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("an oversized file is ignored rather than decoded");

        assert!(servers.is_empty());

        remove_cache(&provider).await;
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

        remove_cache(&provider).await;
    }

    #[tokio::test]
    async fn treats_a_corrupt_cache_file_as_empty() {
        let provider = temporary_provider_with_directory().await;

        tokio::fs::write(&provider.filename, [0xFFu8; 32])
            .await
            .expect("the corrupt cache file can be written");

        let servers = provider
            .read_server_list()
            .await
            .expect("a corrupt file fails closed to an empty list");

        assert!(servers.is_empty());

        remove_cache(&provider).await;
    }

    #[tokio::test]
    async fn rejects_an_overlong_address_entry() {
        let provider = temporary_provider_with_directory().await;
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

        remove_cache(&provider).await;
    }

    #[tokio::test]
    async fn skips_an_entry_with_unknown_protocol_bits() {
        let provider = temporary_provider_with_directory().await;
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

        remove_cache(&provider).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_a_cache_directory_that_others_can_write() {
        use std::os::unix::fs::PermissionsExt;

        let provider = temporary_provider();
        provider
            .write_server_list(&[socket_record(1234)])
            .await
            .expect("the cache file can be written");

        let parent = provider
            .filename
            .parent()
            .expect("the cache file has a directory");
        tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o777))
            .await
            .expect("the directory permissions can be relaxed");

        let servers = provider
            .read_server_list()
            .await
            .expect("a cache in a shared directory fails closed to an empty list");
        assert!(servers.is_empty());

        let refresh = provider
            .last_server_list_refresh()
            .await
            .expect("the refresh time fails closed");
        assert_eq!(SystemTime::UNIX_EPOCH, refresh);

        remove_cache(&provider).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_a_symlinked_cache_directory() {
        use std::os::unix::fs::symlink;

        let target = temporary_provider();
        target
            .write_server_list(&[socket_record(1234)])
            .await
            .expect("the target cache file can be written");

        let provider = temporary_provider();
        let link = provider
            .filename
            .parent()
            .expect("the cache file has a directory");
        let target_directory = target
            .filename
            .parent()
            .expect("the target cache file has a directory");
        symlink(target_directory, link).expect("the directory symlink is created");

        provider
            .write_server_list(&[socket_record(4321)])
            .await
            .expect("writing through a symlinked directory is refused without error");

        let servers = provider
            .read_server_list()
            .await
            .expect("a symlinked cache directory fails closed to an empty list");
        assert!(servers.is_empty());

        let target_servers = target
            .read_server_list()
            .await
            .expect("the target cache is still readable");
        assert_eq!(1, target_servers.len());
        assert_eq!(1234, target_servers[0].get_port());

        let _ = tokio::fs::remove_file(link).await;
        remove_cache(&target).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_a_symlinked_cache_file() {
        use std::os::unix::fs::symlink;
        use std::os::unix::fs::PermissionsExt;

        let provider = temporary_provider();
        let parent = provider
            .filename
            .parent()
            .expect("the cache file has a directory");
        tokio::fs::create_dir_all(parent)
            .await
            .expect("the test directory is created");
        tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .await
            .expect("the test directory is owner-only");

        let target = std::env::temp_dir().join(format!(
            "steamkit-rs-isolated-symlink-target-{}-{}.protobuf",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let list = BasicServerList::from_server_records(&[socket_record(1234)]);
        tokio::fs::write(&target, list.encode())
            .await
            .expect("the target cache file can be written");
        symlink(&target, &provider.filename).expect("the file symlink is created");

        let servers = provider
            .read_server_list()
            .await
            .expect("a symlinked cache file fails closed to an empty list");
        assert!(servers.is_empty());

        let _ = tokio::fs::remove_file(&target).await;
        remove_cache(&provider).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reads_and_rewrites_a_cache_in_an_owned_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;

        let provider = temporary_provider();
        provider
            .write_server_list(&[socket_record(1234)])
            .await
            .expect("the cache file can be written");

        let parent = provider
            .filename
            .parent()
            .expect("the cache file has a directory");
        tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o500))
            .await
            .expect("the directory can be made read-only");

        let servers = provider
            .read_server_list()
            .await
            .expect("a cache in an owner-only read-only directory is readable");
        assert_eq!(1, servers.len());
        assert_eq!(1234, servers[0].get_port());

        let refresh = provider
            .last_server_list_refresh()
            .await
            .expect("the refresh time is readable");
        assert!(refresh > SystemTime::UNIX_EPOCH);

        // Writing tightens the directory again and succeeds.
        provider
            .write_server_list(&[socket_record(4321)])
            .await
            .expect("the cache file can be rewritten");
        let mode = tokio::fs::metadata(parent)
            .await
            .expect("the directory metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            0o700, mode,
            "the write path must restrict an owned directory"
        );

        let servers = provider
            .read_server_list()
            .await
            .expect("the rewritten cache is readable");
        assert_eq!(1, servers.len());
        assert_eq!(4321, servers[0].get_port());

        remove_cache(&provider).await;
    }
}
