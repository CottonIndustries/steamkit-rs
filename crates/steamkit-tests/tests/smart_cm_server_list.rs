//! `SmartCMServerList` tests.
//!
//! Every test builds its own list from its own configuration, so they're
//! independent.
//!
//! * The WebSocket record factory resolves the host name up front, so it's
//!   async. The names used here resolve locally (`localhost` or IP literals).
//! * `get_next_server_candidate` doesn't wait for a background fetch; it
//!   returns the best candidate known right now. Every test fills the list
//!   first, so that doesn't matter here.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use steamkit::error::SteamError;
use steamkit::networking::steam3::protocol_type::ProtocolTypes;
use steamkit::steam::discovery::basic_server_list::BasicServerList;
use steamkit::steam::discovery::file_storage_server_list_provider::FileStorageServerListProvider;
use steamkit::steam::discovery::i_server_list_provider::IServerListProvider;
use steamkit::steam::discovery::memory_server_list_provider::MemoryServerListProvider;
use steamkit::steam::discovery::server_record::ServerRecord;
use steamkit::steam::discovery::smart_cm_server_list::{
    load_server_list_from_steam_directory, ServerQuality, SmartCMServerList,
};
use steamkit::steam::steam_client::configuration::i_steam_configuration_builder::ISteamConfigurationBuilder;
use steamkit::steam::steam_client::configuration::steam_configuration::SteamConfiguration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A configuration with directory fetch disabled, so no test can reach the
/// Steam Directory Web API.
fn configuration() -> SteamConfiguration {
    SteamConfiguration::create(|builder| {
        builder.with_directory_fetch(false);
    })
}

/// A fresh server list.
fn server_list() -> SmartCMServerList {
    SmartCMServerList::new(configuration().state().clone())
}

/// A socket server record.
fn socket_server(ip: [u8; 4], port: u16) -> ServerRecord {
    ServerRecord::create_socket_server(SocketAddr::from((ip, port)))
}

/// A WebSocket server record.
async fn websocket_server(host: &str, port: u16) -> ServerRecord {
    ServerRecord::create_web_socket_server(&format!("{host}:{port}"))
        .expect("the websocket server address should be valid")
}

/// Replaces the list and writes it to the provider.
async fn replace_list(list: &SmartCMServerList, endpoint_list: Vec<ServerRecord>) {
    let result = list.replace_list(endpoint_list, true);
    assert!(result.is_ok(), "ReplaceList should succeed: {result:?}");
}

/// Marks a server with the given quality.
fn try_mark(
    list: &SmartCMServerList,
    record: &ServerRecord,
    protocol_types: ProtocolTypes,
    quality: ServerQuality,
) -> bool {
    list.try_mark(record, protocol_types, quality)
}

/// The next server candidate, which must exist.
fn next_candidate(list: &SmartCMServerList, protocol_types: ProtocolTypes) -> ServerRecord {
    list.get_next_server_candidate(protocol_types)
        .expect("GetNextServerCandidate should return a record")
}

#[tokio::test]
async fn try_merge_with_list_adds_to_head_and_moves_existing() {
    let list = server_list();

    // Make sure the (empty) list has been resolved.
    assert!(list.get_all_end_points().is_empty());

    let seed_list = vec![
        socket_server([127, 0, 0, 1], 27025),
        socket_server([127, 0, 0, 1], 27035),
        socket_server([127, 0, 0, 1], 27045),
        socket_server([127, 0, 0, 1], 27105),
    ];
    replace_list(&list, seed_list.clone()).await;
    assert_eq!(4, seed_list.len());

    let list_to_replace = vec![
        socket_server([127, 0, 0, 1], 27015),
        socket_server([127, 0, 0, 1], 27035),
        socket_server([127, 0, 0, 1], 27105),
    ];

    replace_list(&list, list_to_replace.clone()).await;

    let addresses = list.get_all_end_points();
    assert_eq!(3, addresses.len());
    assert_eq!(list_to_replace[0], addresses[0]);
    assert_eq!(list_to_replace[1], addresses[1]);
    assert_eq!(list_to_replace[2], addresses[2]);
}

