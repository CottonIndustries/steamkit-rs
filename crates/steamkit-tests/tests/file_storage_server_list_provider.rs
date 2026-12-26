//! `FileStorageServerListProvider` tests.
//!
//! The list is written to a uniquely named file in the temp directory, which
//! is removed afterwards.

use std::net::SocketAddr;
use std::path::PathBuf;

use steamkit::networking::steam3::protocol_type::ProtocolTypes;
use steamkit::steam::discovery::basic_server_list::BasicServerList;
use steamkit::steam::discovery::basic_server_list_proto::BasicServerListProto;
use steamkit::steam::discovery::file_storage_server_list_provider::FileStorageServerListProvider;
use steamkit::steam::discovery::i_server_list_provider::IServerListProvider;
use steamkit::steam::discovery::server_record::ServerRecord;

/// A unique file name for the persisted server list.
fn temporary_filename() -> PathBuf {
    let unique = rand::random::<u64>();
    std::env::temp_dir().join(format!("steamkit-rs-servertest-{unique:016x}.bin"))
}

#[tokio::test]
async fn reads_updated_server_list() {
    let filename = temporary_filename();
    let provider = FileStorageServerListProvider::new(&filename);

    let fetched = provider.fetch_server_list().await;
    assert!(
        fetched.is_ok(),
        "the initial fetch should succeed: {fetched:?}"
    );

    let servers = vec![
        ServerRecord::create_socket_server(
            "0.0.0.0:1234"
                .parse()
                .expect("0.0.0.0:1234 is a valid socket address"),
        ),
        ServerRecord::create_socket_server(
            "127.0.0.1:4321"
                .parse()
                .expect("127.0.0.1:4321 is a valid socket address"),
        ),
    ];

    let updated = provider.update_server_list(servers).await;
    assert!(
        updated.is_ok(),
        "UpdateServerListAsync should succeed: {updated:?}"
    );

    let servers = provider.fetch_server_list().await;
    let servers = match servers {
        Ok(servers) => servers,
        Err(error) => panic!("FetchServerListAsync should succeed: {error:?}"),
    };

    assert_eq!(2, servers.len());

    assert_eq!("0.0.0.0", servers[0].get_host());
    assert_eq!(1234, servers[0].get_port());
    assert_eq!(
        ProtocolTypes::TCP | ProtocolTypes::UDP,
        servers[0].protocol_types()
    );

    let cleared = provider.update_server_list(Vec::new()).await;
    assert!(
        cleared.is_ok(),
        "clearing the list should succeed: {cleared:?}"
    );

    let _ = std::fs::remove_file(&filename);
}

/// Wraps encoded entries as the repeated field 1 of a `BasicServerList`.
fn encode_list(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();

    for entry in entries {
        out.push(0x0A);

        let mut length = entry.len() as u64;
        loop {
            let byte = (length & 0x7F) as u8;
            length >>= 7;
            if length == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }

        out.extend_from_slice(entry);
    }

    out
}

#[tokio::test]
async fn skips_an_entry_with_a_poisoned_host() {
    let filename = temporary_filename();
    let poisoned = BasicServerListProto::new(
        "cmp1.steamserver.net@attacker.example".to_string(),
        443,
        ProtocolTypes::WEB_SOCKET,
    );
    let valid = BasicServerListProto::new(
        "cmp1.steamserver.net".to_string(),
        443,
        ProtocolTypes::WEB_SOCKET,
    );

    std::fs::write(&filename, encode_list(&[poisoned.encode(), valid.encode()]))
        .expect("the cache file can be written");

    let provider = FileStorageServerListProvider::new(&filename);
    let servers = provider
        .fetch_server_list()
        .await
        .expect("a poisoned entry is skipped, not fatal");

    assert_eq!(1, servers.len());
    assert_eq!("cmp1.steamserver.net", servers[0].get_host());

    let _ = std::fs::remove_file(&filename);
}

#[tokio::test]
async fn reads_at_most_max_server_list_entries() {
    const MAX_ENTRIES: u16 = 10_000;

    let filename = temporary_filename();
    let provider = FileStorageServerListProvider::new(&filename);

    let records: Vec<ServerRecord> = (0..=MAX_ENTRIES)
        .map(|port| ServerRecord::create_socket_server(SocketAddr::from(([127, 0, 0, 1], port))))
        .collect();

    provider
        .update_server_list(records)
        .await
        .expect("the cache file can be written");

    let servers = provider
        .fetch_server_list()
        .await
        .expect("the cache file can be read");

    assert_eq!(usize::from(MAX_ENTRIES), servers.len());

    let _ = std::fs::remove_file(&filename);
}

#[tokio::test]
async fn ignores_a_cache_file_over_the_size_limit() {
    let filename = temporary_filename();

    std::fs::write(&filename, vec![0u8; 4 * 1024 * 1024 + 1])
        .expect("the cache file can be written");

    let provider = FileStorageServerListProvider::new(&filename);
    let servers = provider
        .fetch_server_list()
        .await
        .expect("an oversized file is ignored rather than decoded");

    assert!(servers.is_empty());

    let _ = std::fs::remove_file(&filename);
}

#[tokio::test]
async fn treats_a_corrupt_cache_file_as_empty() {
    let filename = temporary_filename();

    std::fs::write(&filename, [0xFFu8; 32]).expect("the corrupt cache file can be written");

    let provider = FileStorageServerListProvider::new(&filename);
    let servers = provider
        .fetch_server_list()
        .await
        .expect("a corrupt file fails closed to an empty list");

    assert!(servers.is_empty());

    let _ = std::fs::remove_file(&filename);
}

#[tokio::test]
async fn rejects_an_overlong_address_entry() {
    let filename = temporary_filename();
    let overlong = "a".repeat(256);
    let list = BasicServerList::from_server_records(&[ServerRecord::create_server(
        &overlong,
        443,
        ProtocolTypes::WEB_SOCKET,
    )]);

    std::fs::write(&filename, list.encode()).expect("the cache file can be written");

    let provider = FileStorageServerListProvider::new(&filename);
    let servers = provider
        .fetch_server_list()
        .await
        .expect("an overlong entry fails closed to an empty list");

    assert!(servers.is_empty());

    let _ = std::fs::remove_file(&filename);
}

#[tokio::test]
async fn skips_an_entry_with_unknown_protocol_bits() {
    let filename = temporary_filename();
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

    std::fs::write(&filename, encode_list(&[invalid.encode(), valid.encode()]))
        .expect("the cache file can be written");

    let provider = FileStorageServerListProvider::new(&filename);
    let servers = provider
        .fetch_server_list()
        .await
        .expect("an invalid protocol mask is skipped, not fatal");

    assert_eq!(1, servers.len());
    assert_eq!("cmp2.steamserver.net", servers[0].get_host());

    let _ = std::fs::remove_file(&filename);
}
