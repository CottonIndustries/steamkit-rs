//! Dumping network messages to disk for debugging.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use crate::base::generated::steam_language::EMsg;
use crate::error::SteamError;
use crate::util::date_utils::DateUtils;
use crate::util::i_log_context::{DebugLogContext, ILogContext};

/// The debug log category of the NetHook listener.
const CATEGORY_NAME: &str = "NetHook";

/// Gets to see the network messages sent to and received from the CM server.
/// For debugging only; don't build logic on it.
pub trait IDebugNetworkListener: Send + Sync {
    /// Called when a packet is received from the Steam server.
    fn on_incoming_network_message(&self, msg_type: EMsg, data: &[u8]);

    /// Called when a packet is about to be sent to the Steam server.
    fn on_outgoing_network_message(&self, msg_type: EMsg, data: &[u8]);
}

/// Dumps every network message sent to and received from the CM server to a
/// file, for NetHookAnalyzer, a hex editor or your own tools.
///
/// Dumps are written in plaintext and can contain sensitive data such as the
/// account password or access token from `ClientLogOn`. Dump files are never
/// deleted automatically; remove the dump directory when you no longer need
/// it. On Unix the dump directory is created owner-only (0700) and each dump
/// file owner-only (0600); on Windows they inherit the directory's ACLs.
pub struct NetHookNetworkListener {
    /// Where progress is logged.
    log: Arc<dyn ILogContext>,
    /// The directory messages are written to.
    log_directory: PathBuf,
    /// The number of the next message.
    message_number: AtomicU64,
}

impl fmt::Debug for NetHookNetworkListener {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NetHookNetworkListener")
            .field("log_directory", &self.log_directory)
            .field("message_number", &self.message_number)
            .finish()
    }
}

impl NetHookNetworkListener {
    /// Creates a listener that dumps into `nethook/<unix time>/` next to the
    /// executable.
    pub fn new(log: Option<Arc<dyn ILogContext>>) -> Result<NetHookNetworkListener, SteamError> {
        let log = log.unwrap_or_else(DebugLogContext::instance);

        let timestamp = DateUtils::date_time_to_unix_time(SystemTime::now())
            .unwrap_or_default()
            .to_string();

        let log_directory = base_directory().join("nethook").join(timestamp);

        create_private_dir_all(&log_directory)?;

        log.log_debug(
            CATEGORY_NAME,
            &format!("Created nethook directory: {}", log_directory.display()),
        );

        Ok(NetHookNetworkListener {
            log,
            log_directory,
            message_number: AtomicU64::new(0),
        })
    }

    /// Creates a listener that dumps into the given folder.
    pub fn with_path(
        path: impl AsRef<Path>,
        log: Option<Arc<dyn ILogContext>>,
    ) -> Result<NetHookNetworkListener, SteamError> {
        let log = log.unwrap_or_else(DebugLogContext::instance);
        let path = path.as_ref();

        if !path.is_dir() {
            return Err(SteamError::NotFound(format!(
                "{} does not exist.",
                path.display()
            )));
        }

        Ok(NetHookNetworkListener {
            log,
            log_directory: path.to_path_buf(),
            message_number: AtomicU64::new(0),
        })
    }

    /// Called when a packet arrives from the server.
    pub fn on_incoming_network_message(&self, msg_type: EMsg, data: &[u8]) {
        self.log.log_debug(
            CATEGORY_NAME,
            &format!(" <- Recv'd EMsg: {:?} ({})", msg_type, msg_type.value()),
        );

        self.log_net_message("in", msg_type, data);
    }

    /// Called when a packet is about to be sent to the server.
    pub fn on_outgoing_network_message(&self, msg_type: EMsg, data: &[u8]) {
        self.log.log_debug(
            CATEGORY_NAME,
            &format!("Sent -> EMsg: {:?} ({})", msg_type, msg_type.value()),
        );

        self.log_net_message("out", msg_type, data);
    }

    /// Writes the raw packet to the dump directory.
    fn log_net_message(&self, direction: &str, msg_type: EMsg, data: &[u8]) {
        let path = self.log_directory.join(self.file_name(direction, msg_type));

        if let Err(error) = write_private(&path, data) {
            self.log.log_debug(
                CATEGORY_NAME,
                &format!("Failed to write {}: {}", path.display(), error),
            );
        }
    }