#[test]
fn get_next_server_candidate_returns_null_if_list_is_empty() {
    let list = server_list();

    assert!(
        list.get_next_server_candidate(ProtocolTypes::TCP).is_none(),
        "an empty list has no candidates"
    );
}

#[tokio::test]
async fn get_next_server_candidate_returns_server_if_list_has_servers() {
    let list = server_list();

    // Make sure the (empty) list has been resolved.
    assert!(list.get_all_end_points().is_empty());

    let record = socket_server([127, 0, 0, 1], 27015);
    replace_list(&list, vec![record.clone()]).await;

    let next_record = next_candidate(&list, ProtocolTypes::TCP);
    assert_eq!(record.end_point(), next_record.end_point());
    assert_eq!(ProtocolTypes::TCP, next_record.protocol_types());
}

#[tokio::test]
async fn get_next_server_candidate_only_returns_matching_server_of_type() {
    let list = server_list();

    let record = websocket_server("localhost", 443).await;
    replace_list(&list, vec![record.clone()]).await;

    assert!(list.get_next_server_candidate(ProtocolTypes::TCP).is_none());
    assert!(list.get_next_server_candidate(ProtocolTypes::UDP).is_none());
    assert!(list
        .get_next_server_candidate(ProtocolTypes::TCP | ProtocolTypes::UDP)
        .is_none());

    let end_point = next_candidate(&list, ProtocolTypes::WEB_SOCKET);
    assert_eq!(record.end_point(), end_point.end_point());
    assert_eq!(ProtocolTypes::WEB_SOCKET, end_point.protocol_types());

    let end_point = next_candidate(&list, ProtocolTypes::ALL);
    assert_eq!(record.end_point(), end_point.end_point());
    assert_eq!(ProtocolTypes::WEB_SOCKET, end_point.protocol_types());

    let record = socket_server([127, 0, 0, 1], 27015);
    replace_list(&list, vec![record.clone()]).await;

    assert!(list
        .get_next_server_candidate(ProtocolTypes::WEB_SOCKET)
        .is_none());

    let end_point = next_candidate(&list, ProtocolTypes::TCP);
    assert_eq!(record.end_point(), end_point.end_point());
    assert_eq!(ProtocolTypes::TCP, end_point.protocol_types());

    let end_point = next_candidate(&list, ProtocolTypes::UDP);
    assert_eq!(record.end_point(), end_point.end_point());
    assert_eq!(ProtocolTypes::UDP, end_point.protocol_types());

    let end_point = next_candidate(&list, ProtocolTypes::TCP | ProtocolTypes::UDP);
    assert_eq!(record.end_point(), end_point.end_point());
    assert_eq!(ProtocolTypes::TCP, end_point.protocol_types());

    let end_point = next_candidate(&list, ProtocolTypes::ALL);
    assert_eq!(record.end_point(), end_point.end_point());
    assert_eq!(ProtocolTypes::TCP, end_point.protocol_types());
}

#[tokio::test]
async fn get_next_server_candidate_returns_server_if_list_has_servers_even_if_all_servers_are_bad()
{
    let list = server_list();

    // Make sure the (empty) list has been resolved.
    assert!(list.get_all_end_points().is_empty());

    let record = socket_server([127, 0, 0, 1], 27015);
    replace_list(&list, vec![record.clone()]).await;
    assert!(try_mark(
        &list,
        &record,
        record.protocol_types(),
        ServerQuality::Bad
    ));

    let next_record = next_candidate(&list, ProtocolTypes::TCP);
    assert_eq!(record.end_point(), next_record.end_point());
    assert_eq!(ProtocolTypes::TCP, next_record.protocol_types());
}