    /// The file name for a message.
    fn file_name(&self, direction: &str, msg_type: EMsg) -> String {
        let number = self.message_number.fetch_add(1, Ordering::SeqCst) + 1;

        format!(
            "{number:03}_{direction}_{}_k_EMsg{msg_type:?}.bin",
            msg_type.value()
        )
    }
}

impl IDebugNetworkListener for NetHookNetworkListener {
    fn on_incoming_network_message(&self, msg_type: EMsg, data: &[u8]) {
        NetHookNetworkListener::on_incoming_network_message(self, msg_type, data);
    }

    fn on_outgoing_network_message(&self, msg_type: EMsg, data: &[u8]) {
        NetHookNetworkListener::on_outgoing_network_message(self, msg_type, data);
    }
}

/// The directory of the running executable.
fn base_directory() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Creates `path` and any missing parents as an owner-only directory on Unix.
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Writes `data` to `path` as an owner-only file on Unix. Dump files can hold
/// plaintext logon credentials, so a pre-existing file is tightened to 0600
/// before the data is written.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temporary_directory(tag: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "steamkit-rs-nethook-{tag}-{}-{id}",
            std::process::id()
        ))
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .expect("the path has metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn private_directory_and_file_are_owner_only() {
        let root = temporary_directory("private");
        let directory = root.join("nested").join("leaf");

        create_private_dir_all(&directory).expect("the private directory is created");
        assert_eq!(mode_of(&root), 0o700);
        assert_eq!(mode_of(&root.join("nested")), 0o700);
        assert_eq!(mode_of(&directory), 0o700);

        let file = directory.join("dump.bin");
        write_private(&file, b"secret").expect("the private file is written");
        assert_eq!(mode_of(&file), 0o600);
        assert_eq!(
            std::fs::read(&file).expect("the file is readable"),
            b"secret"
        );

        // Re-opening an existing file keeps it owner-only and truncates it.
        write_private(&file, b"new").expect("the private file is rewritten");
        assert_eq!(mode_of(&file), 0o600);
        assert_eq!(std::fs::read(&file).expect("the file is readable"), b"new");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn pre_existing_world_readable_file_is_tightened() {
        use std::os::unix::fs::PermissionsExt;

        let root = temporary_directory("tighten");
        std::fs::create_dir_all(&root).expect("the test directory is created");
        let file = root.join("dump.bin");
        std::fs::write(&file, b"old").expect("the pre-existing file is created");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
            .expect("the file is made world-readable");

        write_private(&file, b"secret").expect("the private file is written");
        assert_eq!(mode_of(&file), 0o600);
        assert_eq!(
            std::fs::read(&file).expect("the file is readable"),
            b"secret"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn listener_writes_packets_into_the_dump_directory() {
        let directory = temporary_directory("listener");
        std::fs::create_dir_all(&directory).expect("the test directory is created");

        let listener = NetHookNetworkListener::with_path(&directory, None)
            .expect("an existing directory is accepted");
        listener.on_outgoing_network_message(EMsg::ClientLoggedOff, b"outgoing");
        listener.on_incoming_network_message(EMsg::ClientLogOnResponse, b"incoming");

        let mut files: Vec<PathBuf> = std::fs::read_dir(&directory)
            .expect("the dump directory is readable")
            .map(|entry| entry.expect("the directory entry is readable").path())
            .collect();
        files.sort();

        assert_eq!(files.len(), 2);
        let first = files[0]
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let second = files[1]
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        assert!(first.starts_with("001_out_") && first.ends_with(".bin"));
        assert!(second.starts_with("002_in_") && second.ends_with(".bin"));
        assert_eq!(
            std::fs::read(&files[0]).expect("the dump is readable"),
            b"outgoing"
        );
        assert_eq!(
            std::fs::read(&files[1]).expect("the dump is readable"),
            b"incoming"
        );

        #[cfg(unix)]
        {
            assert_eq!(mode_of(&files[0]), 0o600);
            assert_eq!(mode_of(&files[1]), 0o600);
        }

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn new_creates_the_dump_directory() {
        let listener = NetHookNetworkListener::new(None).expect("the dump directory is created");
        assert!(listener.log_directory.is_dir());
        #[cfg(unix)]
        assert_eq!(mode_of(&listener.log_directory), 0o700);

        let _ = std::fs::remove_dir_all(&listener.log_directory);
        if let Some(nethook) = listener.log_directory.parent() {
            let _ = std::fs::remove_dir(nethook);
        }
    }
}