#[tokio::test]
async fn get_next_server_candidate_is_biased_towards_server_ordering() {
    let list = server_list();

    // Make sure the (empty) list has been resolved.
    assert!(list.get_all_end_points().is_empty());

    let server_a = [10, 0, 0, 1];
    let server_b = [10, 0, 0, 2];

    let good_record = socket_server(server_a, 27015);
    let neutral_record = socket_server(server_a, 27016);
    let bad_record = socket_server(server_a, 27017);
    let server_b_record = socket_server(server_b, 27017);

    replace_list(
        &list,
        vec![
            bad_record.clone(),
            neutral_record.clone(),
            good_record.clone(),
            server_b_record.clone(),
        ],
    )
    .await;

    assert!(try_mark(
        &list,
        &bad_record,
        bad_record.protocol_types(),
        ServerQuality::Bad
    ));
    assert!(try_mark(
        &list,
        &good_record,
        good_record.protocol_types(),
        ServerQuality::Good
    ));

    // Server A's endpoints were all marked bad, with goodRecord being recovered
    let next_record = next_candidate(&list, ProtocolTypes::TCP);
    assert_eq!(good_record.end_point(), next_record.end_point());
    assert_eq!(ProtocolTypes::TCP, next_record.protocol_types());

    assert!(try_mark(
        &list,
        &bad_record,
        bad_record.protocol_types(),
        ServerQuality::Good
    ));

    // Server A's bad record is now at the front, having been marked good
    let next_record = next_candidate(&list, ProtocolTypes::TCP);
    assert_eq!(bad_record.end_point(), next_record.end_point());
    assert_eq!(ProtocolTypes::TCP, next_record.protocol_types());
}

#[tokio::test]
async fn get_next_server_candidate_all_endpoints_by_host_are_bad() {
    let list = server_list();

    // Make sure the (empty) list has been resolved.
    assert!(list.get_all_end_points().is_empty());

    let server_a = [10, 0, 0, 1];
    let server_b = [10, 0, 0, 2];

    let good_record = socket_server(server_a, 27015);
    let neutral_record = socket_server(server_a, 27016);
    let bad_record = socket_server(server_a, 27017);
    let server_b_record = socket_server(server_b, 27017);

    replace_list(
        &list,
        vec![
            good_record.clone(),
            neutral_record.clone(),
            bad_record.clone(),
            server_b_record.clone(),
        ],
    )
    .await;

    assert!(try_mark(
        &list,
        &good_record,
        good_record.protocol_types(),
        ServerQuality::Good
    ));
    assert!(try_mark(
        &list,
        &bad_record,
        bad_record.protocol_types(),
        ServerQuality::Bad
    ));

    // Server A's endpoints are all bad. Server B is our next candidate.
    let next_record = next_candidate(&list, ProtocolTypes::TCP);
    assert_eq!(server_b_record.end_point(), next_record.end_point());
    assert_eq!(ProtocolTypes::TCP, next_record.protocol_types());
}

#[tokio::test]
async fn get_next_server_candidate_mark_iterate_all_candidates() {
    let list = server_list();

    // Make sure the (empty) list has been resolved.
    assert!(list.get_all_end_points().is_empty());

    let record_a = websocket_server("10.0.0.1", 27030).await;
    let record_b = websocket_server("10.0.0.2", 27030).await;
    let record_c = websocket_server("10.0.0.3", 27030).await;

    // Add all candidates
    replace_list(&list, vec![record_a, record_b, record_c]).await;

    let mut candidates_returned: Vec<ServerRecord> = Vec::new();

    async fn dequeue_and_mark_candidate(
        list: &SmartCMServerList,
        candidates_returned: &mut Vec<ServerRecord>,
    ) {
        let candidate = next_candidate(list, ProtocolTypes::WEB_SOCKET);

        assert!(
            !candidates_returned.contains(&candidate),
            "Candidate {:?} already seen",
            candidate.end_point()
        );
        candidates_returned.push(candidate.clone());

        tokio::time::sleep(Duration::from_millis(10)).await;

        assert!(list.try_mark(&candidate, ProtocolTypes::WEB_SOCKET, ServerQuality::Bad));
    }

    // We must dequeue all servers as they all get marked bad
    dequeue_and_mark_candidate(&list, &mut candidates_returned).await;
    dequeue_and_mark_candidate(&list, &mut candidates_returned).await;
    dequeue_and_mark_candidate(&list, &mut candidates_returned).await;
    assert_eq!(3, candidates_returned.len(), "All candidates returned");
}

#[tokio::test]
async fn get_next_server_candidate_mark_iterate_all_bad_candidates() {
    let list = server_list();

    // Make sure the (empty) list has been resolved.
    assert!(list.get_all_end_points().is_empty());

    let record_a = websocket_server("10.0.0.1", 27030).await;
    let record_b = websocket_server("10.0.0.2", 27030).await;
    let record_c = websocket_server("10.0.0.3", 27030).await;

    // Add all candidates and mark them bad
    replace_list(
        &list,
        vec![record_a.clone(), record_b.clone(), record_c.clone()],
    )
    .await;
    assert!(try_mark(
        &list,
        &record_a,
        ProtocolTypes::WEB_SOCKET,
        ServerQuality::Bad
    ));
    assert!(try_mark(
        &list,
        &record_b,
        ProtocolTypes::WEB_SOCKET,
        ServerQuality::Bad
    ));
    assert!(try_mark(
        &list,
        &record_c,
        ProtocolTypes::WEB_SOCKET,
        ServerQuality::Bad
    ));

    let mut candidates_returned: Vec<ServerRecord> = Vec::new();

    async fn dequeue_and_mark_candidate(
        list: &SmartCMServerList,
        candidates_returned: &mut Vec<ServerRecord>,
    ) {
        let candidate = next_candidate(list, ProtocolTypes::WEB_SOCKET);

        assert!(
            !candidates_returned.contains(&candidate),
            "Candidate {:?} already seen",
            candidate.end_point()
        );
        candidates_returned.push(candidate.clone());

        tokio::time::sleep(Duration::from_millis(10)).await;

        assert!(list.try_mark(&candidate, ProtocolTypes::WEB_SOCKET, ServerQuality::Bad));
    }

    // We must dequeue all candidates from a bad list
    dequeue_and_mark_candidate(&list, &mut candidates_returned).await;
    dequeue_and_mark_candidate(&list, &mut candidates_returned).await;
    dequeue_and_mark_candidate(&list, &mut candidates_returned).await;
    assert_eq!(3, candidates_returned.len(), "All candidates returned");
}

#[tokio::test]
async fn try_mark_returns_true_if_server_in_list() {
    let list = server_list();

    let record = socket_server([127, 0, 0, 1], 27015);
    replace_list(&list, vec![record.clone()]).await;

    let marked = try_mark(&list, &record, record.protocol_types(), ServerQuality::Good);
    assert!(marked);
}

#[tokio::test]
async fn try_mark_returns_false_if_server_not_in_list() {
    let list = server_list();

    let record = socket_server([127, 0, 0, 1], 27015);
    replace_list(&list, vec![record.clone()]).await;

    let not_in_list = socket_server([127, 0, 0, 1], 27016);
    let marked = try_mark(
        &list,
        &not_in_list,
        record.protocol_types(),
        ServerQuality::Good,
    );
    assert!(!marked);
}

/// A provider that counts how often it is asked for the list.
struct CountingProvider {
    fetches: AtomicUsize,
    servers: Vec<ServerRecord>,
}

#[async_trait]
impl IServerListProvider for CountingProvider {
    async fn last_server_list_refresh(&self) -> Result<SystemTime, SteamError> {
        Ok(SystemTime::UNIX_EPOCH)
    }

    async fn fetch_server_list(&self) -> Result<Vec<ServerRecord>, SteamError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        Ok(self.servers.clone())
    }

    async fn update_server_list(&self, _endpoints: Vec<ServerRecord>) -> Result<(), SteamError> {
        Ok(())
    }
}

#[tokio::test]
async fn an_empty_successful_resolve_is_not_retried() {
    let provider = Arc::new(CountingProvider {
        fetches: AtomicUsize::new(0),
        servers: Vec::new(),
    });
    let list = Arc::new(SmartCMServerList::with_provider(provider.clone(), false));

    assert!(list.get_all_end_points().is_empty());
    assert!(list.get_all_end_points().is_empty());
    assert_eq!(
        1,
        provider.fetches.load(Ordering::SeqCst),
        "a successful empty resolve must be cached, like the completed C# task"
    );

    list.force_refresh_server_list();

    for _ in 0..200 {
        if provider.fetches.load(Ordering::SeqCst) == 2 {
            break;
        }

        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    assert_eq!(
        2,
        provider.fetches.load(Ordering::SeqCst),
        "a forced refresh must run again"
    );
}

#[tokio::test]
async fn marking_bad_matches_the_host_case_sensitively() {
    let list = server_list();
    let exact = ServerRecord::create_server("Example.com", 443, ProtocolTypes::WEB_SOCKET);
    let other_case = ServerRecord::create_server("example.com", 443, ProtocolTypes::WEB_SOCKET);

    replace_list(&list, vec![exact.clone()]).await;

    assert!(
        !list.try_mark(&other_case, ProtocolTypes::WEB_SOCKET, ServerQuality::Bad),
        "the C# compares host names with Ordinal, so the case must matter"
    );
    assert!(list.try_mark(&exact, ProtocolTypes::WEB_SOCKET, ServerQuality::Bad));
}

#[tokio::test]
async fn replace_list_deduplicates_and_preserves_order() {
    let list = server_list();

    let a = socket_server([10, 0, 0, 1], 27015);
    let b = socket_server([10, 0, 0, 2], 27015);
    let c = socket_server([10, 0, 0, 3], 27015);

    replace_list(
        &list,
        vec![b.clone(), a.clone(), b.clone(), c.clone(), a.clone()],
    )
    .await;

    assert_eq!(vec![b, a, c], list.get_all_end_points());
}

#[tokio::test]
async fn replace_list_caps_the_number_of_records() {
    let list = server_list();
    let records: Vec<ServerRecord> = (0..20_000u16)
        .map(|port| socket_server([10, 1, 0, 1], port))
        .collect();

    replace_list(&list, records).await;

    assert_eq!(10_000, list.get_all_end_points().len());
}

/// A configuration whose provider is fixed and whose directory fetch is off.
fn configuration_with_provider(
    provider: Arc<dyn IServerListProvider>,
    protocol_types: ProtocolTypes,
) -> SteamConfiguration {
    SteamConfiguration::create(|builder| {
        builder
            .with_directory_fetch(false)
            .with_protocol_types(protocol_types)
            .with_server_list_provider(provider);
    })
}

#[tokio::test]
async fn tcp_only_host_name_list_entry_cannot_drop_websocket_when_configured() {
    let provider: Arc<dyn IServerListProvider> = Arc::new(MemoryServerListProvider::new());
    let tcp_only = ServerRecord::create_dns_socket_server("ext1-sea1.steamserver.net:27017")
        .expect("a valid server address");
    provider
        .update_server_list(vec![tcp_only.clone()])
        .await
        .expect("the provider accepts the list");

    let configuration = configuration_with_provider(
        Arc::clone(&provider),
        ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET,
    );
    let list = SmartCMServerList::new(configuration.state().clone());

    let candidate = next_candidate(&list, ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET);
    assert_eq!(tcp_only.end_point(), candidate.end_point());
    assert_eq!(ProtocolTypes::WEB_SOCKET, candidate.protocol_types());

    let records = list.get_all_end_points();
    assert_eq!(1, records.len());
    assert!(
        records[0].protocol_types().has(ProtocolTypes::WEB_SOCKET),
        "the stored record must keep the WebSocket bit, got: {:?}",
        records[0]
    );
}

#[tokio::test]
async fn tcp_only_host_name_list_entry_stays_tcp_when_websocket_is_disabled() {
    let provider: Arc<dyn IServerListProvider> = Arc::new(MemoryServerListProvider::new());
    let tcp_only = ServerRecord::create_dns_socket_server("ext1-sea1.steamserver.net:27017")
        .expect("a valid server address");
    provider
        .update_server_list(vec![tcp_only.clone()])
        .await
        .expect("the provider accepts the list");

    let configuration = configuration_with_provider(Arc::clone(&provider), ProtocolTypes::TCP);
    let list = SmartCMServerList::new(configuration.state().clone());

    let candidate = next_candidate(&list, ProtocolTypes::TCP);
    assert_eq!(tcp_only.end_point(), candidate.end_point());
    assert_eq!(ProtocolTypes::TCP, candidate.protocol_types());
    assert!(!candidate.protocol_types().has(ProtocolTypes::WEB_SOCKET));

    let records = list.get_all_end_points();
    assert_eq!(1, records.len());
    assert!(!records[0].protocol_types().has(ProtocolTypes::WEB_SOCKET));
}

#[tokio::test]
async fn a_planted_cache_file_cannot_downgrade_websocket() {
    let filename = std::env::temp_dir().join(format!(
        "steamkit-rs-smartlist-{:016x}.bin",
        rand::random::<u64>()
    ));
    let tcp_only =
        ServerRecord::create_server("ext1-sea1.steamserver.net", 27017, ProtocolTypes::TCP);
    std::fs::write(
        &filename,
        BasicServerList::from_server_records(&[tcp_only.clone()]).encode(),
    )
    .expect("the cache file can be written");

    let provider: Arc<dyn IServerListProvider> =
        Arc::new(FileStorageServerListProvider::new(&filename));
    let configuration =
        configuration_with_provider(provider, ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET);
    let list = SmartCMServerList::new(configuration.state().clone());

    let candidate = next_candidate(&list, ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET);
    assert_eq!(tcp_only.end_point(), candidate.end_point());
    assert_eq!(ProtocolTypes::WEB_SOCKET, candidate.protocol_types());

    let _ = std::fs::remove_file(&filename);
}

/// Reads one HTTP request head (through the blank line) from `socket`.
async fn read_request_head(socket: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];

    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
        }
    }

    String::from_utf8_lossy(&buffer).into_owned()
}

/// The default Web API client used when no HTTP client is passed must not
/// follow a redirect that would hand the key-bearing URL to another host.
#[tokio::test]
async fn default_directory_client_does_not_follow_a_cross_origin_redirect() {
    let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the origin listener binds");
    let origin_address = origin_listener.local_addr().expect("the origin address");
    let collector_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the collector listener binds");
    let collector_address = collector_listener
        .local_addr()
        .expect("the collector address");

    let origin = tokio::spawn(async move {
        let (mut socket, _) = origin_listener
            .accept()
            .await
            .expect("the directory request arrives");
        let _ = read_request_head(&mut socket).await;

        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{collector_address}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    });

    let collector = tokio::spawn(async move {
        let accepted =
            tokio::time::timeout(Duration::from_millis(500), collector_listener.accept()).await;

        match accepted {
            Ok(Ok((mut socket, _))) => {
                let request = read_request_head(&mut socket).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                Some(request)
            }
            _ => None,
        }
    });

    let base_address =
        reqwest::Url::parse(&format!("http://{origin_address}/")).expect("a valid base address");
    let result = load_server_list_from_steam_directory(
        base_address,
        0,
        Some("secret-api-key"),
        None,
        ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET,
    )
    .await;

    assert!(
        result.is_err(),
        "the 302 response must not be treated as a directory result, got: {result:?}"
    );

    let collected = collector.await.expect("the collector task completes");
    assert!(
        collected.is_none(),
        "the key-bearing request must not reach the redirect target, got: {collected:?}"
    );

    origin.await.expect("the origin task completes");
}
