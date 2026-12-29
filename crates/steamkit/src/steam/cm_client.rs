//! The base client that owns the connection to a CM server.
//!
//! [`SteamClient`](crate::steam::steam_client::steam_client::SteamClient) owns a `CMClient`
//! and plugs into it through the [`ClientMsgDispatcher`] trait.

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use prost::Message;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::base::client_msg::{ClientMsgProtobuf, IClientMsg, SteamIDRaw};
use crate::base::generated::steam_language::{EMsg, EResult};
use crate::base::generated::steam_language_internal::{
    ExtendedClientMsgHdr, MsgHdr, SteamSerializableDeserialize,
};
use crate::base::msg_base::Reader;
use crate::base::packet_base::{IPacketMsg, PacketClientMsg, PacketClientMsgProtobuf, PacketMsg};
use crate::error::SteamError;
use crate::networking::steam3::envelope_encrypted_connection::EnvelopeEncryptedConnection;
use crate::networking::steam3::i_connection::{Connection, ConnectionEvent};
use crate::networking::steam3::protocol_type::ProtocolTypes;
use crate::networking::steam3::tcp_connection::TcpConnection;
use crate::networking::steam3::udp_connection::UdpConnection;
use crate::networking::steam3::web_socket_connection::WebSocketConnection;
use crate::networking::steam3::web_socket_context::ReqwestWebSocketFactory;
use crate::steam::discovery::server_record::{EndPoint, ServerRecord};
use crate::steam::discovery::smart_cm_server_list::{ServerQuality, SmartCMServerList};
use crate::steam::steam_client::configuration::steam_configuration::{
    HttpClientPurpose, SteamConfiguration,
};
use crate::types::job_id::JobID;
use crate::types::steam_id::SteamID;
use crate::util::debug_log::{format_with_args, DebugLog};
use crate::util::debug_network_listener::IDebugNetworkListener;
use crate::util::net_helpers::NetHelpers;
use steamkit_protos::steam::{
    CMsgClientHeartBeat, CMsgClientHello, CMsgClientLoggedOff, CMsgClientLogonResponse,
    CMsgClientSessionToken, CMsgProtoBufHeader,
};

/// The protocol version sent in `ClientHello` (same value as
/// `MsgClientLogon::CURRENT_PROTOCOL`).
pub const CURRENT_PROTOCOL: u32 = 65581;

/// The bit that marks a message as protobuf-backed.
const PROTO_MASK: u32 = 0x8000_0000;

/// The size of the extended client message header.
const EXTENDED_HEADER_SIZE: usize = 36;

/// The offset of the SteamID inside the extended client message header.
const EXTENDED_HEADER_STEAM_ID_OFFSET: usize = 24;

/// The offset of the session id inside the extended client message header.
const EXTENDED_HEADER_SESSION_ID_OFFSET: usize = 32;

/// Receives the messages and lifecycle events of a [`CMClient`].
#[async_trait]
pub trait ClientMsgDispatcher: Send + Sync {
    /// Handles a received client message.
    /// Returning `false` drops the connection.
    async fn on_client_msg_received(&self, client: &CMClient, packet: &dyn IPacketMsg) -> bool;

    /// Called once the client is securely connected.
    async fn on_client_connected(&self, client: &CMClient);

    /// Called when the connection is gone.
    async fn on_client_disconnected(&self, client: &CMClient, user_initiated: bool);
}

/// Creates the connection for a given protocol selection. Set it with
/// [`CMClient::set_connection_factory`].
type ConnectionFactory = Arc<
    dyn Fn(&CMClient, &ServerRecord, ProtocolTypes) -> Result<Arc<dyn Connection>, SteamError>
        + Send
        + Sync,
>;

/// The default connection factory: WebSocket first, then TCP, then UDP, the
/// same order SteamKit2's `CreateConnection` uses.
fn default_connection_factory(
    client: &CMClient,
    record: &ServerRecord,
    protocol: ProtocolTypes,
) -> Result<Arc<dyn Connection>, SteamError> {
    let universe = client.universe();
    let debug_network_listener = client.debug_network_listener();

    if protocol.has(ProtocolTypes::WEB_SOCKET) {
        let http_client =
            (client.configuration().http_client_factory())(HttpClientPurpose::CMWebSocket);

        return Ok(Arc::new(WebSocketConnection::new_for_host(
            Arc::new(ReqwestWebSocketFactory::new(http_client)),
            record.get_host(),
        )));
    }

    if protocol.has(ProtocolTypes::TCP) {
        return Ok(Arc::new(
            EnvelopeEncryptedConnection::with_debug_network_listener(
                Arc::new(TcpConnection::new()),
                universe,
                debug_network_listener,
            ),
        ));
    }

    if protocol.has(ProtocolTypes::UDP) {
        return Ok(Arc::new(
            EnvelopeEncryptedConnection::with_debug_network_listener(
                Arc::new(UdpConnection::new()),
                universe,
                debug_network_listener,
            ),
        ));
    }

    Err(SteamError::InvalidArgument(
        "Protocol bitmask has no supported protocols set.".to_owned(),
    ))
}

/// The background task that periodically sends the heartbeat message.
struct HeartBeat {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// Marks a `connect` as in progress until it is dropped, so a second `connect`
/// is rejected instead of racing the first.
pub(crate) struct ConnectReservation {
    client: Arc<CMClient>,
}

impl Drop for ConnectReservation {
    fn drop(&mut self) {
        self.client.connecting.store(false, Ordering::SeqCst);
    }
}

/// Identifies the executor context holding a teardown guard: the task for
/// spawned tasks, or the thread for futures driven directly by `block_on`
/// (which have no task id). A re-entrant `connect` from inside
/// `on_client_disconnected` always runs in the same context as the guard.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TeardownOwner {
    Task(tokio::task::Id),
    Thread(std::thread::ThreadId),
}

fn current_teardown_owner() -> TeardownOwner {
    match tokio::task::try_id() {
        Some(task) => TeardownOwner::Task(task),
        None => TeardownOwner::Thread(std::thread::current().id()),
    }
}

/// Unregisters a claimed teardown from [`CMClient::teardowns_in_flight`] once
/// it has finished announcing its disconnect. `owner` is the context running
/// the teardown, so a re-entrant `connect` from inside
/// `on_client_disconnected` doesn't wait for its own guard.
struct TeardownGuard<'a> {
    client: &'a CMClient,
    owner: TeardownOwner,
}

impl Drop for TeardownGuard<'_> {
    fn drop(&mut self) {
        {
            let mut owners = self.client.teardown_owners.lock();
            if let Some(count) = owners.get_mut(&self.owner) {
                *count -= 1;
                if *count == 0 {
                    owners.remove(&self.owner);
                }
            }
        }
        self.client
            .teardowns_in_flight
            .fetch_sub(1, Ordering::SeqCst);
        // Wake waiters on every drop: a waiter that holds its own guard is
        // waiting for the other owners to reach zero, not for the total.
        self.client.teardown_finished.notify_waiters();
    }
}

/// The base client that handles the connection to a CM server. Use it through
/// [`SteamClient`](crate::steam::steam_client::steam_client::SteamClient).
pub struct CMClient {
    configuration: Arc<SteamConfiguration>,
    id: String,
    servers: Arc<SmartCMServerList>,
    dispatcher: Arc<dyn ClientMsgDispatcher>,
    connection_factory: RwLock<Option<ConnectionFactory>>,
    connection: RwLock<Option<Arc<dyn Connection>>>,
    connection_cancellation: RwLock<Option<CancellationToken>>,
    outbound: RwLock<Option<mpsc::UnboundedSender<Bytes>>>,
    expect_disconnection: AtomicBool,
    disconnect_requested: AtomicBool,
    /// The record of the server the client is connected to, used to mark it
    /// good or bad. Kept because an unresolved record has no address.
    current_record: RwLock<Option<ServerRecord>>,
    /// Bumped by every `connect`. A dispatch loop serves one generation and
    /// only touches the client's state while it's current.
    generation: AtomicU64,
    /// The latest generation whose disconnect has been announced, so each
    /// session announces it exactly once.
    announced_generation: AtomicU64,
    /// Claimed teardowns that have not finished announcing their disconnect.
    teardowns_in_flight: AtomicUsize,
    /// In-flight teardown guards per owning task or thread.
    teardown_owners: Mutex<HashMap<TeardownOwner, usize>>,
    /// Notified when a claimed teardown finishes.
    teardown_finished: tokio::sync::Notify,
    /// Set while a `connect` is running; see [`CMClient::reserve_connect`].
    connecting: AtomicBool,
    is_connected: AtomicBool,
    connected_handled: AtomicBool,
    /// Set when a `ClientLogon` or `ClientLogonGameServer` is sent; a logon
    /// response is only accepted while this is set so a hostile CM can't
    /// install a session unprompted.
    logon_pending: AtomicBool,
    /// `ClientLoggedOff` bookkeeping for the current session generation.
    logoff: Mutex<LogoffState>,
    /// The session token and its one-shot acceptance/callback state.
    session_token: Mutex<SessionTokenState>,
    /// `ClientServerUnavailable` bookkeeping for the current generation.
    server_unavailable: Mutex<ServerUnavailableState>,
    cell_id: RwLock<Option<u32>>,
    session_id: RwLock<Option<i32>>,
    steam_id: RwLock<Option<SteamID>>,
    public_ip: RwLock<Option<IpAddr>>,
    ip_country_code: RwLock<Option<String>>,
    user_country_code: RwLock<Option<String>>,
    debug_network_listener: RwLock<Option<Arc<dyn IDebugNetworkListener>>>,
    heart_beat: RwLock<Option<HeartBeat>>,
}

/// The logoff bookkeeping of one session generation. The generation tag keeps
/// a superseded dispatch loop from clobbering a newer session's state.
#[derive(Default)]
struct LogoffState {
    /// The session generation this state belongs to.
    generation: u64,
    /// A `ClientLoggedOff` was already handled for `generation`.
    handled: bool,
    /// The deferred logoff disconnect has not run yet.
    pending: bool,
}

/// How `handle_logged_off` wants the dispatch pipeline to continue.
enum LogoffOutcome {
    /// The logoff was recorded; let the handlers see it before the deferred
    /// disconnect runs.
    Accepted,
    /// An unsolicited logoff without a logon; drop the packet and keep the
    /// connection alive.
    Ignored,
    /// A duplicate or stale logoff; stop dispatching this session.
    Stop,
}

/// `ClientServerUnavailable` notices already accepted for a generation.
#[derive(Default)]
struct ServerUnavailableState {
    generation: u64,
    accepted: u8,
}

/// Session-token state, updated and reset as one unit.
#[derive(Default)]
struct SessionTokenState {
    token: u64,
    accepted: bool,
    callback_pending: bool,
}

/// A connection plus its event stream. The dispatch loop owns this so it can
/// swap it out when the server asks us to move.
struct ConnectionSession {
    connection: Arc<dyn Connection>,
    /// The connection's events, in order, none dropped.
    events: mpsc::Receiver<ConnectionEvent>,
}

/// A parsed view of a packet inside a `Multi` body. It borrows the body bytes
/// instead of copying each sub-message into a new `Vec`.
struct BorrowedPacketMsg<'a> {
    data: &'a [u8],
    msg_type: EMsg,
    is_proto: bool,
    target_job_id: JobID,
    source_job_id: JobID,
}

impl IPacketMsg for BorrowedPacketMsg<'_> {
    fn is_proto(&self) -> bool {
        self.is_proto
    }

    fn msg_type(&self) -> EMsg {
        self.msg_type
    }

    fn target_job_id(&self) -> JobID {
        self.target_job_id
    }

    fn source_job_id(&self) -> JobID {
        self.source_job_id
    }

    fn get_data(&self) -> &[u8] {
        self.data
    }
}

impl fmt::Debug for CMClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CMClient")
            .field("id", &self.id)
            .field("is_connected", &self.is_connected.load(Ordering::SeqCst))
            .field("session_id", &*self.session_id.read())
            .field("steam_id", &*self.steam_id.read())
            .field("cell_id", &*self.cell_id.read())
            .finish()
    }
}

impl CMClient {
    /// Creates a client with the given configuration. The identifier must not
    /// be empty (the [`SteamClient`](crate::steam::steam_client::steam_client::SteamClient)
    /// constructors check this).
    pub fn new(
        configuration: Arc<SteamConfiguration>,
        identifier: &str,
        dispatcher: Arc<dyn ClientMsgDispatcher>,
    ) -> CMClient {
        let servers = configuration.server_list().clone();

        CMClient {
            configuration,
            id: identifier.to_owned(),
            servers,
            dispatcher,
            connection_factory: RwLock::new(None),
            connection: RwLock::new(None),
            current_record: RwLock::new(None),
            connection_cancellation: RwLock::new(None),
            outbound: RwLock::new(None),
            expect_disconnection: AtomicBool::new(false),
            disconnect_requested: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            announced_generation: AtomicU64::new(0),
            teardowns_in_flight: AtomicUsize::new(0),
            teardown_owners: Mutex::new(HashMap::new()),
            teardown_finished: tokio::sync::Notify::new(),
            connecting: AtomicBool::new(false),
            is_connected: AtomicBool::new(false),
            connected_handled: AtomicBool::new(false),
            logon_pending: AtomicBool::new(false),
            logoff: Mutex::new(LogoffState::default()),
            session_token: Mutex::new(SessionTokenState::default()),
            server_unavailable: Mutex::new(ServerUnavailableState::default()),
            cell_id: RwLock::new(None),
            session_id: RwLock::new(None),
            steam_id: RwLock::new(None),
            public_ip: RwLock::new(None),
            ip_country_code: RwLock::new(None),
            user_country_code: RwLock::new(None),
            debug_network_listener: RwLock::new(None),
            heart_beat: RwLock::new(None),
        }
    }

    /// The configuration for this client.
    pub fn configuration(&self) -> &Arc<SteamConfiguration> {
        &self.configuration
    }

    /// A unique identifier for this client.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The list of CM servers.
    pub fn servers(&self) -> &Arc<SmartCMServerList> {
        &self.servers
    }

    /// The local IP of the connection.
    pub fn local_ip(&self) -> Option<IpAddr> {
        self.connection
            .read()
            .as_ref()
            .and_then(|connection| connection.local_ip())
    }

    /// The endpoint we're connected to, including the host name when the
    /// server record was a host name.
    pub fn current_end_point(&self) -> Option<EndPoint> {
        self.connection.read().as_ref()?;

        self.current_record
            .read()
            .as_ref()
            .map(|record| record.endpoint().clone())
    }

    /// Our public IP address, known after a successful logon.
    pub fn public_ip(&self) -> Option<IpAddr> {
        *self.public_ip.read()
    }

    /// The country code of our public IP, according to Steam.
    pub fn ip_country_code(&self) -> Option<String> {
        self.ip_country_code.read().clone()
    }

    /// The country code of the account.
    pub fn user_country_code(&self) -> Option<String> {
        self.user_country_code.read().clone()
    }

    /// The universe of this client.
    pub fn universe(&self) -> crate::base::generated::steam_language::EUniverse {
        self.configuration.universe()
    }

    /// Whether we're connected to a CM server.
    pub fn is_connected(&self) -> bool {
        self.is_connected.load(Ordering::SeqCst)
    }

    /// The session token assigned by the server.
    pub fn session_token(&self) -> u64 {
        self.session_token.lock().token
    }

    /// Consumes the pending `SessionTokenCallback` permission for the one
    /// accepted token of the session.
    pub(crate) fn take_session_token_callback(&self) -> bool {
        let mut state = self.session_token.lock();
        let pending = state.callback_pending;
        state.callback_pending = false;
        pending
    }

    /// The cell id Steam recommends for this client.
    pub fn cell_id(&self) -> Option<u32> {
        *self.cell_id.read()
    }

    /// The session id.
    pub fn session_id(&self) -> Option<i32> {
        *self.session_id.read()
    }

    /// The SteamID.
    pub fn steam_id(&self) -> Option<SteamID> {
        *self.steam_id.read()
    }

    /// The timeout for connecting to a CM server.
    pub fn connection_timeout(&self) -> Duration {
        self.configuration.connection_timeout()
    }

    /// The debug network listener, if any.
    pub fn debug_network_listener(&self) -> Option<Arc<dyn IDebugNetworkListener>> {
        self.debug_network_listener.read().clone()
    }

    /// Sets the debug network listener.
    pub fn set_debug_network_listener(&self, listener: Option<Arc<dyn IDebugNetworkListener>>) {
        *self.debug_network_listener.write() = listener;
    }

    /// Whether the server is about to close the connection on purpose (e.g. after a log off).
    pub fn expect_disconnection(&self) -> bool {
        self.expect_disconnection.load(Ordering::SeqCst)
    }

    /// Sets whether the server is about to close the connection on purpose.
    pub fn set_expect_disconnection(&self, expect: bool) {
        self.expect_disconnection.store(expect, Ordering::SeqCst);
    }

    /// Asks the client to drop the connection. Kept for API compatibility: a
    /// pending request is taken and acted on by the dispatcher the next time a
    /// packet is received.
    pub fn request_disconnect(&self) {
        self.disconnect_requested.store(true, Ordering::SeqCst);
    }

    /// Takes the pending disconnect request.
    pub fn take_disconnect_request(&self) -> bool {
        self.disconnect_requested.swap(false, Ordering::SeqCst)
    }

    /// Writes a line to the debug log under `<client id>/<category>`, and emits
    /// a `tracing` event too.
    pub fn log_debug(&self, category: &str, message: &str) {
        let full_category = format!("{}/{}", self.id, category);

        tracing::debug!(client = %self.id, category = %full_category, "{}", message);

        DebugLog::write_line(&full_category, message);
    }

    /// Writes a line to the debug log, filling `{0}`, `{1}`, ... in `message`
    /// from `args`, like the C# `LogDebug(category, message, params object[])`.
    pub fn log_debug_args(&self, category: &str, message: &str, args: &[&str]) {
        self.log_debug(category, &format_with_args(message, args));
    }

    /// Reserves the client's single in-flight `connect` slot. `None` while
    /// another `connect` has not returned yet.
    pub(crate) fn reserve_connect(self: &Arc<Self>) -> Option<ConnectReservation> {
        self.connecting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| ConnectReservation {
                client: Arc::clone(self),
            })
    }

    /// Connects to a CM server; if `cm_server` is `None`, the next one from the
    /// server list is used.
    ///
    /// Any disconnect is reported, and it's up to you to call this again.
    /// Fails with [`SteamError::InvalidArgument`] while another `connect` is
    /// still in progress.
    pub async fn connect(
        self: &Arc<Self>,
        cm_server: Option<ServerRecord>,
    ) -> Result<(), SteamError> {
        let Some(reservation) = self.reserve_connect() else {
            return Err(SteamError::InvalidArgument(
                "a connection is already in progress".to_owned(),
            ));
        };

        self.connect_reserved(reservation, cm_server).await
    }

    /// Runs a `connect` while holding its [`ConnectReservation`]. Every error
    /// return after the generation was created announces that generation's
    /// disconnect exactly once (this call, or whoever claimed it first).
    pub(crate) async fn connect_reserved(
        self: &Arc<Self>,
        reservation: ConnectReservation,
        cm_server: Option<ServerRecord>,
    ) -> Result<(), SteamError> {
        self.disconnect_with(true).await;
        // Let a teardown another task claimed for the old session finish
        // announcing before this session's generation replaces it.
        self.wait_for_teardowns().await;

        // A new session; never repeat an earlier session's logon on it.
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let cancellation = CancellationToken::new();
        let ready = {
            // Taken under the connection lock so a superseded generation's
            // deferred disconnect can't cancel this session's token, and so a
            // stale `connect` can't reset a newer session's state.
            let _connection = self.connection.write();
            let ready = self.generation.load(Ordering::SeqCst) == generation
                && self.announced_generation.load(Ordering::SeqCst) < generation;
            if ready {
                *self.connection_cancellation.write() = Some(cancellation.clone());
                self.is_connected.store(false, Ordering::SeqCst);
                self.expect_disconnection.store(false, Ordering::SeqCst);
                self.connected_handled.store(false, Ordering::SeqCst);
                self.logon_pending.store(false, Ordering::SeqCst);
                self.reset_logoff_state(generation);
                self.reset_server_unavailable_state(generation);
                self.reset_session_token_state();
            }
            ready
        };
        if !ready {
            // Superseded, or a concurrent `disconnect` already claimed this
            // generation. Release the connect slot before announcing so a task
            // woken by the callback can retry `connect` right away.
            drop(reservation);
            self.announce_failed_connect(generation).await;
            return Err(SteamError::Cancelled);
        }

        let record = match cm_server {
            Some(record) => Some(record),
            None => match self
                .servers
                .get_next_server_candidate_async(self.configuration.protocol_types())
                .await
            {
                Ok(record) => record,
                Err(error) => {
                    drop(reservation);
                    self.announce_failed_connect(generation).await;
                    return Err(error);
                }
            },
        };

        let Some(record) = record else {
            self.log_debug("CMClient", "Server record task returned no result.");
            drop(reservation);
            self.announce_failed_connect(generation).await;
            return Err(SteamError::Connection(
                "no server candidate is available".to_owned(),
            ));
        };

        let record_stored = {
            // Taken under the connection lock so a teardown of a superseded
            // session can't read or mark this record in between, and a newer
            // `connect` can't have its record overwritten.
            let _connection = self.connection.write();
            if self.generation.load(Ordering::SeqCst) == generation
                && self.announced_generation.load(Ordering::SeqCst) < generation
            {
                *self.current_record.write() = Some(record.clone());
                true
            } else {
                false
            }
        };
        if !record_stored {
            drop(reservation);
            self.announce_failed_connect(generation).await;
            return Err(SteamError::Cancelled);
        }

        // A record created without an address is resolved here, at connect time,
        // the way C# hands an unresolved DnsEndPoint to the connection.
        let end_point = match record.end_point() {
            Some(end_point) => end_point,
            None => match crate::steam::discovery::server_record::resolve_host(
                &record.get_host(),
                record.get_port(),
            )
            .await
            {
                Ok(end_point) => end_point,
                Err(error) => {
                    drop(reservation);
                    self.announce_failed_connect(generation).await;
                    return Err(error);
                }
            },
        };

        let session = match self.open_session(record, generation).await {
            Ok(session) => session,
            Err(error) => {
                drop(reservation);
                self.announce_failed_connect(generation).await;
                return Err(error);
            }
        };
        let connect_target = session.connection.clone();

        let this = Arc::clone(self);
        let task_cancellation = cancellation.clone();
        tokio::spawn(async move {
            this.dispatch_loop(session, task_cancellation, generation)
                .await;
        });

        if let Err(error) = connect_target
            .connect(end_point, self.connection_timeout())
            .await
        {
            self.log_debug(
                "CMClient",
                &format!(
                    "Unhandled exception when attempting to connect to Steam: {}",
                    error
                ),
            );
            // The dispatch loop has nothing to serve. Some transports also raise
            // `Disconnected` for a failed attempt; the generation check in
            // `end_session` makes sure the failure is announced once and doesn't
            // start a move to another server.
            drop(reservation);
            cancellation.cancel();
            self.end_session(generation, &connect_target, false).await;
            // Covers a superseded generation whose `end_session` returned
            // early; a no-op when the announcement was already claimed.
            self.announce_failed_connect(generation).await;
            return Err(error);
        }

        let ready = {
            // Held so a concurrent `connect` can't install a newer session while
            // this one is being checked, and so our connection can be removed
            // when a newer `connect` bumped the generation without taking it.
            let mut slot = self.connection.write();
            let ready = self.generation.load(Ordering::SeqCst) == generation
                && self.announced_generation.load(Ordering::SeqCst) < generation;
            if !ready
                && slot
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &connect_target))
            {
                *slot = None;
                *self.outbound.write() = None;
            }
            ready
        };
        if !ready {
            // A concurrent `disconnect`/`connect` tore this session down while
            // the transport was connecting. The transport's earlier disconnect
            // may have been a no-op mid-connect, so close it again now that
            // `connect` has returned.
            drop(reservation);
            cancellation.cancel();
            connect_target.disconnect(false).await;
            self.announce_failed_connect(generation).await;
            return Err(SteamError::Cancelled);
        }

        Ok(())
    }

    /// Disconnects. Counts as user-initiated.
    pub async fn disconnect(&self) {
        self.disconnect_with(true).await;
    }

    /// Disconnects, saying whether it was user-initiated.
    pub async fn disconnect_with(&self, user_initiated: bool) {
        self.disconnect_internal(user_initiated, None).await;
    }

    /// Closes the session of `generation` after `ClientLoggedOff` has been
    /// dispatched. The logoff's CM-quality decision was already applied in
    /// `handle_logged_off`, so the teardown is told not to mark again. A
    /// superseded `generation` is left alone.
    async fn disconnect_after_logoff(&self, generation: u64) {
        self.disconnect_for_generation(Some(generation), false, Some(false))
            .await;
    }

    async fn disconnect_internal(&self, user_initiated: bool, mark_bad: Option<bool>) {
        self.disconnect_for_generation(None, user_initiated, mark_bad)
            .await;
    }

    /// Disconnects the session of `scoped_generation`, or the current session
    /// when it is `None`. A superseded `scoped_generation` is left alone.
    async fn disconnect_for_generation(
        &self,
        scoped_generation: Option<u64>,
        mut user_initiated: bool,
        mut mark_bad: Option<bool>,
    ) {
        let (generation, connection, teardown, logoff, expect_disconnection) = {
            let mut slot = self.connection.write();
            let generation = match scoped_generation {
                Some(generation) => {
                    if self.generation.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    generation
                }
                None => self.generation.load(Ordering::SeqCst),
            };

            self.stop_heart_beat();

            // Cancel the dispatch loop first so it never acts on the
            // `Disconnected` event this raises.
            if let Some(cancellation) = self.connection_cancellation.write().take() {
                cancellation.cancel();
            }

            // Dropping the outbound queue stops the writer task.
            *self.outbound.write() = None;

            let connection = slot.take();
            let expect_disconnection = self.expect_disconnection.load(Ordering::SeqCst);
            // Claim and register the teardown under the lock, before the
            // `disconnect` await, so a concurrent `connect` either sees the
            // claim or waits for the announcement.
            let teardown = self.claim_teardown_locked(generation);
            let logoff = teardown.is_some() && self.take_pending_logoff(generation);
            (
                generation,
                connection,
                teardown,
                logoff,
                expect_disconnection,
            )
        };

        if logoff {
            // This teardown is the deferred `ClientLoggedOff` disconnect,
            // whoever runs it: report it as server-initiated and don't penalize
            // the CM again (the logoff already did, if it asked us to move).
            user_initiated = false;
            mark_bad = Some(false);
        }

        // Alive until the transport is closed too, so a concurrent `connect`
        // still waits for the whole teardown.
        let _teardown = teardown;

        // The connection can be missing while we're moving to another server;
        // the session is still live, so announce its end here. The announcement
        // runs before the transport close so cancelling this future during a
        // slow `connection.disconnect` can't lose the state reset or callback.
        if _teardown.is_some() {
            self.teardown(
                generation,
                connection.as_ref(),
                user_initiated,
                expect_disconnection,
                mark_bad,
            )
            .await;
        }

        if let Some(connection) = &connection {
            connection.disconnect(user_initiated).await;
        }
    }

    /// Creates a connection to the given server and starts its writer task.
    ///
    /// The dispatch loop isn't started here; it owns the session so it can
    /// replace it when the server asks us to move. The connection is only
    /// installed while `generation` is current, so a superseded session can't
    /// install its connection over the new one.
    async fn open_session(
        self: &Arc<Self>,
        record: ServerRecord,
        generation: u64,
    ) -> Result<ConnectionSession, SteamError> {
        let protocol = ProtocolTypes(
            record.protocol_types().raw() & self.configuration.protocol_types().raw(),
        );

        let factory = self.connection_factory.read().clone();
        let connection = match factory {
            Some(factory) => factory(self, &record, protocol)?,
            None => default_connection_factory(self, &record, protocol)?,
        };

        // Subscribe to events before starting the connection so none are missed.
        let events = connection.events();

        // The outbound queue keeps messages in order even though `send` is sync.
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<Bytes>();

        {
            let mut slot = self.connection.write();
            if self.generation.load(Ordering::SeqCst) != generation
                || self.announced_generation.load(Ordering::SeqCst) >= generation
            {
                // Superseded, or a concurrent `disconnect` already claimed this
                // generation's announcement.
                return Err(SteamError::Cancelled);
            }
            *slot = Some(connection.clone());
            *self.outbound.write() = Some(outbound_tx);
        }

        let writer_connection = connection.clone();
        tokio::spawn(async move {
            while let Some(bytes) = outbound_rx.recv().await {
                if let Err(error) = writer_connection.send(bytes).await {
                    tracing::debug!(%error, "failed to send a message to Steam");
                }
            }
        });

        Ok(ConnectionSession { connection, events })
    }

    /// Claims the right to announce the disconnect of `generation`. Returns
    /// `true` exactly once per generation, so the dispatch loop and a concurrent
    /// `disconnect` don't both announce it.
    fn claim_disconnect_announcement(&self, generation: u64) -> bool {
        self.announced_generation
            .fetch_max(generation, Ordering::SeqCst)
            < generation
    }

    /// Claims the announcement of `generation` and registers the teardown as in
    /// flight until the returned guard is dropped, after
    /// `on_client_disconnected` has returned.
    ///
    /// Callers must hold the connection lock: `connect`'s `disconnect_with` +
    /// `wait_for_teardowns` takes the same lock, so a claim can't be observed
    /// without its registration.
    fn claim_teardown_locked(&self, generation: u64) -> Option<TeardownGuard<'_>> {
        if !self.claim_disconnect_announcement(generation) {
            return None;
        }
        let owner = current_teardown_owner();
        *self.teardown_owners.lock().entry(owner).or_insert(0) += 1;
        self.teardowns_in_flight.fetch_add(1, Ordering::SeqCst);
        Some(TeardownGuard {
            client: self,
            owner,
        })
    }

    /// Waits until no claimed teardown is still announcing a disconnect, so a
    /// new session can't be installed under a stale `DisconnectedCallback`.
    ///
    /// Teardowns owned by the calling task are ignored: a dispatcher that calls
    /// [`CMClient::connect`] from inside `on_client_disconnected` would
    /// otherwise wait for its own callback to return.
    async fn wait_for_teardowns(&self) {
        let own_context = current_teardown_owner();
        loop {
            let notified = self.teardown_finished.notified();
            tokio::pin!(notified);
            // Register before checking the counters so a completion between
            // the check and the await can't be missed.
            notified.as_mut().enable();
            let own = self
                .teardown_owners
                .lock()
                .get(&own_context)
                .copied()
                .unwrap_or(0);
            if self.teardowns_in_flight.load(Ordering::SeqCst) <= own {
                return;
            }
            notified.await;
        }
    }

    /// Announces the disconnect of a failed `connect` unless that generation
    /// was already announced (e.g. by a concurrent `disconnect`).
    async fn announce_failed_connect(&self, generation: u64) {
        let teardown = {
            // Taking the connection lock serializes the claim + registration
            // against `connect`'s `disconnect_with` + `wait_for_teardowns`.
            let _slot = self.connection.write();
            self.claim_teardown_locked(generation)
        };
        if teardown.is_some() {
            self.on_client_disconnected(false).await;
        }
    }

    /// Resets the logoff bookkeeping for a new session generation. An older
    /// generation can't wipe a newer session's state.
    fn reset_logoff_state(&self, generation: u64) {
        let mut state = self.logoff.lock();
        if state.generation > generation {
            return;
        }
        *state = LogoffState {
            generation,
            ..LogoffState::default()
        };
    }

    /// Resets the per-connection `ClientServerUnavailable` notice count.
    fn reset_server_unavailable_state(&self, generation: u64) {
        let mut state = self.server_unavailable.lock();
        if state.generation > generation {
            return;
        }
        *state = ServerUnavailableState {
            generation,
            accepted: 0,
        };
    }

    /// Clears the session token and its one-shot callback state.
    fn reset_session_token_state(&self) {
        *self.session_token.lock() = SessionTokenState::default();
    }

    /// Whether a `ClientLoggedOff` was already handled in `generation`.
    fn logoff_already_handled(&self, generation: u64) -> bool {
        let state = self.logoff.lock();
        state.generation == generation && state.handled
    }

    /// Records the first `ClientLoggedOff` of `generation`. Returns `false` for
    /// a duplicate or a logoff belonging to a superseded generation.
    fn record_logoff(&self, generation: u64) -> bool {
        let mut state = self.logoff.lock();
        if state.generation > generation {
            return false;
        }
        if state.generation < generation {
            *state = LogoffState {
                generation,
                ..LogoffState::default()
            };
        }
        if state.handled {
            return false;
        }
        state.handled = true;
        state.pending = true;
        true
    }

    /// Whether a `ClientLoggedOff` of `generation` is waiting for its deferred
    /// disconnect.
    fn logoff_pending(&self, generation: u64) -> bool {
        let state = self.logoff.lock();
        state.generation == generation && state.pending
    }

    /// Takes the deferred logoff disconnect of `generation`, if it is pending.
    fn take_pending_logoff(&self, generation: u64) -> bool {
        let mut state = self.logoff.lock();
        if state.generation != generation || !state.pending {
            return false;
        }
        state.pending = false;
        true
    }

    /// Ends the session of the dispatch loop serving `generation` and announces
    /// the disconnect, unless that already happened.
    ///
    /// The client's connection is only removed while `generation` is current;
    /// a dispatch loop superseded by a later `connect` must not tear down the
    /// newer session.
    async fn end_session(
        &self,
        generation: u64,
        connection: &Arc<dyn Connection>,
        user_initiated: bool,
    ) {
        let (current, teardown, logoff, expect_disconnection) = {
            let mut slot = self.connection.write();
            if self.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let current = slot.take();
            *self.outbound.write() = None;
            let expect_disconnection = self.expect_disconnection.load(Ordering::SeqCst);
            let teardown = self.claim_teardown_locked(generation);
            let logoff = teardown.is_some() && self.take_pending_logoff(generation);
            (current, teardown, logoff, expect_disconnection)
        };

        let Some(_teardown) = teardown else {
            return;
        };

        let (user_initiated, mark_bad) = if logoff {
            // A pending `ClientLoggedOff` owns the teardown: it is reported as
            // server-initiated and the CM-quality decision was already applied.
            (false, Some(false))
        } else {
            (user_initiated, None)
        };

        let connection = current.unwrap_or_else(|| connection.clone());
        self.teardown(
            generation,
            Some(&connection),
            user_initiated,
            expect_disconnection,
            mark_bad,
        )
        .await;
    }

    /// Sends a client message, filling in our session id and SteamID.
    ///
    /// The message is taken by shared reference, so the session id and SteamID
    /// are written into the serialized bytes rather than into `msg`.
    pub fn send(&self, msg: &dyn IClientMsg) -> Result<(), SteamError> {
        let serialized = self.serialize_message(msg);

        self.log_debug("CMClient", &format!("CM: --> {:?}", msg.msg_type()));

        if let Some(listener) = self.debug_network_listener.read().clone() {
            listener.on_outgoing_network_message(msg.msg_type(), &serialized);
        }

        let is_logon = matches!(
            msg.msg_type(),
            EMsg::ClientLogon | EMsg::ClientLogonGameServer
        );

        let outbound = self.outbound.read().clone();
        let Some(outbound) = outbound else {
            return Err(SteamError::Connection(
                "the client is not connected to Steam".to_owned(),
            ));
        };

        // Arm before queuing so a fast response can't beat the flag. Steam
        // answers both logon requests with a `ClientLogOnResponse`.
        if is_logon {
            // A new logon attempt starts a new session-token acceptance cycle.
            self.reset_session_token_state();
            self.logon_pending.store(true, Ordering::SeqCst);
        }

        let result = outbound.send(Bytes::from(serialized)).map_err(|_| {
            SteamError::Connection("the connection to Steam has been closed".to_owned())
        });

        if result.is_err() && is_logon {
            self.logon_pending.store(false, Ordering::SeqCst);
        }

        result
    }

    /// Serializes a message and fills in our session id and SteamID.
    fn serialize_message(&self, msg: &dyn IClientMsg) -> Vec<u8> {
        let session_id = *self.session_id.read();
        let steam_id = *self.steam_id.read();

        if session_id.is_none() && steam_id.is_none() {
            return msg.serialize();
        }

        stamp_identity(msg, msg.serialize(), session_id, steam_id)
    }

    /// Called once the client is securely connected.
    pub async fn on_client_connected(&self) {
        let mut request = ClientMsgProtobuf::<CMsgClientHello>::new(EMsg::ClientHello);
        request.body_mut().protocol_version = Some(CURRENT_PROTOCOL);

        let _ = self.send(&request);

        self.dispatcher.on_client_connected(self).await;
    }

    /// Called when the connection is gone.
    pub async fn on_client_disconnected(&self, user_initiated: bool) {
        self.dispatcher
            .on_client_disconnected(self, user_initiated)
            .await;
    }

    /// Parses a raw payload into a packet. Returns `None` if it can't be parsed.
    pub fn get_packet_msg(&self, data: Vec<u8>) -> Option<Box<dyn IPacketMsg>> {
        if data.len() < 4 {
            self.log_debug(
                "CMClient",
                &format!(
                    "PacketMsg too small to contain a message, was only {} bytes. Message: 0x{}",
                    data.len(),
                    hex::encode(&data)
                ),
            );
            return None;
        }

        let raw = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let e_msg = EMsg::from_value((raw & !PROTO_MASK) as i32).unwrap_or(EMsg::Invalid);

        match e_msg {
            // These are always plain `MsgHdr` messages.
            EMsg::ChannelEncryptRequest
            | EMsg::ChannelEncryptResponse
            | EMsg::ChannelEncryptResult => {
                return match PacketMsg::new(e_msg, data) {
                    Ok(packet) => Some(Box::new(packet) as Box<dyn IPacketMsg>),
                    Err(error) => {
                        self.log_debug(
                            "CMClient",
                            &format!("Exception deserializing emsg {}: {}", e_msg.value(), error),
                        );
                        None
                    }
                };
            }
            _ => {}
        }

        let result = if raw & PROTO_MASK != 0 {
            PacketClientMsgProtobuf::new(e_msg, data)
                .map(|packet| Box::new(packet) as Box<dyn IPacketMsg>)
        } else {
            PacketClientMsg::new(e_msg, data).map(|packet| Box::new(packet) as Box<dyn IPacketMsg>)
        };

        match result {
            Ok(packet) => Some(packet),
            Err(error) => {
                self.log_debug(
                    "CMClient",
                    &format!(
                        "Exception deserializing emsg {} ({}): {}",
                        e_msg.value(),
                        raw & PROTO_MASK != 0,
                        error
                    ),
                );
                None
            }
        }
    }

    /// Runs the inbound dispatch loop for a connection.
    async fn dispatch_loop(
        self: Arc<Self>,
        mut session: ConnectionSession,
        cancellation: CancellationToken,
        generation: u64,
    ) {
        loop {
            // `biased`: once we've been disconnected, nothing else still queued
            // may be acted on.
            let event = tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                event = session.events.recv() => event,
            };

            match event {
                Some(ConnectionEvent::NetMsgReceived(args)) => {
                    let packet = self.get_packet_msg(args.data);
                    let Some(packet) = packet else {
                        // The scoped disconnect only tears down this loop's own
                        // session, never a newer one installed by `connect`.
                        self.dispatch_client_msg(None, 0, generation).await;
                        break;
                    };

                    self.log_debug("CMClient", &format!("CM: <-- {:?}", packet.msg_type()));

                    if !self
                        .dispatch_client_msg(Some(packet.as_ref()), 0, generation)
                        .await
                    {
                        break;
                    }
                }
                Some(ConnectionEvent::Connected) => {
                    self.handle_connected(&session.connection, generation).await;
                }
                Some(ConnectionEvent::Disconnected(args)) => {
                    self.end_session(generation, &session.connection, args.user_initiated)
                        .await;
                    break;
                }
                None => {
                    // The connection went away without a disconnect event.
                    self.end_session(generation, &session.connection, false)
                        .await;
                    break;
                }
            }
        }
    }

    /// Handles the connection's `Connected` event.
    async fn handle_connected(&self, connection: &Arc<dyn Connection>, generation: u64) {
        {
            // Hold the connection lock across the check and the state changes so
            // a concurrent `connect`/`disconnect` can't tear this session down
            // in between.
            let _slot = self.connection.write();
            // A superseded or already-disconnected generation must not mark the
            // record good, set `is_connected` or announce its connection.
            if self.generation.load(Ordering::SeqCst) != generation
                || self.announced_generation.load(Ordering::SeqCst) >= generation
            {
                return;
            }

            if self.connected_handled.swap(true, Ordering::SeqCst) {
                return;
            }

            if let Some(record) = self.current_record.read().clone() {
                self.servers
                    .try_mark(&record, connection.protocol_types(), ServerQuality::Good);
            }

            self.is_connected.store(true, Ordering::SeqCst);
        }

        // A `disconnect`/`connect` may have claimed the generation while the
        // lock was released; don't announce a connection for a dead session.
        if self.generation.load(Ordering::SeqCst) != generation
            || self.announced_generation.load(Ordering::SeqCst) >= generation
        {
            return;
        }

        self.on_client_connected().await;

        // logon after the new server's hello.
    }

    /// Runs the dispatch pipeline for a received message: the base handling
    /// first, then the dispatcher.
    async fn dispatch_client_msg(
        self: &Arc<Self>,
        packet: Option<&dyn IPacketMsg>,
        multi_depth: u8,
        generation: u64,
    ) -> bool {
        let mut multi_budget = MAX_MULTI_UNZIPPED_SIZE;
        self.dispatch_client_msg_with_budget(packet, multi_depth, generation, &mut multi_budget)
            .await
    }

    async fn dispatch_client_msg_with_budget(
        self: &Arc<Self>,
        packet: Option<&dyn IPacketMsg>,
        multi_depth: u8,
        generation: u64,
        multi_budget: &mut usize,
    ) -> bool {
        // A dispatch loop superseded by a newer `connect` must not touch the
        // client's state, including the deferred logoff disconnect below.
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }

        let Some(packet) = packet else {
            self.log_debug(
                "CMClient",
                "Packet message failed to parse, shutting down connection",
            );
            self.disconnect_for_generation(Some(generation), false, None)
                .await;
            return false;
        };

        // Only the first `ClientLoggedOff` of a session reaches the handlers.
        // `LoggedOffCallback` is a lifecycle callback exempt from the queue cap,
        // so forwarding duplicates (e.g. packed into one Multi) would bypass it.
        let logged_off = packet.msg_type() == EMsg::ClientLoggedOff;
        if logged_off && self.logoff_already_handled(generation) {
            return false;
        }

        // Only a proto logon response to a logon we sent is legitimate. This
        // crate never sends a legacy non-proto logon, so non-proto responses
        // are dropped too: otherwise a hostile CM could forge a
        // `LoggedOnCallback` without ever having been asked to log on.
        let logon_response = packet.msg_type() == EMsg::ClientLogOnResponse;
        let accept_logon_response =
            logon_response && packet.is_proto() && self.logon_pending.load(Ordering::SeqCst);

        let mut drop_packet = false;
        if !self
            .on_client_msg_received(
                packet,
                multi_depth,
                generation,
                multi_budget,
                &mut drop_packet,
            )
            .await
        {
            return false;
        }

        if (logon_response && !accept_logon_response) || drop_packet {
            return true;
        }

        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }

        let keep_going = self.dispatcher.on_client_msg_received(self, packet).await;

        // The logoff disconnect waits until the handlers have seen
        // `ClientLoggedOff`, so `LoggedOffCallback` is queued before the
        // `DisconnectedCallback` posted by teardown. Returning `false` stops a
        // `Multi` from dispatching more packets on the torn-down session.
        if self.logoff_pending(generation) {
            self.disconnect_after_logoff(generation).await;
            return false;
        }

        if !keep_going {
            // A dispatcher failure (e.g. a handler error) drops only the
            // session the packet came from, so a superseded dispatch loop
            // can't tear down the newer connection.
            self.disconnect_for_generation(Some(generation), false, None)
                .await;
            return false;
        }

        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }

        keep_going
    }

    /// The base handling of a received message.
    async fn on_client_msg_received(
        self: &Arc<Self>,
        packet: &dyn IPacketMsg,
        multi_depth: u8,
        generation: u64,
        multi_budget: &mut usize,
        drop_packet: &mut bool,
    ) -> bool {
        // Multi messages are logged after they're unpacked.
        if packet.msg_type() != EMsg::Multi {
            if let Some(listener) = self.debug_network_listener.read().clone() {
                listener.on_incoming_network_message(packet.msg_type(), packet.get_data());
            }
        }

        match packet.msg_type() {
            EMsg::Multi => {
                return self
                    .handle_multi_with_budget(packet, multi_depth, generation, multi_budget)
                    .await
            }
            EMsg::ClientLogOnResponse => self.handle_logon_response(packet).await,
            EMsg::ClientLoggedOff => match self.handle_logged_off(packet, generation).await {
                LogoffOutcome::Accepted => {}
                LogoffOutcome::Ignored => *drop_packet = true,
                LogoffOutcome::Stop => return false,
            },
            EMsg::ClientServerUnavailable => {
                if self.handle_server_unavailable(packet, generation).await {
                    *drop_packet = true;
                } else {
                    return false;
                }
            }
            EMsg::ClientSessionToken => {
                if !self.handle_session_token(packet, generation).await {
                    *drop_packet = true;
                }
            }
            _ => {}
        }

        true
    }

    /// Unpacks a `Multi` message and dispatches the messages it carries.
    async fn handle_multi(
        self: &Arc<Self>,
        packet: &dyn IPacketMsg,
        multi_depth: u8,
        generation: u64,
    ) -> bool {
        let mut multi_budget = MAX_MULTI_UNZIPPED_SIZE;
        self.handle_multi_with_budget(packet, multi_depth, generation, &mut multi_budget)
            .await
    }

    async fn handle_multi_with_budget(
        self: &Arc<Self>,
        packet: &dyn IPacketMsg,
        multi_depth: u8,
        generation: u64,
        multi_budget: &mut usize,
    ) -> bool {
        // A hostile peer can nest Multis indefinitely and force each compressed
        // level to re-inflate its remaining body, so the depth must be bounded.
        if multi_depth >= MAX_MULTI_DEPTH {
            self.log_debug("CMClient", "HandleMulti nested too deeply; dropping batch");
            return true;
        }

        if !packet.is_proto() {
            self.log_debug("CMClient", "HandleMulti got non-proto MsgMulti!!");
            return true;
        }

        let Some((unzipped, payload)) = parse_multi_body(packet) else {
            self.log_debug("CMClient", "HandleMulti got malformed MsgMulti!!");
            return true;
        };

        let data: std::borrow::Cow<'_, [u8]> = if unzipped > 0 {
            // The peer chooses `size_unzipped`; never let it drive an
            // unbounded allocation behind the frame cap.
            let Some(expected_len) = checked_multi_size(unzipped) else {
                self.log_debug("CMClient", "HandleMulti got implausible size_unzipped");
                return Box::pin(self.dispatch_client_msg_with_budget(
                    None,
                    multi_depth,
                    generation,
                    multi_budget,
                ))
                .await;
            };
            if expected_len > *multi_budget {
                self.log_debug(
                    "CMClient",
                    "HandleMulti decompressed body exceeds the unpack budget; dropping batch",
                );
                return true;
            }
            // Charge the announced output before inflating so a stream that
            // errors after producing up to `expected_len` bytes cannot bypass
            // the budget by making many failing sibling attempts.
            *multi_budget -= expected_len;
            match decompress_gzip(payload, expected_len) {
                Ok(data) => std::borrow::Cow::Owned(data),
                Err(error) => {
                    self.log_debug(
                        "CMClient",
                        &format!("Failed to decompress multi message: {}", error),
                    );
                    return true;
                }
            }
        } else {
            if payload.len() > MAX_MULTI_UNZIPPED_SIZE {
                self.log_debug(
                    "CMClient",
                    "HandleMulti uncompressed body exceeds the size cap; dropping batch",
                );
                return true;
            }
            // Uncompressed batches are borrowed directly from the frame (or
            // from the decompressed buffer of an enclosing Multi).
            std::borrow::Cow::Borrowed(payload)
        };

        let mut offset = 0usize;
        while offset + 4 <= data.len() {
            let sub_size = i32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]);
            offset += 4;

            if sub_size <= 0 {
                break;
            }

            let sub_size = sub_size as usize;
            let Some(sub_end) = offset.checked_add(sub_size) else {
                break;
            };
            if sub_end > data.len() {
                break;
            }

            let sub_data = &data[offset..sub_end];
            offset = sub_end;

            match parse_borrowed_packet(sub_data) {
                Some(sub_packet) => {
                    // Boxed, or unpacking and dispatching would be an
                    // infinitely sized async recursion.
                    if !Box::pin(self.dispatch_client_msg_with_budget(
                        Some(&sub_packet as &dyn IPacketMsg),
                        multi_depth + 1,
                        generation,
                        multi_budget,
                    ))
                    .await
                    {
                        return false;
                    }
                }
                // An unparseable message inside a Multi disconnects. Just
                // returning `false` would end the dispatch loop and leave the
                // connection open with nobody reading it.
                None => {
                    return Box::pin(self.dispatch_client_msg_with_budget(
                        None,
                        multi_depth,
                        generation,
                        multi_budget,
                    ))
                    .await
                }
            }
        }

        true
    }

    async fn handle_logon_response(self: &Arc<Self>, packet: &dyn IPacketMsg) {
        if !packet.is_proto() {
            // This crate only sends proto logon requests, so a legacy non-proto
            // response can never answer one. Reject it without settling a
            // pending proto logon, so a forged legacy reply can't block the
            // genuine one.
            self.log_debug(
                "CMClient",
                "Got non-proto logon response, this crate never sends legacy logons; ignoring.",
            );
            return;
        }

        // A hostile CM must not be able to install a session (SteamID, cell,
        // heartbeat) without a logon in flight.
        if !self.logon_pending.swap(false, Ordering::SeqCst) {
            self.log_debug(
                "CMClient",
                "Got unsolicited proto logon response; ignoring.",
            );
            return;
        }

        let Ok(response) = ClientMsgProtobuf::<CMsgClientLogonResponse>::from_packet(packet) else {
            return;
        };

        let logon_result = response
            .body()
            .eresult
            .and_then(EResult::from_value)
            .unwrap_or(EResult::Invalid);

        if logon_result == EResult::OK {
            let header = response.proto_header();

            *self.session_id.write() = Some(header.client_sessionid.unwrap_or(0));
            *self.steam_id.write() = Some(SteamID::from_id(header.steamid.unwrap_or(0)));
            *self.cell_id.write() = response.body().cell_id;
            *self.public_ip.write() = response
                .body()
                .public_ip
                .as_ref()
                .and_then(NetHelpers::get_ip_address_from_msg);
            *self.ip_country_code.write() = response.body().ip_country_code.clone();
            *self.user_country_code.write() = response.body().user_country.clone();

            self.restart_heart_beat(heartbeat_interval_duration(
                response.body().legacy_out_of_game_heartbeat_seconds,
            ));

            // We're logged on, so the moves that got us here are done.
        } else {
            self.reset_session_token_state();
            if logon_result == EResult::TryAnotherCM || logon_result == EResult::ServiceUnavailable
            {
                let connection = self.connection.read().clone();
                if let Some(connection) = connection {
                    if connection.current_end_point().is_some() {
                        if let Some(record) = self.current_record.read().clone() {
                            self.servers.try_mark(
                                &record,
                                connection.protocol_types(),
                                ServerQuality::Bad,
                            );
                        }
                    }
                }

                // Move to another server ourselves; the connection this arrived
                // on is still perfectly healthy.
            } else {
                // The logon was refused (wrong password, expired token, Steam
                // Guard code needed). It would fail the same way on another
                // server, and retrying a wrong password is how accounts get
                // rate limited.
            }
        }
    }

    async fn handle_logged_off(
        self: &Arc<Self>,
        packet: &dyn IPacketMsg,
        generation: u64,
    ) -> LogoffOutcome {
        let mut mark_bad = false;
        if packet.is_proto() {
            if let Ok(logoff) = ClientMsgProtobuf::<CMsgClientLoggedOff>::from_packet(packet) {
                let logoff_result = logoff
                    .body()
                    .eresult
                    .and_then(EResult::from_value)
                    .unwrap_or(EResult::Invalid);

                mark_bad = logoff_result == EResult::TryAnotherCM
                    || logoff_result == EResult::ServiceUnavailable;
            }
        }

        // The dispatch session's own connection, captured before taking the
        // lock: the slot may be emptied by a concurrent teardown before this
        // handler gets the lock.
        let session_connection = self.connection.read().clone();

        {
            // Hold the connection lock across `record_logoff`, the eager
            // bad-mark and the session reset so a concurrent `connect`/
            // `disconnect` can't take the connection and consume the pending
            // logoff before the CM has been penalized.
            let _slot = self.connection.write();
            if self.generation.load(Ordering::SeqCst) != generation {
                return LogoffOutcome::Stop;
            }

            // A logoff only makes sense for a session we asked for. Without a
            // logon in flight or established, a hostile CM could forge a
            // `LoggedOffCallback` and tear the connection down.
            if !self.logon_pending.load(Ordering::SeqCst)
                && self.session_id.read().is_none()
                && self.steam_id.read().is_none()
            {
                self.log_debug(
                    "CMClient",
                    "Got unsolicited ClientLoggedOff without a logon session; ignoring.",
                );
                return LogoffOutcome::Ignored;
            }

            // The disconnect is deferred until the dispatcher has seen
            // `ClientLoggedOff` (see `dispatch_client_msg`), so
            // `LoggedOffCallback` precedes `DisconnectedCallback`.
            if !self.record_logoff(generation) {
                return LogoffOutcome::Stop;
            }

            // An account-level logoff leaves the CM's quality alone; a CM that
            // asked us to move is penalized right away so the decision survives
            // a `connect`/`disconnect` racing the deferred disconnect (e.g.
            // from `LoggedOffCallback`). The deferred teardown is told not to
            // mark again.
            if mark_bad {
                match session_connection.as_ref() {
                    Some(connection) => self.mark_server_bad_locked(connection),
                    None => {
                        // The connection was already taken by a teardown of
                        // this generation; the record is still this session's.
                        if let Some(record) = self.current_record.read().clone() {
                            self.servers.try_mark(
                                &record,
                                record.protocol_types(),
                                ServerQuality::Bad,
                            );
                        }
                    }
                }
            }

            *self.session_id.write() = None;
            *self.steam_id.write() = None;
            self.reset_session_token_state();
            *self.cell_id.write() = None;
            *self.public_ip.write() = None;
            *self.ip_country_code.write() = None;
            *self.user_country_code.write() = None;
            self.logon_pending.store(false, Ordering::SeqCst);

            self.stop_heart_beat();
        }

        // The session is over; never log back on automatically. Especially not
        // after `LoggedInElsewhere`: logging back on would kick the other
        // session, which would then do the same to us.

        LogoffOutcome::Accepted
    }

    /// Returns `true` when the notice was ignored (keep dispatching, drop the
    /// packet), or `false` when it was accepted and the session is closing (or
    /// the generation is stale).
    async fn handle_server_unavailable(
        self: &Arc<Self>,
        packet: &dyn IPacketMsg,
        generation: u64,
    ) -> bool {
        self.log_debug(
            "SteamClient",
            &format!(
                "A server was not available for request: '{}'",
                packet.msg_type().value()
            ),
        );

        let accepted = {
            let slot = self.connection.write();
            if self.generation.load(Ordering::SeqCst) != generation {
                return false;
            }

            let has_session = self.logon_pending.load(Ordering::SeqCst)
                || self.session_id.read().is_some()
                || self.steam_id.read().is_some();
            if !has_session {
                self.log_debug(
                    "CMClient",
                    "Ignoring ClientServerUnavailable without a logon session.",
                );
                return true;
            }

            let mut state = self.server_unavailable.lock();
            if state.generation > generation {
                return false;
            }
            if state.generation < generation {
                *state = ServerUnavailableState {
                    generation,
                    accepted: 0,
                };
            }
            if state.accepted >= MAX_SERVER_UNAVAILABLE_NOTICES_PER_SESSION {
                self.log_debug(
                    "CMClient",
                    "Ignoring repeated ClientServerUnavailable notice for this session.",
                );
                return true;
            }
            state.accepted += 1;

            if let Some(connection) = slot.as_ref() {
                self.mark_server_bad_locked(connection);
            } else if let Some(record) = self.current_record.read().clone() {
                self.servers
                    .try_mark(&record, record.protocol_types(), ServerQuality::Bad);
            }
            true
        };

        if accepted {
            self.disconnect_for_generation(Some(generation), false, Some(false))
                .await;
        }
        // The session is being dropped (or the generation was stale); don't
        // forward the packet to the dispatcher.
        false
    }

    async fn handle_session_token(
        self: &Arc<Self>,
        packet: &dyn IPacketMsg,
        generation: u64,
    ) -> bool {
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }

        let has_live_logon = self.logon_pending.load(Ordering::SeqCst)
            || self.session_id.read().is_some()
            || self.steam_id.read().is_some();
        if !has_live_logon {
            self.log_debug(
                "CMClient",
                "Got unsolicited ClientSessionToken without a logon; ignoring.",
            );
            return false;
        }
        if self.session_token.lock().accepted {
            self.log_debug(
                "CMClient",
                "Got repeated ClientSessionToken for this session; ignoring.",
            );
            return false;
        }

        let Ok(token) = ClientMsgProtobuf::<CMsgClientSessionToken>::from_packet(packet) else {
            return false;
        };
        let mut state = self.session_token.lock();
        if state.accepted {
            drop(state);
            self.log_debug(
                "CMClient",
                "Got repeated ClientSessionToken for this session; ignoring.",
            );
            return false;
        }
        state.token = token.body().token.unwrap_or(0);
        state.accepted = true;
        state.callback_pending = true;
        true
    }

    /// Marks the current CM bad on the server list. Callers hold the
    /// connection lock and checked that the session's generation is current.
    fn mark_server_bad_locked(&self, connection: &Arc<dyn Connection>) {
        if connection.current_end_point().is_none() {
            return;
        }
        let Some(record) = self.current_record.read().clone() else {
            return;
        };

        self.servers
            .try_mark(&record, connection.protocol_types(), ServerQuality::Bad);
    }

    /// Resets the session state and announces the disconnect. Callers make sure
    /// this runs once per session.
    ///
    /// `generation` tags the session being torn down: once a newer `connect`
    /// has superseded it, only the disconnect announcement is made, so a slow
    /// teardown can't reset or penalize the newer session. A claimed teardown
    /// keeps `connect` from bumping the generation until it has announced.
    async fn teardown(
        &self,
        generation: u64,
        connection: Option<&Arc<dyn Connection>>,
        user_initiated: bool,
        expect_disconnection: bool,
        mark_bad: Option<bool>,
    ) {
        let user_initiated = user_initiated || expect_disconnection;

        {
            // Hold the connection lock across the generation re-check, the
            // record read and the state reset so a concurrent `connect` can't
            // install or annotate a newer session in between.
            let _slot = self.connection.write();
            if self.generation.load(Ordering::SeqCst) == generation {
                self.is_connected.store(false, Ordering::SeqCst);

                let mark_bad = mark_bad.unwrap_or(!user_initiated);
                if mark_bad {
                    if let Some(connection) = connection {
                        self.mark_server_bad_locked(connection);
                    }
                }

                if user_initiated {
                    // The user disconnected, so the session is over.
                }

                *self.session_id.write() = None;
                *self.steam_id.write() = None;
                self.reset_session_token_state();
                self.logon_pending.store(false, Ordering::SeqCst);

                self.stop_heart_beat();
            }
        }

        self.on_client_disconnected(user_initiated).await;
    }

    fn restart_heart_beat(self: &Arc<Self>, delay: Duration) {
        self.stop_heart_beat();

        let one_shot = delay.is_zero();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let this = Arc::clone(self);

        let task = handle.spawn(async move {
            if one_shot {
                tokio::select! {
                    _ = token.cancelled() => {}
                    _ = tokio::time::sleep(Duration::ZERO) => {
                        let request =
                            ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat);
                        let _ = this.send(&request);
                    }
                }
                return;
            }

            let mut interval = tokio::time::interval(delay);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = interval.tick() => {
                        let request = ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat);
                        let _ = this.send(&request);
                    }
                }
            }
        });

        *self.heart_beat.write() = Some(HeartBeat { cancel, task });
    }

    fn stop_heart_beat(&self) {
        if let Some(heart_beat) = self.heart_beat.write().take() {
            heart_beat.cancel.cancel();
            heart_beat.task.abort();
        }
    }
}

/// Writes our session id and SteamID into a serialized message. Only the
/// protobuf header and the extended header have room for them; messages with
/// a plain header come back unchanged.
fn stamp_identity(
    msg: &dyn IClientMsg,
    mut bytes: Vec<u8>,
    session_id: Option<i32>,
    steam_id: Option<SteamID>,
) -> Vec<u8> {
    if msg.is_proto() {
        // Layout: message type (4 bytes), protobuf header length (4 bytes), the
        // protobuf header, then the body.
        if bytes.len() < 8 {
            return bytes;
        }

        let header_length = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if header_length < 0 {
            return bytes;
        }

        let header_length = header_length as usize;
        if bytes.len() < 8 + header_length {
            return bytes;
        }

        let Ok(mut header) = CMsgProtoBufHeader::decode(&bytes[8..8 + header_length]) else {
            return bytes;
        };

        if let Some(session_id) = session_id {
            header.client_sessionid = Some(session_id);
        }
        if let Some(steam_id) = steam_id {
            header.steamid = Some(steam_id.raw_u64());
        }

        let encoded = header.encode_to_vec();

        let mut stamped = Vec::with_capacity(bytes.len() + encoded.len());
        stamped.extend_from_slice(&bytes[..4]);
        stamped.extend_from_slice(&(encoded.len() as i32).to_le_bytes());
        stamped.extend_from_slice(&encoded);
        stamped.extend_from_slice(&bytes[8 + header_length..]);
        return stamped;
    }

    // The extended header: message type (4), header size (1), header version
    // (2), target job id (8), source job id (8), canary (1), SteamID (8) and
    // session id (4).
    if msg.is_extended()
        && bytes.len() >= EXTENDED_HEADER_SIZE
        && bytes[4] as usize == EXTENDED_HEADER_SIZE
    {
        if let Some(steam_id) = steam_id {
            bytes[EXTENDED_HEADER_STEAM_ID_OFFSET..EXTENDED_HEADER_STEAM_ID_OFFSET + 8]
                .copy_from_slice(&steam_id.raw_u64().to_le_bytes());
        }
        if let Some(session_id) = session_id {
            bytes[EXTENDED_HEADER_SESSION_ID_OFFSET..EXTENDED_HEADER_SESSION_ID_OFFSET + 4]
                .copy_from_slice(&session_id.to_le_bytes());
        }
    }

    bytes
}

/// Upper bound for a decompressed `CMsgMulti` body; mirrors the TCP frame cap.
/// It is also the total gzip output budget for one outer frame: sub-messages
/// borrow from the frame or a decompressed buffer instead of being copied.
const MAX_MULTI_UNZIPPED_SIZE: usize = 16 * 1024 * 1024;

/// Steam never nests `Multi` batches more than a couple of levels deep.
const MAX_MULTI_DEPTH: u8 = 8;

/// A session accepts one genuine `ClientServerUnavailable` notice; repeats are
/// advisory peer noise and must not keep the client disconnected.
const MAX_SERVER_UNAVAILABLE_NOTICES_PER_SESSION: u8 = 1;

/// Fallback when the server's heartbeat interval is missing or non-positive.
const DEFAULT_HEARTBEAT_SECONDS: u64 = 240;

/// Bounds for the server-supplied heartbeat interval, in seconds.
const MIN_HEARTBEAT_SECONDS: u64 = 30;
const MAX_HEARTBEAT_SECONDS: u64 = 600;

/// Clamps `legacy_out_of_game_heartbeat_seconds` from the logon response so a
/// hostile CM can neither drive a 1 Hz heartbeat loop nor silence it.
fn heartbeat_interval_duration(heartbeat_seconds: Option<i32>) -> Duration {
    let seconds = match heartbeat_seconds {
        Some(seconds) if seconds > 0 => {
            (seconds as u64).clamp(MIN_HEARTBEAT_SECONDS, MAX_HEARTBEAT_SECONDS)
        }
        _ => DEFAULT_HEARTBEAT_SECONDS,
    };

    Duration::from_secs(seconds)
}

/// The announced decompressed size of a `Multi` body, or `None` when it is
/// implausibly large.
fn checked_multi_size(unzipped: u32) -> Option<usize> {
    let size = unzipped as usize;
    (size <= MAX_MULTI_UNZIPPED_SIZE).then_some(size)
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*pos)?;
        *pos += 1;
        let low = (byte & 0x7f) as u64;
        if shift == 63 && low > 1 {
            return None;
        }
        value |= low << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        if shift >= 63 {
            return None;
        }
        shift += 7;
    }
}

fn skip_bytes(data: &[u8], pos: &mut usize, len: usize) -> Option<()> {
    let end = (*pos).checked_add(len)?;
    if end > data.len() {
        return None;
    }
    *pos = end;
    Some(())
}

fn skip_wire_field(data: &[u8], pos: &mut usize, wire_type: u8) -> Option<()> {
    match wire_type {
        0 => {
            read_varint(data, pos)?;
            Some(())
        }
        1 => skip_bytes(data, pos, 8),
        2 => {
            let len = usize::try_from(read_varint(data, pos)?).ok()?;
            skip_bytes(data, pos, len)
        }
        5 => skip_bytes(data, pos, 4),
        _ => None,
    }
}

/// Returns the body slice and the header's `(source_job_id, target_job_id)`.
/// The header is validated with the real prost decoder, while the body stays
/// borrowed.
fn parse_proto_packet_parts(data: &[u8]) -> Option<(&[u8], JobID, JobID)> {
    if data.len() < 8 {
        return None;
    }
    let header_length = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    if header_length < 0 {
        return None;
    }
    let header_len = usize::try_from(header_length).ok()?;
    let body_start = 8usize.checked_add(header_len)?;
    if body_start > data.len() {
        return None;
    }
    let header = CMsgProtoBufHeader::decode(&data[8..body_start]).ok()?;
    let source_job_id = JobID::from_value(header.jobid_source.unwrap_or(0));
    let target_job_id = JobID::from_value(header.jobid_target.unwrap_or(0));
    Some((&data[body_start..], source_job_id, target_job_id))
}

/// Parses `CMsgMulti`'s `size_unzipped` and `message_body` in place, borrowing
/// the body slice from the packet or decompressed buffer.
fn parse_multi_body<'a>(packet: &'a dyn IPacketMsg) -> Option<(u32, &'a [u8])> {
    let (body, _, _) = parse_proto_packet_parts(packet.get_data())?;
    let mut pos = 0usize;
    let mut unzipped = 0u32;
    let mut message_body: &[u8] = &[];
    while pos < body.len() {
        let key = read_varint(body, &mut pos)?;
        let field = key >> 3;
        let wire_type = (key & 0x7) as u8;
        match field {
            0 => return None,
            1 => {
                if wire_type != 0 {
                    return None;
                }
                unzipped = u32::try_from(read_varint(body, &mut pos)?).ok()?;
            }
            2 => {
                if wire_type != 2 {
                    return None;
                }
                let len = usize::try_from(read_varint(body, &mut pos)?).ok()?;
                let end = pos.checked_add(len)?;
                if end > body.len() {
                    return None;
                }
                message_body = &body[pos..end];
                pos = end;
            }
            _ => skip_wire_field(body, &mut pos, wire_type)?,
        }
    }
    Some((unzipped, message_body))
}

/// Parses a sub-message packet header from a borrowed `Multi` body slice.
fn parse_borrowed_packet(data: &[u8]) -> Option<BorrowedPacketMsg<'_>> {
    if data.len() < 4 {
        return None;
    }
    let raw = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let msg_type = EMsg::from_value((raw & !PROTO_MASK) as i32).unwrap_or(EMsg::Invalid);

    if matches!(
        msg_type,
        EMsg::ChannelEncryptRequest | EMsg::ChannelEncryptResponse | EMsg::ChannelEncryptResult
    ) {
        let mut reader = Reader::new(data);
        let header = MsgHdr::read(&mut reader).ok()?;
        return Some(BorrowedPacketMsg {
            data,
            msg_type,
            is_proto: false,
            target_job_id: JobID::from_value(header.target_job_id),
            source_job_id: JobID::from_value(header.source_job_id),
        });
    }

    if raw & PROTO_MASK != 0 {
        let (_, source_job_id, target_job_id) = parse_proto_packet_parts(data)?;
        Some(BorrowedPacketMsg {
            data,
            msg_type,
            is_proto: true,
            target_job_id,
            source_job_id,
        })
    } else {
        let mut reader = Reader::new(data);
        let header = ExtendedClientMsgHdr::read(&mut reader).ok()?;
        Some(BorrowedPacketMsg {
            data,
            msg_type,
            is_proto: false,
            target_job_id: JobID::from_value(header.target_job_id),
            source_job_id: JobID::from_value(header.source_job_id),
        })
    }
}

fn decompress_gzip(data: &[u8], expected_len: usize) -> Result<Vec<u8>, SteamError> {
    let decoder = flate2::read::GzDecoder::new(data);
    let mut decompressed = Vec::new();
    // Read at most one byte more than announced so an oversize stream is
    // detected instead of buffered.
    decoder
        .take((expected_len as u64).saturating_add(1))
        .read_to_end(&mut decompressed)
        .map_err(|error| SteamError::Decompression(error.to_string()))?;
    if decompressed.len() != expected_len {
        return Err(SteamError::Decompression(format!(
            "the decompressed size {} does not match the announced size {expected_len}",
            decompressed.len()
        )));
    }
    Ok(decompressed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use steamkit_protos::steam::{
        CMsgClientLogon, CMsgClientSessionToken, CMsgClientTicketAuthComplete, CMsgGcClient,
    };

    use crate::base::client_msg::{ClientMsg, IClientMsg};
    use crate::base::gc::packet_base_gc::IPacketGCMsg;
    use crate::base::generated::steam_language::internal::{
        MsgClientLogOnResponse, MsgClientLogon, MsgGCHdr,
    };
    use crate::base::generated::steam_language_internal::SteamSerializable;
    use crate::error::SteamResult;
    use crate::networking::steam3::disconnected_event_args::DisconnectedEventArgs;
    use crate::networking::steam3::i_connection::{
        ConnectionEventSenders, ConnectionEvents, IConnection,
    };
    use crate::networking::steam3::net_msg_event_args::NetMsgEventArgs;
    use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
    use crate::steam::handlers::steam_auth_ticket::steam_auth_ticket::SteamAuthTicket;
    use crate::steam::handlers::steam_game_coordinator::callbacks::{
        MessageCallback, MAX_GC_PAYLOAD_SIZE,
    };
    use crate::steam::handlers::steam_game_coordinator::steam_game_coordinator::SteamGameCoordinator;
    use crate::steam::handlers::steam_game_server::callbacks::TicketAuthCallback;
    use crate::steam::handlers::steam_game_server::steam_game_server::{
        LogOnDetails as GameServerLogOnDetails, SteamGameServer,
    };
    use crate::steam::handlers::steam_user::callbacks::{
        LoggedOffCallback, LoggedOnCallback, SessionTokenCallback,
    };
    use crate::steam::steam_client::callbacks::DisconnectedCallback;
    use crate::steam::steam_client::configuration::i_steam_configuration_builder::ISteamConfigurationBuilder;
    use crate::steam::steam_client::steam_client::SteamClient;
    use crate::types::job_id::JobID;
    use crate::util::msg_util::make_gc_msg;

    #[derive(Default)]
    struct CountingDispatcher {
        received: AtomicUsize,
    }

    #[async_trait]
    impl ClientMsgDispatcher for CountingDispatcher {
        async fn on_client_msg_received(
            &self,
            _client: &CMClient,
            _packet: &dyn IPacketMsg,
        ) -> bool {
            self.received.fetch_add(1, Ordering::SeqCst);
            true
        }

        async fn on_client_connected(&self, _client: &CMClient) {}

        async fn on_client_disconnected(&self, _client: &CMClient, _user_initiated: bool) {}
    }

    /// Forwards received messages to a real `SteamClient`, so its handlers and
    /// callback queue see them like they do in production.
    struct SteamClientDispatcher {
        client: Arc<SteamClient>,
    }

    #[async_trait]
    impl ClientMsgDispatcher for SteamClientDispatcher {
        async fn on_client_msg_received(
            &self,
            _client: &CMClient,
            packet: &dyn IPacketMsg,
        ) -> bool {
            self.client.receive_test_packet_msg(packet).await
        }

        async fn on_client_connected(&self, _client: &CMClient) {}

        async fn on_client_disconnected(&self, _client: &CMClient, _user_initiated: bool) {}
    }

    /// Records the order in which the dispatcher sees messages and the
    /// disconnect.
    #[derive(Default)]
    struct RecordingDispatcher {
        events: Mutex<Vec<String>>,
    }

    impl RecordingDispatcher {
        fn push(&self, event: String) {
            self.events.lock().expect("event lock").push(event);
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().expect("event lock").clone()
        }
    }

    #[async_trait]
    impl ClientMsgDispatcher for RecordingDispatcher {
        async fn on_client_msg_received(
            &self,
            _client: &CMClient,
            packet: &dyn IPacketMsg,
        ) -> bool {
            self.push(format!("msg:{:?}", packet.msg_type()));
            true
        }

        async fn on_client_connected(&self, _client: &CMClient) {
            self.push("connected".to_owned());
        }

        async fn on_client_disconnected(&self, _client: &CMClient, user_initiated: bool) {
            self.push(format!("disconnected:{user_initiated}"));
        }
    }

    /// Records each received packet's type, protocol flag and job ids.
    #[derive(Default)]
    struct PacketDetailsDispatcher {
        packets: Mutex<Vec<(EMsg, bool, JobID, JobID)>>,
    }

    impl PacketDetailsDispatcher {
        fn packets(&self) -> Vec<(EMsg, bool, JobID, JobID)> {
            self.packets.lock().expect("packet lock").clone()
        }
    }

    #[async_trait]
    impl ClientMsgDispatcher for PacketDetailsDispatcher {
        async fn on_client_msg_received(
            &self,
            _client: &CMClient,
            packet: &dyn IPacketMsg,
        ) -> bool {
            self.packets.lock().expect("packet lock").push((
                packet.msg_type(),
                packet.is_proto(),
                packet.target_job_id(),
                packet.source_job_id(),
            ));
            true
        }

        async fn on_client_connected(&self, _client: &CMClient) {}

        async fn on_client_disconnected(&self, _client: &CMClient, _user_initiated: bool) {}
    }

    /// Holds the first received message until released, and records the order
    /// in which the dispatcher sees messages and disconnects.
    struct GatedDispatcher {
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
        events: Mutex<Vec<String>>,
        result: AtomicBool,
    }

    impl GatedDispatcher {
        fn new() -> Self {
            Self {
                reached: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                events: Mutex::new(Vec::new()),
                result: AtomicBool::new(true),
            }
        }

        /// Like `new`, but the handler reports a failure once released.
        fn failing() -> Self {
            let dispatcher = Self::new();
            dispatcher.result.store(false, Ordering::SeqCst);
            dispatcher
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().expect("event lock").clone()
        }
    }

    #[async_trait]
    impl ClientMsgDispatcher for GatedDispatcher {
        async fn on_client_msg_received(
            &self,
            _client: &CMClient,
            packet: &dyn IPacketMsg,
        ) -> bool {
            self.events
                .lock()
                .expect("event lock")
                .push(format!("msg:{:?}", packet.msg_type()));
            self.reached.notify_one();
            self.release.notified().await;
            self.result.load(Ordering::SeqCst)
        }

        async fn on_client_connected(&self, _client: &CMClient) {}

        async fn on_client_disconnected(&self, _client: &CMClient, user_initiated: bool) {
            self.events
                .lock()
                .expect("event lock")
                .push(format!("disconnected:{user_initiated}"));
        }
    }

    /// A connection without a socket that records disconnects.
    struct TestConnection {
        events: ConnectionEventSenders,
        end_point: Mutex<Option<SocketAddr>>,
        disconnects: Mutex<Vec<bool>>,
    }

    impl TestConnection {
        fn new(end_point: SocketAddr) -> Arc<Self> {
            Arc::new(Self {
                events: ConnectionEventSenders::default(),
                end_point: Mutex::new(Some(end_point)),
                disconnects: Mutex::new(Vec::new()),
            })
        }

        fn disconnects(&self) -> Vec<bool> {
            self.disconnects.lock().expect("disconnect lock").clone()
        }
    }

    #[async_trait]
    impl IConnection for TestConnection {
        fn current_end_point(&self) -> Option<SocketAddr> {
            *self.end_point.lock().expect("endpoint lock")
        }

        fn protocol_types(&self) -> ProtocolTypes {
            ProtocolTypes::TCP
        }

        async fn connect(
            &self,
            end_point: SocketAddr,
            _timeout: Duration,
        ) -> Result<(), SteamError> {
            *self.end_point.lock().expect("endpoint lock") = Some(end_point);
            Ok(())
        }

        async fn disconnect(&self, user_initiated: bool) {
            self.disconnects
                .lock()
                .expect("disconnect lock")
                .push(user_initiated);
        }

        async fn send(&self, _data: Bytes) -> Result<(), SteamError> {
            Ok(())
        }

        fn local_ip(&self) -> Option<IpAddr> {
            Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
        }
    }

    impl ConnectionEvents for TestConnection {
        fn events(&self) -> mpsc::Receiver<ConnectionEvent> {
            self.events.subscribe_events()
        }

        fn net_msg_received(&self) -> tokio::sync::broadcast::Receiver<NetMsgEventArgs> {
            self.events.subscribe_net_msg_received()
        }

        fn connected(&self) -> tokio::sync::broadcast::Receiver<()> {
            self.events.subscribe_connected()
        }

        fn disconnected(&self) -> tokio::sync::broadcast::Receiver<DisconnectedEventArgs> {
            self.events.subscribe_disconnected()
        }
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).expect("in-memory gzip cannot fail");
        encoder.finish().expect("in-memory gzip cannot fail")
    }

    fn sub_messages(messages: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for message in messages {
            body.extend_from_slice(&(message.len() as i32).to_le_bytes());
            body.extend_from_slice(message);
        }
        body
    }

    fn multi_bytes(payload: Vec<u8>, size_unzipped: u32) -> Vec<u8> {
        let mut message = ClientMsgProtobuf::<steamkit_protos::steam::CMsgMulti>::new(EMsg::Multi);
        message.body_mut().message_body = Some(payload);
        message.body_mut().size_unzipped = Some(size_unzipped);

        message.serialize()
    }

    fn multi_packet(payload: Vec<u8>, size_unzipped: u32) -> PacketClientMsgProtobuf {
        PacketClientMsgProtobuf::new(EMsg::Multi, multi_bytes(payload, size_unzipped))
            .expect("a serialized multi message is a valid packet")
    }

    fn heartbeat_bytes() -> Vec<u8> {
        ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat).serialize()
    }

    fn proto_packet_with_header_bytes(e_msg: EMsg, header: &[u8], body: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&((e_msg.value() as u32) | PROTO_MASK).to_le_bytes());
        data.extend_from_slice(&(header.len() as i32).to_le_bytes());
        data.extend_from_slice(header);
        data.extend_from_slice(body);
        data
    }

    fn heartbeat_packet() -> PacketClientMsgProtobuf {
        PacketClientMsgProtobuf::new(EMsg::ClientHeartBeat, heartbeat_bytes())
            .expect("a serialized heartbeat message is a valid packet")
    }

    /// Builds a `Multi` nested `levels` times around `innermost`.
    fn nested_multi_bytes(levels: usize, innermost: Vec<u8>) -> Vec<u8> {
        let mut current = innermost;
        for _ in 0..levels {
            let body = sub_messages(&[current]);
            current = multi_bytes(gzip(&body), body.len() as u32);
        }
        current
    }

    /// Builds an uncompressed `Multi` nested `levels` times around `innermost`.
    fn nested_uncompressed_multi_bytes(levels: usize, innermost: Vec<u8>) -> Vec<u8> {
        let mut current = innermost;
        for _ in 0..levels {
            let body = sub_messages(&[current]);
            current = multi_bytes(body, 0);
        }
        current
    }

    fn session_token_packet(token: u64) -> PacketClientMsgProtobuf {
        let mut message =
            ClientMsgProtobuf::<CMsgClientSessionToken>::new(EMsg::ClientSessionToken);
        message.body_mut().token = Some(token);
        PacketClientMsgProtobuf::new(EMsg::ClientSessionToken, message.serialize())
            .expect("a serialized session token message is a valid packet")
    }

    fn server_unavailable_packet() -> PacketClientMsgProtobuf {
        PacketClientMsgProtobuf::new(
            EMsg::ClientServerUnavailable,
            ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientServerUnavailable)
                .serialize(),
        )
        .expect("a serialized server unavailable message is a valid packet")
    }

    fn client_from_gc_packet(
        app_id: u32,
        inner_msg_type: u32,
        inner_payload: Vec<u8>,
    ) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgGcClient>::new(EMsg::ClientFromGC);
        message.body = CMsgGcClient {
            appid: Some(app_id),
            msgtype: Some(inner_msg_type),
            payload: Some(inner_payload),
            ..Default::default()
        };
        PacketClientMsgProtobuf::new(EMsg::ClientFromGC, message.serialize())
            .expect("a serialized ClientFromGC message is a valid packet")
    }

    fn plain_gc_message(target_job_id: u64) -> Vec<u8> {
        let header = MsgGCHdr {
            target_job_id,
            ..MsgGCHdr::default()
        };
        let mut bytes = Vec::new();
        header.write(&mut bytes);
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        bytes
    }

    fn logon_ok_packet() -> PacketClientMsgProtobuf {
        let mut message =
            ClientMsgProtobuf::<CMsgClientLogonResponse>::new(EMsg::ClientLogOnResponse);
        message.body_mut().eresult = Some(EResult::OK as i32);
        message.body_mut().cell_id = Some(7);
        message.proto_header_mut().steamid = Some(SteamID::from_id(76561198000000000).raw_u64());
        message.proto_header_mut().client_sessionid = Some(42);

        PacketClientMsgProtobuf::new(EMsg::ClientLogOnResponse, message.serialize())
            .expect("a serialized logon response is a valid packet")
    }

    fn client(dispatcher: Arc<CountingDispatcher>) -> Arc<CMClient> {
        Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher,
        ))
    }

    fn non_proto_logon_ok_packet() -> PacketClientMsg {
        let mut message = ClientMsg::<MsgClientLogOnResponse>::new(EMsg::ClientLogOnResponse);
        message.body_mut().result = EResult::OK;
        message.body_mut().client_supplied_steam_id = 76561198000000000;

        PacketClientMsg::new(EMsg::ClientLogOnResponse, message.serialize())
            .expect("a serialized legacy logon response is a valid packet")
    }

    fn logged_off_packet(result: EResult) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgClientLoggedOff>::new(EMsg::ClientLoggedOff);
        message.body_mut().eresult = Some(result as i32);

        PacketClientMsgProtobuf::new(EMsg::ClientLoggedOff, message.serialize())
            .expect("a serialized logged off message is a valid packet")
    }

    fn malformed_logged_off_packet() -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgClientLoggedOff>::new(EMsg::ClientLoggedOff);
        message.body_mut().eresult = Some(EResult::OK as i32);
        let mut bytes = message.serialize();
        // A truncated varint tag makes the protobuf body fail to decode.
        bytes.extend_from_slice(&[0x80]);
        PacketClientMsgProtobuf::new(EMsg::ClientLoggedOff, bytes)
            .expect("a serialized logged off message is a valid packet")
    }

    fn ticket_auth_complete_packet(ticket_crc: u32, steam_id: SteamID) -> PacketClientMsgProtobuf {
        let mut message =
            ClientMsgProtobuf::<CMsgClientTicketAuthComplete>::new(EMsg::ClientTicketAuthComplete);
        message.body_mut().steam_id = Some(steam_id.value());
        message.body_mut().ticket_crc = Some(ticket_crc);
        message.body_mut().ticket_sequence = Some(9);
        PacketClientMsgProtobuf::new(EMsg::ClientTicketAuthComplete, message.serialize())
            .expect("a serialized ticket auth complete message is a valid packet")
    }

    fn socket_record(ip: [u8; 4], port: u16) -> ServerRecord {
        ServerRecord::create_socket_server(SocketAddr::from((ip, port)))
    }

    fn attach_connection(
        client: &Arc<CMClient>,
        connection: &Arc<TestConnection>,
        record: ServerRecord,
    ) {
        client.generation.store(1, Ordering::SeqCst);
        client.is_connected.store(true, Ordering::SeqCst);
        *client.current_record.write() = Some(record);
        let connection: Arc<dyn Connection> = connection.clone();
        *client.connection.write() = Some(connection);
    }

    /// A client whose server list holds `first` then `second`, connected to
    /// `first`, so marking `first` bad makes `second` the next candidate.
    fn client_with_two_servers(
        dispatcher: Arc<RecordingDispatcher>,
    ) -> (
        Arc<CMClient>,
        Arc<TestConnection>,
        ServerRecord,
        ServerRecord,
    ) {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        configuration
            .server_list()
            .replace_list(vec![first.clone(), second.clone()], false)
            .expect("the test server list is replaced");

        let client = Arc::new(CMClient::new(configuration, "test", dispatcher));
        let connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, first.clone());

        (client, connection, first, second)
    }

    #[test]
    fn decompress_gzip_rejects_a_size_that_does_not_match_the_output() {
        let compressed = gzip(b"hello");

        assert!(decompress_gzip(&compressed, 4).is_err());
        assert!(decompress_gzip(&compressed, 6).is_err());
        assert_eq!(
            b"hello".to_vec(),
            decompress_gzip(&compressed, 5).expect("the exact size decompresses")
        );
    }

    #[test]
    fn checked_multi_size_rejects_more_than_the_frame_cap() {
        assert_eq!(
            Some(MAX_MULTI_UNZIPPED_SIZE),
            checked_multi_size(MAX_MULTI_UNZIPPED_SIZE as u32)
        );
        assert_eq!(None, checked_multi_size(MAX_MULTI_UNZIPPED_SIZE as u32 + 1));
        assert_eq!(None, checked_multi_size(u32::MAX));
    }

    #[tokio::test]
    async fn handle_multi_rejects_an_announced_size_larger_than_the_output() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let body =
            sub_messages(&[
                ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat).serialize(),
            ]);
        let packet = multi_packet(gzip(&body), body.len() as u32 + 1);

        assert!(client.handle_multi(&packet, 0, 0).await);
        assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_multi_rejects_an_implausible_announced_size() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, _second) = client_with_two_servers(dispatcher.clone());

        let packet = multi_packet(gzip(b"anything"), MAX_MULTI_UNZIPPED_SIZE as u32 + 1);

        // The implausible batch drops the connection instead of leaving it
        // open with nobody reading it.
        assert!(!client.handle_multi(&packet, 0, 1).await);
        assert_eq!(
            vec!["disconnected:false".to_owned()],
            dispatcher.events(),
            "the implausible batch is never forwarded; only the disconnect is announced"
        );
        assert_eq!(vec![false], connection.disconnects());
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn handle_multi_dispatches_the_messages_of_a_valid_gzip_multi() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let body = sub_messages(&[heartbeat_bytes(), heartbeat_bytes()]);
        let packet = multi_packet(gzip(&body), body.len() as u32);

        assert!(client.handle_multi(&packet, 0, 0).await);
        assert_eq!(2, dispatcher.received.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_multi_dispatches_a_nested_multi_within_the_depth_limit() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let inner_body = sub_messages(&[heartbeat_bytes(), heartbeat_bytes()]);
        let inner_multi = multi_bytes(gzip(&inner_body), inner_body.len() as u32);
        let outer_body = sub_messages(&[inner_multi]);
        let packet = multi_packet(gzip(&outer_body), outer_body.len() as u32);

        assert!(client.handle_multi(&packet, 0, 0).await);
        // The inner Multi itself plus its two heartbeat sub-messages.
        assert_eq!(3, dispatcher.received.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_multi_rejects_a_multi_nested_beyond_the_depth_limit() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let nested = nested_multi_bytes(20, heartbeat_bytes());
        let packet = PacketClientMsgProtobuf::new(EMsg::Multi, nested)
            .expect("a serialized multi message is a valid packet");

        // The batch is dropped at the cap, the connection stays alive, and the
        // innermost message is never reached.
        assert!(client.handle_multi(&packet, 0, 0).await);
        assert_eq!(
            MAX_MULTI_DEPTH as usize,
            dispatcher.received.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn handle_multi_borrows_nested_uncompressed_levels_without_copying() {
        let recording = Arc::new(RecordingDispatcher::default());
        let recording_client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            recording.clone(),
        ));

        // Each level is ~3 MiB; nested uncompressed Multi packets borrow their
        // sub-messages from the original frame instead of copying each level.
        let mut inner = heartbeat_bytes();
        inner.resize(3 * 1024 * 1024, 0);
        let nested = nested_uncompressed_multi_bytes(MAX_MULTI_DEPTH as usize, inner);
        let packet = PacketClientMsgProtobuf::new(EMsg::Multi, nested)
            .expect("a serialized multi message is a valid packet");

        let mut budget = MAX_MULTI_UNZIPPED_SIZE;
        assert!(
            recording_client
                .handle_multi_with_budget(&packet, 0, 0, &mut budget)
                .await
        );
        assert_eq!(
            MAX_MULTI_UNZIPPED_SIZE, budget,
            "uncompressed nesting must borrow from the frame, not allocate copies"
        );
        let events = recording.events();
        assert_eq!(MAX_MULTI_DEPTH as usize, events.len(), "{events:?}");
        assert!(
            events.iter().any(|event| event == "msg:ClientHeartBeat"),
            "the innermost message is still reached through the borrowed levels"
        );
    }

    #[tokio::test]
    async fn handle_multi_dispatches_a_max_size_compressed_batch() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let mut body = sub_messages(&[heartbeat_bytes()]);
        body.resize(MAX_MULTI_UNZIPPED_SIZE, 0);
        let packet = multi_packet(gzip(&body), MAX_MULTI_UNZIPPED_SIZE as u32);

        let mut budget = MAX_MULTI_UNZIPPED_SIZE;
        assert!(
            client
                .handle_multi_with_budget(&packet, 0, 0, &mut budget)
                .await
        );
        assert_eq!(0, budget);
        assert_eq!(1, dispatcher.received.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_multi_charges_failed_gzip_attempts_against_the_budget() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher);

        let expected_len = 9 * 1024 * 1024;
        let failing = multi_bytes(gzip(&vec![0u8; expected_len - 1]), expected_len as u32);
        let outer_body = sub_messages(&[failing.clone(), failing]);
        let packet = multi_packet(outer_body, 0);

        let mut budget = MAX_MULTI_UNZIPPED_SIZE;
        assert!(
            client
                .handle_multi_with_budget(&packet, 0, 0, &mut budget)
                .await
        );
        assert_eq!(
            MAX_MULTI_UNZIPPED_SIZE - expected_len,
            budget,
            "the first failed gzip attempt consumes the budget; the second is not attempted"
        );
    }

    #[tokio::test]
    async fn handle_multi_charges_nested_gzip_outputs_against_the_budget() {
        let recording = Arc::new(RecordingDispatcher::default());
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            recording.clone(),
        ));

        let mut current = heartbeat_bytes();
        for _ in 0..MAX_MULTI_DEPTH {
            let mut body = sub_messages(&[current]);
            body.resize(3 * 1024 * 1024, 0);
            current = multi_bytes(gzip(&body), body.len() as u32);
        }
        let packet = PacketClientMsgProtobuf::new(EMsg::Multi, current)
            .expect("a serialized multi message is a valid packet");

        let mut budget = MAX_MULTI_UNZIPPED_SIZE;
        assert!(
            client
                .handle_multi_with_budget(&packet, 0, 0, &mut budget)
                .await
        );
        assert!(
            budget < 3 * 1024 * 1024,
            "nested gzip outputs must consume the shared unpack budget"
        );
        let events = recording.events();
        assert!(
            !events.iter().any(|event| event == "msg:ClientHeartBeat"),
            "dispatch must stop once the cumulative gzip output budget is exhausted"
        );
    }

    #[tokio::test]
    async fn handle_multi_preserves_borrowed_sub_packet_headers() {
        let dispatcher = Arc::new(PacketDetailsDispatcher::default());
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));

        let mut proto_msg = ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat);
        proto_msg.proto_header_mut().jobid_source = Some(0x1111);
        proto_msg.proto_header_mut().jobid_target = Some(0x2222);
        let proto_bytes = proto_msg.serialize();

        let mut legacy_msg = ClientMsg::<MsgClientLogon>::new(EMsg::ClientLogon);
        legacy_msg.set_target_job_id(JobID::from_value(0x3333));
        legacy_msg.set_source_job_id(JobID::from_value(0x4444));
        let legacy_bytes = legacy_msg.serialize();

        let body = sub_messages(&[proto_bytes, legacy_bytes]);
        let packet = multi_packet(gzip(&body), body.len() as u32);
        assert!(client.handle_multi(&packet, 0, 0).await);

        assert_eq!(
            vec![
                (
                    EMsg::ClientHeartBeat,
                    true,
                    JobID::from_value(0x2222),
                    JobID::from_value(0x1111)
                ),
                (
                    EMsg::ClientLogon,
                    false,
                    JobID::from_value(0x3333),
                    JobID::from_value(0x4444)
                ),
            ],
            dispatcher.packets()
        );
    }

    #[tokio::test]
    async fn handle_multi_rejects_malformed_proto_sub_packet_headers() {
        // Invalid UTF-8 in the string field `debug_source` (34), and a wire
        // type mismatch on the fixed64 `steamid` field (1).
        let malformed_headers: [&[u8]; 2] = [&[0x92, 0x02, 0x01, 0xFF], &[0x08, 0x00]];
        for header in malformed_headers {
            let raw = proto_packet_with_header_bytes(EMsg::ClientHeartBeat, header, &[]);
            let owned_probe = client(Arc::new(CountingDispatcher::default()));
            assert!(
                owned_probe.get_packet_msg(raw.clone()).is_none(),
                "the owned parser must reject the malformed header"
            );
            assert!(
                parse_borrowed_packet(&raw).is_none(),
                "the borrowed parser must reject the malformed header too"
            );

            let dispatcher = Arc::new(CountingDispatcher::default());
            let client = client(dispatcher.clone());
            let body = sub_messages(&[raw]);
            let packet = multi_packet(body, 0);
            assert!(
                !client.handle_multi(&packet, 0, 0).await,
                "a malformed sub-packet header disconnects like get_packet_msg"
            );
            assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn handle_multi_rejects_an_uncompressed_body_over_the_size_cap() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());
        let payload = vec![0u8; MAX_MULTI_UNZIPPED_SIZE + 1];
        let packet = multi_packet(payload, 0);

        assert!(client.handle_multi(&packet, 0, 0).await);
        assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
    }

    #[test]
    fn heartbeat_interval_duration_clamps_the_server_value() {
        assert_eq!(
            Duration::from_secs(DEFAULT_HEARTBEAT_SECONDS),
            heartbeat_interval_duration(None)
        );
        assert_eq!(
            Duration::from_secs(DEFAULT_HEARTBEAT_SECONDS),
            heartbeat_interval_duration(Some(0))
        );
        assert_eq!(
            Duration::from_secs(DEFAULT_HEARTBEAT_SECONDS),
            heartbeat_interval_duration(Some(-1))
        );
        assert_eq!(
            Duration::from_secs(DEFAULT_HEARTBEAT_SECONDS),
            heartbeat_interval_duration(Some(i32::MIN))
        );
        assert_eq!(
            Duration::from_secs(MIN_HEARTBEAT_SECONDS),
            heartbeat_interval_duration(Some(1))
        );
        assert_eq!(
            Duration::from_secs(MAX_HEARTBEAT_SECONDS),
            heartbeat_interval_duration(Some(i32::MAX))
        );
        assert_eq!(
            Duration::from_secs(120),
            heartbeat_interval_duration(Some(120))
        );
        assert_eq!(
            Duration::from_secs(MAX_HEARTBEAT_SECONDS),
            heartbeat_interval_duration(Some(MAX_HEARTBEAT_SECONDS as i32 + 1))
        );
    }

    #[tokio::test]
    async fn unsolicited_logon_response_is_ignored() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());
        let packet = logon_ok_packet();

        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 0)
                .await
        );

        assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
        assert!(client.steam_id().is_none());
        assert!(client.session_id().is_none());
        assert!(client.cell_id().is_none());
        assert!(!client.logon_pending.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn logon_response_after_a_sent_logon_installs_the_session_once() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());
        let (outbound, mut queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);

        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);
        client.send(&logon).expect("a queued logon sends");
        assert!(client.logon_pending.load(Ordering::SeqCst));
        assert!(queued.try_recv().is_ok());

        let packet = logon_ok_packet();
        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 0)
                .await
        );

        assert_eq!(1, dispatcher.received.load(Ordering::SeqCst));
        assert!(!client.logon_pending.load(Ordering::SeqCst));
        assert_eq!(Some(SteamID::from_id(76561198000000000)), client.steam_id());
        assert_eq!(Some(42), client.session_id());
        assert_eq!(Some(7), client.cell_id());

        // A replayed response is unsolicited now and must not change anything.
        *client.steam_id.write() = None;
        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 0)
                .await
        );
        assert_eq!(1, dispatcher.received.load(Ordering::SeqCst));
        assert!(client.steam_id().is_none());
    }

    #[tokio::test]
    async fn game_server_logon_response_after_a_sent_logon_installs_the_session() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());
        let (outbound, mut queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);

        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogonGameServer);
        client
            .send(&logon)
            .expect("a queued game server logon sends");
        assert!(client.logon_pending.load(Ordering::SeqCst));
        assert!(queued.try_recv().is_ok());

        let packet = logon_ok_packet();
        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 0)
                .await
        );

        assert_eq!(1, dispatcher.received.load(Ordering::SeqCst));
        assert!(!client.logon_pending.load(Ordering::SeqCst));
        assert_eq!(Some(SteamID::from_id(76561198000000000)), client.steam_id());
        assert_eq!(Some(42), client.session_id());
        assert_eq!(Some(7), client.cell_id());
    }

    #[tokio::test]
    async fn unsolicited_non_proto_logon_response_is_ignored() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());
        let packet = non_proto_logon_ok_packet();
        assert!(!packet.is_proto());

        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 0)
                .await
        );

        assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
        assert!(client.steam_id().is_none());
        assert!(client.session_id().is_none());
        assert!(client.cell_id().is_none());
        assert!(!client.logon_pending.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn non_proto_logon_response_after_a_sent_logon_is_ignored() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());
        let (outbound, mut queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);

        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);
        client.send(&logon).expect("a queued logon sends");
        assert!(queued.try_recv().is_ok());

        // A legacy reply cannot answer the proto logon this crate sent; it is
        // dropped and does not reach the handlers.
        let legacy = non_proto_logon_ok_packet();
        assert!(
            client
                .dispatch_client_msg(Some(&legacy as &dyn IPacketMsg), 0, 0)
                .await
        );
        assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
        assert!(client.steam_id().is_none());
        assert!(client.session_id().is_none());
        assert!(client.cell_id().is_none());
        assert!(client.logon_pending.load(Ordering::SeqCst));

        // The forged legacy reply did not settle the pending logon, so the
        // genuine proto response still completes it.
        let packet = logon_ok_packet();
        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 0)
                .await
        );
        assert_eq!(1, dispatcher.received.load(Ordering::SeqCst));
        assert_eq!(Some(42), client.session_id());
    }

    #[tokio::test]
    async fn unsolicited_and_legacy_logon_responses_post_no_logged_on_callback() {
        let steam_client = SteamClient::new();
        let dispatcher = Arc::new(SteamClientDispatcher {
            client: steam_client.clone(),
        });
        let cm = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher,
        ));

        // No logon sent yet: a legacy response posts nothing.
        let legacy = non_proto_logon_ok_packet();
        assert!(
            cm.dispatch_client_msg(Some(&legacy as &dyn IPacketMsg), 0, 0)
                .await
        );
        assert!(steam_client.get_callback().is_none());
        assert!(cm.steam_id().is_none());

        // With a proto logon in flight, a legacy response still posts nothing
        // and leaves the logon pending.
        let (outbound, _queued) = mpsc::unbounded_channel();
        *cm.outbound.write() = Some(outbound);
        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);
        cm.send(&logon).expect("a queued logon sends");
        assert!(
            cm.dispatch_client_msg(Some(&legacy as &dyn IPacketMsg), 0, 0)
                .await
        );
        assert!(steam_client.get_callback().is_none());
        assert!(cm.steam_id().is_none());
        assert!(cm.logon_pending.load(Ordering::SeqCst));

        // The genuine proto response reaches SteamUser and posts
        // LoggedOnCallback.
        let proto = logon_ok_packet();
        assert!(
            cm.dispatch_client_msg(Some(&proto as &dyn IPacketMsg), 0, 0)
                .await
        );
        let callback = steam_client
            .get_callback()
            .expect("a LoggedOnCallback is posted");
        assert!(callback
            .as_any()
            .downcast_ref::<LoggedOnCallback>()
            .is_some());
        assert_eq!(Some(42), cm.session_id());
    }

    #[tokio::test]
    async fn unsolicited_session_token_is_ignored_and_first_logon_token_is_accepted_once() {
        let steam_client = SteamClient::new();
        let client = steam_client.cm_client().clone();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);

        // No logon was sent: an unsolicited token neither stores nor posts.
        let unsolicited = session_token_packet(111);
        assert!(
            client
                .dispatch_client_msg(Some(&unsolicited as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(0, client.session_token());
        assert!(steam_client.get_callback().is_none());

        let (outbound, _queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);
        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);
        client.send(&logon).expect("a queued logon sends");

        // The first token after the logon is accepted and posts one callback.
        assert!(
            client
                .dispatch_client_msg(Some(&unsolicited as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(111, client.session_token());
        let callback = steam_client
            .get_callback()
            .expect("the accepted token posts SessionTokenCallback");
        let callback = callback
            .as_any()
            .downcast_ref::<SessionTokenCallback>()
            .expect("the callback is a SessionTokenCallback");
        assert_eq!(111, callback.session_token());

        // A repeated/replayed token is ignored and posts nothing.
        let replay = session_token_packet(222);
        assert!(
            client
                .dispatch_client_msg(Some(&replay as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(111, client.session_token());
        assert!(steam_client.get_callback().is_none());
    }

    #[tokio::test]
    async fn session_token_flood_in_a_multi_posts_one_callback() {
        let steam_client = SteamClient::new();
        let client = steam_client.cm_client().clone();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);
        client.logon_pending.store(true, Ordering::SeqCst);

        let tokened = sub_messages(
            &(0..8u64)
                .map(|index| session_token_packet(1000 + index).get_data().to_vec())
                .collect::<Vec<_>>(),
        );
        let packet = multi_packet(gzip(&tokened), tokened.len() as u32);
        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(1000, client.session_token());
        let mut tokens = Vec::new();
        while let Some(callback) = steam_client.get_callback() {
            if let Some(callback) = callback.as_any().downcast_ref::<SessionTokenCallback>() {
                tokens.push(callback.session_token());
            }
        }
        assert_eq!(vec![1000], tokens);
    }

    #[tokio::test]
    async fn session_token_clears_on_logoff_and_teardown() {
        let steam_client = SteamClient::new();
        let client = steam_client.cm_client().clone();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);

        let (outbound, _queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);
        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);
        client.send(&logon).expect("a queued logon sends");
        let token = session_token_packet(333);
        assert!(
            client
                .dispatch_client_msg(Some(&token as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(333, client.session_token());

        let logoff = logged_off_packet(EResult::OK);
        assert!(
            !client
                .dispatch_client_msg(Some(&logoff as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(0, client.session_token());
        assert!(!client.session_token.lock().accepted);

        // The teardown path resets it too.
        let steam_client = SteamClient::new();
        let client = steam_client.cm_client().clone();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);
        let (outbound, _queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);
        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);
        client.send(&logon).expect("a queued logon sends");
        assert!(
            client
                .dispatch_client_msg(Some(&token as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(333, client.session_token());
        client.disconnect_with(false).await;
        assert_eq!(0, client.session_token());
        assert!(!client.session_token.lock().accepted);
    }

    #[tokio::test]
    async fn a_new_logon_in_the_same_generation_rearms_session_token_acceptance() {
        let steam_client = SteamClient::new();
        let client = steam_client.cm_client().clone();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);

        let (outbound, _queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);
        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);

        client.send(&logon).expect("a queued logon sends");
        let first = session_token_packet(111);
        assert!(
            client
                .dispatch_client_msg(Some(&first as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(111, client.session_token());
        assert!(steam_client.get_callback().is_some());

        // Arming another logon starts a fresh token acceptance cycle.
        client.send(&logon).expect("a second queued logon sends");
        assert_eq!(0, client.session_token());
        assert!(!client.session_token.lock().accepted);

        let second = session_token_packet(222);
        assert!(
            client
                .dispatch_client_msg(Some(&second as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(222, client.session_token());
        let callback = steam_client
            .get_callback()
            .expect("the second logon's token posts a callback");
        let callback = callback
            .as_any()
            .downcast_ref::<SessionTokenCallback>()
            .expect("the callback is a SessionTokenCallback");
        assert_eq!(222, callback.session_token());
    }

    #[tokio::test]
    async fn failed_logon_without_outbound_preserves_session_token_state() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher);
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);

        let (outbound, _queued) = mpsc::unbounded_channel();
        *client.outbound.write() = Some(outbound);
        let logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);
        client.send(&logon).expect("a queued logon sends");
        let token = session_token_packet(444);
        assert!(
            client
                .dispatch_client_msg(Some(&token as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(444, client.session_token());

        *client.outbound.write() = None;
        assert!(matches!(
            client.send(&logon),
            Err(SteamError::Connection(_))
        ));
        assert_eq!(444, client.session_token());
        let state = client.session_token.lock();
        assert!(state.accepted);
        assert!(state.callback_pending);
    }

    #[tokio::test]
    async fn logged_off_clears_the_session_and_closes_the_connection() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());
        client.generation.store(1, Ordering::SeqCst);
        client.is_connected.store(true, Ordering::SeqCst);
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.session_id.write() = Some(42);
        *client.steam_id.write() = Some(SteamID::from_id(76561198000000000));
        *client.cell_id.write() = Some(7);

        let packet = logged_off_packet(EResult::OK);

        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(1, dispatcher.received.load(Ordering::SeqCst));
        assert!(!client.logon_pending.load(Ordering::SeqCst));
        assert!(client.session_id().is_none());
        assert!(client.steam_id().is_none());
        assert!(client.cell_id().is_none());
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn unsolicited_logoff_without_logon_posts_no_callback_and_keeps_the_connection() {
        let steam_client = SteamClient::new();
        let client = steam_client.cm_client().clone();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);

        let packet = logged_off_packet(EResult::LoggedInElsewhere);
        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert!(steam_client.get_callback().is_none());
        assert!(connection.disconnects().is_empty());
        assert!(client.is_connected());
        assert!(client.session_id().is_none());
        assert!(client.steam_id().is_none());
        assert!(!client.logon_pending.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn logged_off_accepts_a_logon_that_is_only_pending() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, _second) = client_with_two_servers(dispatcher.clone());
        client.logon_pending.store(true, Ordering::SeqCst);

        let packet = logged_off_packet(EResult::OK);
        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(
            vec![
                "msg:ClientLoggedOff".to_owned(),
                "disconnected:false".to_owned()
            ],
            dispatcher.events()
        );
        assert_eq!(vec![false], connection.disconnects());
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn logged_off_is_dispatched_before_the_connection_is_torn_down() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.session_id.write() = Some(42);
        *client.steam_id.write() = Some(SteamID::from_id(76561198000000000));
        *client.cell_id.write() = Some(7);

        let packet = logged_off_packet(EResult::LoggedInElsewhere);
        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(
            vec![
                "msg:ClientLoggedOff".to_owned(),
                "disconnected:false".to_owned()
            ],
            dispatcher.events()
        );
        assert_eq!(vec![false], connection.disconnects());
        assert!(!client.is_connected());
        assert!(!client.logon_pending.load(Ordering::SeqCst));
        assert!(client.session_id().is_none());
        assert!(client.steam_id().is_none());
        assert!(client.cell_id().is_none());
    }

    #[tokio::test]
    async fn account_level_logoff_does_not_mark_the_server_bad() {
        for result in [
            EResult::OK,
            EResult::LoggedInElsewhere,
            EResult::AccountDisabled,
        ] {
            let dispatcher = Arc::new(RecordingDispatcher::default());
            let (client, _connection, first, _second) = client_with_two_servers(dispatcher);
            client.logon_pending.store(true, Ordering::SeqCst);

            let packet = logged_off_packet(result);
            assert!(
                !client
                    .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                    .await
            );

            assert_eq!(
                Some(ServerRecord::new(
                    first.endpoint().clone(),
                    ProtocolTypes::TCP
                )),
                client
                    .servers()
                    .get_next_server_candidate(ProtocolTypes::TCP),
                "{result:?} is an account-level logoff and must not penalize the CM"
            );
        }
    }

    #[tokio::test]
    async fn logoff_requesting_another_cm_marks_the_server_bad_once() {
        for result in [EResult::TryAnotherCM, EResult::ServiceUnavailable] {
            let dispatcher = Arc::new(RecordingDispatcher::default());
            let (client, _connection, _first, second) = client_with_two_servers(dispatcher);
            client.logon_pending.store(true, Ordering::SeqCst);

            let packet = logged_off_packet(result);
            assert!(
                !client
                    .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                    .await
            );

            assert_eq!(
                Some(ServerRecord::new(
                    second.endpoint().clone(),
                    ProtocolTypes::TCP
                )),
                client
                    .servers()
                    .get_next_server_candidate(ProtocolTypes::TCP),
                "{result:?} must mark the current CM bad so the next one is tried"
            );
            assert!(!client.is_connected());
            // The logoff's teardown ran once and consumed the pending
            // disconnect; asking for it again is a no-op.
            assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
            assert!(!client.logoff_pending(1));
            client.disconnect_after_logoff(1).await;
            client.disconnect_with(false).await;
            assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
            assert_eq!(
                Some(ServerRecord::new(
                    second.endpoint().clone(),
                    ProtocolTypes::TCP
                )),
                client
                    .servers()
                    .get_next_server_candidate(ProtocolTypes::TCP)
            );
        }
    }

    #[tokio::test]
    async fn logoff_in_a_multi_stops_dispatch_and_does_not_forward_later_packets() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);
        client.logon_pending.store(true, Ordering::SeqCst);

        let body = sub_messages(&[
            logged_off_packet(EResult::OK).get_data().to_vec(),
            heartbeat_bytes(),
            heartbeat_bytes(),
        ]);
        let packet = multi_packet(gzip(&body), body.len() as u32);

        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        // The logoff's deferred disconnect tears the session down and returns
        // false, so the remaining sub-messages and the Multi itself are never
        // forwarded.
        assert_eq!(
            vec![
                "msg:ClientLoggedOff".to_owned(),
                "disconnected:false".to_owned()
            ],
            dispatcher.events()
        );
        assert_eq!(vec![false], connection.disconnects());
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn duplicate_logoffs_post_only_one_logged_off_callback() {
        let steam_client = SteamClient::new();
        let client = steam_client.cm_client().clone();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, record);
        client.logon_pending.store(true, Ordering::SeqCst);

        let body = sub_messages(&[
            logged_off_packet(EResult::LoggedInElsewhere)
                .get_data()
                .to_vec(),
            logged_off_packet(EResult::LoggedInElsewhere)
                .get_data()
                .to_vec(),
        ]);
        let packet = multi_packet(gzip(&body), body.len() as u32);

        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        // A standalone duplicate on the same generation is dropped before it
        // reaches the handlers too.
        let duplicate = logged_off_packet(EResult::LoggedInElsewhere);
        assert!(
            !client
                .dispatch_client_msg(Some(&duplicate as &dyn IPacketMsg), 0, 1)
                .await
        );

        let mut order = Vec::new();
        while let Some(callback) = steam_client.get_callback() {
            if callback.as_any().is::<LoggedOffCallback>() {
                order.push("logged_off");
            } else if callback.as_any().is::<DisconnectedCallback>() {
                order.push("disconnected");
            }
        }

        assert_eq!(vec!["logged_off", "disconnected"], order);
    }

    #[tokio::test]
    async fn a_multi_without_a_logoff_still_dispatches_and_keeps_the_connection() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, _second) = client_with_two_servers(dispatcher.clone());

        let body = sub_messages(&[heartbeat_bytes(), heartbeat_bytes()]);
        let packet = multi_packet(gzip(&body), body.len() as u32);

        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(
            vec![
                "msg:ClientHeartBeat".to_owned(),
                "msg:ClientHeartBeat".to_owned(),
                "msg:Multi".to_owned()
            ],
            dispatcher.events()
        );
        assert!(connection.disconnects().is_empty());
        assert!(client.is_connected());
    }

    #[tokio::test]
    async fn dispatch_for_a_stale_generation_has_no_side_effects() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, _second) = client_with_two_servers(dispatcher.clone());
        client.generation.store(2, Ordering::SeqCst);
        client.reset_logoff_state(2);
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.session_id.write() = Some(42);

        let packet = logged_off_packet(EResult::TryAnotherCM);
        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );
        client.disconnect_after_logoff(1).await;

        assert!(dispatcher.events().is_empty());
        assert!(connection.disconnects().is_empty());
        assert!(client.is_connected());
        assert!(client.logon_pending.load(Ordering::SeqCst));
        assert_eq!(Some(42), client.session_id());
        assert_eq!(0, client.announced_generation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_superseded_logoff_dispatch_does_not_disconnect_the_new_session() {
        let dispatcher = Arc::new(GatedDispatcher::new());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        let old_connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        let factory_connection = new_connection.clone();

        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        attach_connection(&client, &old_connection, first);
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.session_id.write() = Some(42);

        let factory: ConnectionFactory = Arc::new(
            move |_client: &CMClient, _record: &ServerRecord, _protocol: ProtocolTypes| {
                let connection: Arc<dyn Connection> = factory_connection.clone();
                Ok(connection)
            },
        );
        *client.connection_factory.write() = Some(factory);

        let logoff = logged_off_packet(EResult::LoggedInElsewhere);
        let dispatching_client = client.clone();
        let old_dispatch = tokio::spawn(async move {
            dispatching_client
                .dispatch_client_msg(Some(&logoff as &dyn IPacketMsg), 0, 1)
                .await
        });

        // Wait until the old session's logoff has reached the dispatcher, then
        // reconnect from another task: `connect` tears generation 1 down,
        // bumps to generation 2 and installs a fresh connection.
        dispatcher.reached.notified().await;
        client
            .connect(Some(second))
            .await
            .expect("the new session connects");
        assert_eq!(2, client.generation.load(Ordering::SeqCst));

        dispatcher.release.notify_one();
        assert!(!old_dispatch.await.expect("the old dispatch task finishes"));

        // The pending logoff owns the disconnect of generation 1 even though
        // `connect` ran it: it is reported as server-initiated.
        assert_eq!(vec![false], old_connection.disconnects());
        assert!(
            new_connection.disconnects().is_empty(),
            "the stale logoff must not disconnect the new session"
        );
        assert_eq!(
            vec![
                "msg:ClientLoggedOff".to_owned(),
                "disconnected:false".to_owned()
            ],
            dispatcher.events()
        );
        assert!(client.connection.read().is_some());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(!client.logoff_already_handled(2));
        assert!(!client.take_pending_logoff(2));
    }

    #[tokio::test]
    async fn malformed_logged_off_handler_error_does_not_mark_the_server_bad() {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        configuration
            .server_list()
            .replace_list(vec![first.clone(), second.clone()], false)
            .expect("the test server list is replaced");
        let steam_client = SteamClient::with_configuration_and_identifier(configuration, "test");
        let client = steam_client.cm_client().clone();
        let connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, first.clone());
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.session_id.write() = Some(42);

        let packet = malformed_logged_off_packet();
        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(
            Some(ServerRecord::new(
                first.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "a malformed logoff must not penalize the CM"
        );
        assert_eq!(vec![false], connection.disconnects());
        assert!(!client.is_connected());
        assert!(!client.logon_pending.load(Ordering::SeqCst));
        assert!(client.session_id().is_none());

        let mut logged_off = 0usize;
        let mut disconnected = 0usize;
        while let Some(callback) = steam_client.get_callback() {
            if callback.as_any().is::<LoggedOffCallback>() {
                logged_off += 1;
            } else if let Some(disconnected_callback) =
                callback.as_any().downcast_ref::<DisconnectedCallback>()
            {
                disconnected += 1;
                assert!(!disconnected_callback.user_initiated());
            }
        }
        assert_eq!(0, logged_off);
        assert_eq!(1, disconnected);
    }

    /// A handler that signals when it is reached, waits to be released, then
    /// fails like a buggy handler would.
    struct GatedFailingHandler {
        reached: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ClientMsgHandler for GatedFailingHandler {
        async fn handle_msg(
            &self,
            _client: &SteamClient,
            _packet: &dyn IPacketMsg,
        ) -> SteamResult<()> {
            self.reached.notify_one();
            self.release.notified().await;
            Err(SteamError::InvalidArgument(
                "handler failure under test".to_owned(),
            ))
        }
    }

    /// A handler that always fails.
    struct FailingHandler;

    #[async_trait]
    impl ClientMsgHandler for FailingHandler {
        async fn handle_msg(
            &self,
            _client: &SteamClient,
            _packet: &dyn IPacketMsg,
        ) -> SteamResult<()> {
            Err(SteamError::InvalidArgument(
                "handler failure under test".to_owned(),
            ))
        }
    }

    /// Reacts to `ClientLoggedOff` the way an application woken by
    /// `LoggedOffCallback` does: by immediately connecting to another CM.
    struct ReconnectOnLogoffHandler {
        next: ServerRecord,
    }

    #[async_trait]
    impl ClientMsgHandler for ReconnectOnLogoffHandler {
        async fn handle_msg(
            &self,
            client: &SteamClient,
            packet: &dyn IPacketMsg,
        ) -> SteamResult<()> {
            if packet.msg_type() == EMsg::ClientLoggedOff {
                client.cm_client().connect(Some(self.next.clone())).await?;
            }
            Ok(())
        }
    }

    fn dyn_connection_factory(connection: Arc<dyn Connection>) -> ConnectionFactory {
        Arc::new(
            move |_client: &CMClient, _record: &ServerRecord, _protocol: ProtocolTypes| {
                Ok(connection.clone())
            },
        )
    }

    fn new_connection_factory(connection: &Arc<TestConnection>) -> ConnectionFactory {
        let connection: Arc<dyn Connection> = connection.clone();
        dyn_connection_factory(connection)
    }

    #[tokio::test]
    async fn stale_handler_error_does_not_disconnect_the_new_session() {
        let dispatcher = Arc::new(GatedDispatcher::failing());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        configuration
            .server_list()
            .replace_list(vec![first.clone(), second.clone()], false)
            .expect("the test server list is replaced");
        let old_connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));

        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        attach_connection(&client, &old_connection, first.clone());
        client.servers().mark_server_as_bad(&first);
        *client.session_id.write() = Some(42);
        *client.connection_factory.write() = Some(new_connection_factory(&new_connection));

        let heartbeat = heartbeat_packet();
        let dispatching_client = client.clone();
        let old_dispatch = tokio::spawn(async move {
            dispatching_client
                .dispatch_client_msg(Some(&heartbeat as &dyn IPacketMsg), 0, 1)
                .await
        });

        // Hold the old session's message in the dispatcher, then reconnect so
        // the dispatch is stale before the handler error is reported.
        dispatcher.reached.notified().await;
        client
            .connect(Some(second.clone()))
            .await
            .expect("the new session connects");
        assert_eq!(2, client.generation.load(Ordering::SeqCst));

        dispatcher.release.notify_one();
        assert!(!old_dispatch.await.expect("the old dispatch task finishes"));

        assert_eq!(vec![true], old_connection.disconnects());
        assert!(
            new_connection.disconnects().is_empty(),
            "the stale handler error must not disconnect the new session"
        );
        assert!(client.connection.read().is_some());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "the stale handler error must not mark the new session's CM bad"
        );
        assert_eq!(
            vec![
                "msg:ClientHeartBeat".to_owned(),
                "disconnected:true".to_owned()
            ],
            dispatcher.events()
        );
    }

    #[tokio::test]
    async fn stale_steam_client_handler_error_leaves_the_new_session_intact() {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        configuration
            .server_list()
            .replace_list(vec![first.clone(), second.clone()], false)
            .expect("the test server list is replaced");
        let steam_client = SteamClient::with_configuration_and_identifier(configuration, "test");
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        steam_client
            .add_handler(GatedFailingHandler {
                reached: reached.clone(),
                release: release.clone(),
            })
            .expect("the failing handler registers");
        let client = steam_client.cm_client().clone();

        let old_connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        attach_connection(&client, &old_connection, first.clone());
        client.servers().mark_server_as_bad(&first);
        *client.session_id.write() = Some(42);
        *client.connection_factory.write() = Some(new_connection_factory(&new_connection));

        let heartbeat = heartbeat_packet();
        let dispatching_client = client.clone();
        let old_dispatch = tokio::spawn(async move {
            dispatching_client
                .dispatch_client_msg(Some(&heartbeat as &dyn IPacketMsg), 0, 1)
                .await
        });

        // Let the real `SteamClient` handler pipeline reach the failing
        // handler, then reconnect so the handler error belongs to a superseded
        // session.
        reached.notified().await;
        client
            .connect(Some(second.clone()))
            .await
            .expect("the new session connects");
        release.notify_one();
        assert!(!old_dispatch.await.expect("the old dispatch task finishes"));

        assert_eq!(vec![true], old_connection.disconnects());
        assert!(
            new_connection.disconnects().is_empty(),
            "the stale handler error must not disconnect the new session"
        );
        assert!(client.connection.read().is_some());
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "the stale handler error must not mark the new session's CM bad"
        );

        // Only the reconnect's teardown of session 1 was announced.
        let mut disconnected = Vec::new();
        while let Some(callback) = steam_client.get_callback() {
            if let Some(callback) = callback.as_any().downcast_ref::<DisconnectedCallback>() {
                disconnected.push(callback.user_initiated());
            }
        }
        assert_eq!(vec![true], disconnected);
    }

    #[tokio::test]
    async fn stale_malformed_packet_does_not_disconnect_the_new_session() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, second) = client_with_two_servers(dispatcher);
        client.generation.store(2, Ordering::SeqCst);
        client.reset_logoff_state(2);
        client.servers().mark_server_as_bad(&second);
        *client.session_id.write() = Some(42);

        assert!(!client.dispatch_client_msg(None, 0, 1).await);

        assert!(connection.disconnects().is_empty());
        assert!(client.is_connected());
        assert!(client.connection.read().is_some());
        assert_eq!(Some(42), client.session_id());
        assert_eq!(0, client.announced_generation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn stale_server_unavailable_does_not_disconnect_the_new_session() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, _second) = client_with_two_servers(dispatcher);
        client.generation.store(2, Ordering::SeqCst);
        client.reset_logoff_state(2);
        *client.session_id.write() = Some(42);

        let packet = PacketClientMsgProtobuf::new(
            EMsg::ClientServerUnavailable,
            ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientServerUnavailable)
                .serialize(),
        )
        .expect("a serialized server unavailable message is a valid packet");

        assert!(!client.handle_server_unavailable(&packet, 1).await);

        assert!(connection.disconnects().is_empty());
        assert!(client.is_connected());
        assert!(client.connection.read().is_some());
        assert_eq!(Some(42), client.session_id());
        assert_eq!(0, client.announced_generation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn server_unavailable_disconnects_without_forwarding_the_packet() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, second) = client_with_two_servers(dispatcher.clone());
        client.logon_pending.store(true, Ordering::SeqCst);

        let packet = PacketClientMsgProtobuf::new(
            EMsg::ClientServerUnavailable,
            ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientServerUnavailable)
                .serialize(),
        )
        .expect("a serialized server unavailable message is a valid packet");

        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(vec![false], connection.disconnects());
        assert!(!client.is_connected());
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "an accepted server-unavailable notice must mark the CM bad"
        );
    }

    #[tokio::test]
    async fn server_unavailable_before_logon_is_ignored() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, first, _second) = client_with_two_servers(dispatcher.clone());
        let packet = server_unavailable_packet();

        assert!(
            client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert!(dispatcher.events().is_empty());
        assert!(connection.disconnects().is_empty());
        assert!(client.is_connected());
        assert_eq!(0, client.server_unavailable.lock().accepted);
        assert_eq!(
            Some(ServerRecord::new(
                first.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "an unsolicited notice before logon must not penalize the CM"
        );
    }

    #[tokio::test]
    async fn repeated_server_unavailable_notices_are_ignored_per_session() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, _first, second) = client_with_two_servers(dispatcher.clone());
        client.logon_pending.store(true, Ordering::SeqCst);
        let packet = server_unavailable_packet();

        assert!(
            !client
                .dispatch_client_msg(Some(&packet as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert_eq!(vec![false], connection.disconnects());
        assert_eq!(1, client.server_unavailable.lock().accepted);

        // Even if a session-looking state is present again in the same
        // generation, a repeat notice must not disconnect again.
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.session_id.write() = Some(42);
        assert!(client.handle_server_unavailable(&packet, 1).await);
        assert_eq!(vec![false], connection.disconnects());
        assert_eq!(1, client.server_unavailable.lock().accepted);
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP)
        );
    }

    #[tokio::test]
    async fn stale_connected_event_is_ignored() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, first, second) = client_with_two_servers(dispatcher.clone());
        client.servers().mark_server_as_bad(&first);
        client.generation.store(2, Ordering::SeqCst);
        client.connected_handled.store(false, Ordering::SeqCst);
        client.is_connected.store(false, Ordering::SeqCst);

        let connection: Arc<dyn Connection> = connection;
        client.handle_connected(&connection, 1).await;

        assert!(!client.connected_handled.load(Ordering::SeqCst));
        assert!(!client.is_connected());
        assert!(dispatcher.events().is_empty());
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "a stale Connected event must not mark the first CM good again"
        );
    }

    #[tokio::test]
    async fn handler_error_marks_the_current_server_bad() {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        configuration
            .server_list()
            .replace_list(vec![first.clone(), second.clone()], false)
            .expect("the test server list is replaced");
        let steam_client = SteamClient::with_configuration_and_identifier(configuration, "test");
        steam_client
            .add_handler(FailingHandler)
            .expect("the failing handler registers");
        let client = steam_client.cm_client().clone();
        let connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        attach_connection(&client, &connection, first.clone());

        let heartbeat = heartbeat_packet();
        assert!(
            !client
                .dispatch_client_msg(Some(&heartbeat as &dyn IPacketMsg), 0, 1)
                .await
        );

        assert_eq!(vec![false], connection.disconnects());
        assert!(!client.is_connected());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "a handler error penalizes the CM it happened on"
        );

        let mut disconnected = 0usize;
        while let Some(callback) = steam_client.get_callback() {
            if let Some(callback) = callback.as_any().downcast_ref::<DisconnectedCallback>() {
                assert!(!callback.user_initiated());
                disconnected += 1;
            }
        }
        assert_eq!(1, disconnected);
    }

    #[tokio::test]
    async fn connect_from_the_logoff_handler_keeps_the_logoff_reason_and_penalty() {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        configuration
            .server_list()
            .replace_list(vec![first.clone(), second.clone()], false)
            .expect("the test server list is replaced");
        let steam_client = SteamClient::with_configuration_and_identifier(configuration, "test");
        steam_client
            .add_handler(ReconnectOnLogoffHandler {
                next: second.clone(),
            })
            .expect("the reconnecting handler registers");
        let client = steam_client.cm_client().clone();

        let old_connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        attach_connection(&client, &old_connection, first.clone());
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.session_id.write() = Some(42);
        *client.connection_factory.write() = Some(new_connection_factory(&new_connection));

        let logoff = logged_off_packet(EResult::TryAnotherCM);
        assert!(
            !client
                .dispatch_client_msg(Some(&logoff as &dyn IPacketMsg), 0, 1)
                .await
        );

        // The penalty was applied even though the handler reconnected before
        // the deferred disconnect ran.
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "TryAnotherCM must still mark the first CM bad"
        );
        assert_eq!(vec![false], old_connection.disconnects());
        assert!(
            new_connection.disconnects().is_empty(),
            "the deferred logoff disconnect must not touch the new session"
        );
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());
        assert!(!client.logoff_already_handled(2));
        assert!(!client.logoff_pending(2));

        let mut order = Vec::new();
        while let Some(callback) = steam_client.get_callback() {
            if callback.as_any().is::<LoggedOffCallback>() {
                order.push("logged_off");
            } else if let Some(disconnected) =
                callback.as_any().downcast_ref::<DisconnectedCallback>()
            {
                order.push(if disconnected.user_initiated() {
                    "disconnected:user"
                } else {
                    "disconnected:server"
                });
            }
        }
        assert_eq!(vec!["logged_off", "disconnected:server"], order);
    }

    /// A connection whose `disconnect` blocks until released, so a teardown can
    /// be held while it is closing the transport.
    struct GatedDisconnectConnection {
        inner: Arc<TestConnection>,
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
        disconnects: Mutex<Vec<bool>>,
    }

    impl GatedDisconnectConnection {
        fn new(end_point: SocketAddr) -> Arc<Self> {
            Arc::new(Self {
                inner: TestConnection::new(end_point),
                reached: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                disconnects: Mutex::new(Vec::new()),
            })
        }

        fn disconnects(&self) -> Vec<bool> {
            self.disconnects.lock().expect("disconnect lock").clone()
        }
    }

    #[async_trait]
    impl IConnection for GatedDisconnectConnection {
        fn current_end_point(&self) -> Option<SocketAddr> {
            self.inner.current_end_point()
        }

        fn protocol_types(&self) -> ProtocolTypes {
            self.inner.protocol_types()
        }

        async fn connect(
            &self,
            end_point: SocketAddr,
            timeout: Duration,
        ) -> Result<(), SteamError> {
            self.inner.connect(end_point, timeout).await
        }

        async fn disconnect(&self, user_initiated: bool) {
            self.disconnects
                .lock()
                .expect("disconnect lock")
                .push(user_initiated);
            self.reached.notify_one();
            self.release.notified().await;
        }

        async fn send(&self, data: Bytes) -> Result<(), SteamError> {
            self.inner.send(data).await
        }

        fn local_ip(&self) -> Option<IpAddr> {
            self.inner.local_ip()
        }
    }

    impl ConnectionEvents for GatedDisconnectConnection {
        fn events(&self) -> mpsc::Receiver<ConnectionEvent> {
            self.inner.events()
        }

        fn net_msg_received(&self) -> tokio::sync::broadcast::Receiver<NetMsgEventArgs> {
            self.inner.net_msg_received()
        }

        fn connected(&self) -> tokio::sync::broadcast::Receiver<()> {
            self.inner.connected()
        }

        fn disconnected(&self) -> tokio::sync::broadcast::Receiver<DisconnectedEventArgs> {
            self.inner.disconnected()
        }
    }

    #[tokio::test]
    async fn connect_waits_for_an_in_flight_teardown_before_installing_the_new_session() {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        configuration
            .server_list()
            .replace_list(vec![first.clone(), second.clone()], false)
            .expect("the test server list is replaced");
        let steam_client = SteamClient::with_configuration_and_identifier(configuration, "test");
        let client = steam_client.cm_client().clone();

        let gated = GatedDisconnectConnection::new(
            first.end_point().expect("socket server has an address"),
        );
        client.generation.store(1, Ordering::SeqCst);
        client.is_connected.store(true, Ordering::SeqCst);
        *client.current_record.write() = Some(first.clone());
        *client.connection.write() = Some(gated.clone());

        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        let factory_called = Arc::new(AtomicBool::new(false));
        let factory_flag = factory_called.clone();
        let factory_connection = new_connection.clone();
        let factory: ConnectionFactory = Arc::new(
            move |_client: &CMClient, _record: &ServerRecord, _protocol: ProtocolTypes| {
                factory_flag.store(true, Ordering::SeqCst);
                let connection: Arc<dyn Connection> = factory_connection.clone();
                Ok(connection)
            },
        );
        *client.connection_factory.write() = Some(factory);

        // Generation 1's teardown claims the announcement and blocks inside
        // `connection.disconnect`.
        let tearing_down = client.clone();
        let teardown_task = tokio::spawn(async move {
            tearing_down.disconnect_with(false).await;
        });
        gated.reached.notified().await;

        // Reconnecting must wait for that teardown to finish announcing before
        // it installs generation 2.
        let connecting = client.clone();
        let second_record = second.clone();
        let mut connect_task =
            tokio::spawn(async move { connecting.connect(Some(second_record)).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut connect_task)
                .await
                .is_err(),
            "connect must wait for the in-flight teardown"
        );
        assert!(!factory_called.load(Ordering::SeqCst));
        assert_eq!(1, client.generation.load(Ordering::SeqCst));

        gated.release.notify_one();
        teardown_task.await.expect("the teardown task finishes");
        connect_task
            .await
            .expect("the connect task finishes")
            .expect("the new session connects");
        assert!(factory_called.load(Ordering::SeqCst));

        // The old disconnect was announced before generation 2 was installed.
        let mut callbacks = Vec::new();
        while let Some(callback) = steam_client.get_callback() {
            if let Some(disconnected) = callback.as_any().downcast_ref::<DisconnectedCallback>() {
                callbacks.push(disconnected.user_initiated());
            }
        }
        assert_eq!(vec![false], callbacks);
        assert_eq!(vec![false], gated.disconnects());
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());

        // The new session's job bookkeeping is untouched by the old teardown.
        steam_client.job_manager().set_timeouts_enabled(true);
        let job_id = JobID::from_value(0x5EED);
        let _job = steam_client
            .job_manager()
            .start_job::<DisconnectedCallback>(job_id);
        assert!(steam_client.job_manager().is_job_pending(job_id));
        assert!(steam_client.job_manager().timeouts_enabled());
    }

    /// Waits until the dispatch loop has handled the current session's
    /// `Connected` event.
    async fn wait_until_connected(client: &CMClient) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !client.is_connected() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the client reports itself connected");
    }

    #[tokio::test]
    async fn disconnect_during_server_close_releases_the_connection() {
        let dispatcher = Arc::new(GatedDispatcher::new());
        let record = socket_record([127, 0, 0, 1], 27017);
        let end_point = record.end_point().expect("socket server has an address");
        let connection = TestConnection::new(end_point);
        let connection_dyn: Arc<dyn Connection> = connection.clone();
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));
        *client.connection_factory.write() = Some(dyn_connection_factory(connection_dyn.clone()));

        client
            .connect(Some(record))
            .await
            .expect("the session connects");
        connection.events.emit_connected().await;
        wait_until_connected(&client).await;

        // The server closes while a received message is still being handled:
        // the server-close event is queued behind it, so its teardown has not
        // run yet and the client still reports itself connected.
        connection
            .events
            .emit_net_msg_received(NetMsgEventArgs::new(heartbeat_bytes(), end_point))
            .await;
        dispatcher.reached.notified().await;
        connection
            .events
            .emit_disconnected(DisconnectedEventArgs::new(false))
            .await;
        assert!(
            client.is_connected(),
            "teardown already finished, race window missed"
        );
        assert!(client.connection.read().is_some());

        // The user disconnects while the server close is still queued. The
        // disconnect must release the connection and announce itself as
        // user-initiated without waiting for the transport to raise a
        // `Disconnected` event.
        client.disconnect().await;

        assert!(!client.is_connected());
        assert!(client.connection.read().is_none());
        assert!(client.outbound.read().is_none());
        assert_eq!(vec![true], connection.disconnects());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        let expected_events = vec![
            "msg:ClientHeartBeat".to_owned(),
            "disconnected:true".to_owned(),
        ];
        assert_eq!(expected_events, dispatcher.events());

        // Resume the old dispatch loop, then deliver the late server-close
        // teardown for the same generation. Neither may release the connection
        // again or post a second disconnect.
        dispatcher.release.notify_one();
        client.end_session(1, &connection_dyn, false).await;
        client.disconnect().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(!client.is_connected());
        assert!(client.connection.read().is_none());
        assert_eq!(vec![true], connection.disconnects());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(expected_events, dispatcher.events());
    }

    #[tokio::test]
    async fn reconnect_during_server_close_keeps_the_new_connection() {
        let dispatcher = Arc::new(GatedDisconnectDispatcher::new());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        let old_connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        let old_dyn: Arc<dyn Connection> = old_connection.clone();
        let new_dyn: Arc<dyn Connection> = new_connection.clone();
        let connections = Mutex::new(vec![old_dyn.clone(), new_dyn.clone()]);
        let factory: ConnectionFactory = Arc::new(
            move |_client: &CMClient, _record: &ServerRecord, _protocol: ProtocolTypes| {
                let mut remaining = connections.lock().expect("connection lock");
                if remaining.is_empty() {
                    return Err(SteamError::Connection("no test connection left".to_owned()));
                }
                Ok(remaining.remove(0))
            },
        );
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));
        *client.connection_factory.write() = Some(factory);

        client
            .connect(Some(first.clone()))
            .await
            .expect("the old session connects");
        old_connection.events.emit_connected().await;
        wait_until_connected(&client).await;

        // The server closes the old connection: its dispatch loop starts the
        // server-initiated teardown but blocks inside `on_client_disconnected`,
        // so the teardown is still in flight when the user reconnects.
        old_connection
            .events
            .emit_disconnected(DisconnectedEventArgs::new(false))
            .await;
        dispatcher.reached.notified().await;
        assert!(client.connection.read().is_none());
        assert!(!client.is_connected());
        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());

        // The user disconnects and reconnects while the old teardown is in
        // flight. The new session must not be installed under the old
        // connection's callback.
        client.disconnect().await;
        let connecting = client.clone();
        let second_record = second.clone();
        let mut connect_task =
            tokio::spawn(async move { connecting.connect(Some(second_record)).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut connect_task)
                .await
                .is_err(),
            "connect must wait for the old connection's teardown"
        );
        assert_eq!(1, client.generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_none());

        dispatcher.release.notify_one();
        connect_task
            .await
            .expect("the connect task finishes")
            .expect("the new session connects");
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(
            client
                .connection
                .read()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &new_dyn)),
            "the new connection is installed"
        );

        new_connection.events.emit_connected().await;
        wait_until_connected(&client).await;

        // A late teardown from the old connection must not release the new
        // connection or post a second disconnect for the new session.
        client.end_session(1, &old_dyn, false).await;
        old_connection
            .events
            .emit_disconnected(DisconnectedEventArgs::new(false))
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(client.is_connected());
        assert!(
            client
                .connection
                .read()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &new_dyn)),
            "the old connection's teardown released the new connection"
        );
        assert_eq!(
            vec!["disconnected:false".to_owned()],
            dispatcher.events(),
            "the old teardown must not post a second disconnect"
        );
        assert!(new_connection.disconnects().is_empty());
        assert!(old_connection.disconnects().is_empty());
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn stale_teardown_only_announces_and_leaves_the_new_session_intact() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, first, second) = client_with_two_servers(dispatcher.clone());
        client.servers().mark_server_as_bad(&first);
        // A newer session replaced generation 1 before its teardown ran.
        client.generation.store(2, Ordering::SeqCst);
        client.reset_logoff_state(2);
        client.connected_handled.store(false, Ordering::SeqCst);
        client.is_connected.store(true, Ordering::SeqCst);
        client.logon_pending.store(true, Ordering::SeqCst);
        *client.current_record.write() = Some(second.clone());
        *client.session_id.write() = Some(42);

        let old_connection: Arc<dyn Connection> = connection;
        client
            .teardown(1, Some(&old_connection), false, false, None)
            .await;

        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert!(
            client.is_connected(),
            "a stale teardown must not reset the new session"
        );
        assert!(client.logon_pending.load(Ordering::SeqCst));
        assert_eq!(Some(42), client.session_id());
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "a stale teardown must not mark the new session's CM bad"
        );
    }

    #[tokio::test]
    async fn open_session_rejects_a_generation_that_was_already_disconnected() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let second = socket_record([127, 0, 0, 2], 27017);
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));

        // Simulate `connect` having bumped to generation 5 and installed its
        // cancellation token, then a concurrent `disconnect` claiming it.
        client.generation.store(5, Ordering::SeqCst);
        client.reset_logoff_state(5);
        let cancellation = CancellationToken::new();
        *client.connection_cancellation.write() = Some(cancellation.clone());
        client.disconnect().await;
        assert!(cancellation.is_cancelled());
        assert_eq!(5, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(vec!["disconnected:true".to_owned()], dispatcher.events());

        let factory_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        *client.connection_factory.write() = Some(new_connection_factory(&factory_connection));

        let result = client.open_session(second.clone(), 5).await;

        assert!(matches!(result, Err(SteamError::Cancelled)));
        assert!(
            client.connection.read().is_none(),
            "no connection may be installed for a disconnected generation"
        );
        assert!(client.outbound.read().is_none());
        assert!(factory_connection.disconnects().is_empty());
    }

    #[tokio::test]
    async fn connect_fails_cancelled_when_its_generation_is_disconnected_before_install() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let second = socket_record([127, 0, 0, 2], 27017);
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));

        let factory_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        let factory_flag = factory_connection.clone();
        let factory: ConnectionFactory = Arc::new(
            move |client: &CMClient, _record: &ServerRecord, _protocol: ProtocolTypes| {
                // A concurrent `disconnect` claims the generation while the
                // connection factory runs.
                let generation = client.generation.load(Ordering::SeqCst);
                assert!(client.claim_disconnect_announcement(generation));
                let connection: Arc<dyn Connection> = factory_flag.clone();
                Ok(connection)
            },
        );
        *client.connection_factory.write() = Some(factory);

        let result = client.connect(Some(second)).await;

        assert!(matches!(result, Err(SteamError::Cancelled)));
        assert!(
            client.connection.read().is_none(),
            "no connection may be installed for a disconnected generation"
        );
        assert!(client.outbound.read().is_none());
        assert!(factory_connection.disconnects().is_empty());
        assert!(
            dispatcher.events().is_empty(),
            "the disconnect was already claimed so connect must not announce it again"
        );
    }

    /// A connection whose `connect` blocks until released; `disconnect` is
    /// recorded without blocking.
    struct GatedConnectConnection {
        inner: Arc<TestConnection>,
        connect_reached: tokio::sync::Notify,
        connect_release: tokio::sync::Notify,
        disconnects: Mutex<Vec<bool>>,
    }

    impl GatedConnectConnection {
        fn new(end_point: SocketAddr) -> Arc<Self> {
            Arc::new(Self {
                inner: TestConnection::new(end_point),
                connect_reached: tokio::sync::Notify::new(),
                connect_release: tokio::sync::Notify::new(),
                disconnects: Mutex::new(Vec::new()),
            })
        }

        fn disconnects(&self) -> Vec<bool> {
            self.disconnects.lock().expect("disconnect lock").clone()
        }
    }

    #[async_trait]
    impl IConnection for GatedConnectConnection {
        fn current_end_point(&self) -> Option<SocketAddr> {
            self.inner.current_end_point()
        }

        fn protocol_types(&self) -> ProtocolTypes {
            self.inner.protocol_types()
        }

        async fn connect(
            &self,
            _end_point: SocketAddr,
            _timeout: Duration,
        ) -> Result<(), SteamError> {
            self.connect_reached.notify_one();
            self.connect_release.notified().await;
            Ok(())
        }

        async fn disconnect(&self, user_initiated: bool) {
            self.disconnects
                .lock()
                .expect("disconnect lock")
                .push(user_initiated);
        }

        async fn send(&self, data: Bytes) -> Result<(), SteamError> {
            self.inner.send(data).await
        }

        fn local_ip(&self) -> Option<IpAddr> {
            self.inner.local_ip()
        }
    }

    impl ConnectionEvents for GatedConnectConnection {
        fn events(&self) -> mpsc::Receiver<ConnectionEvent> {
            self.inner.events()
        }

        fn net_msg_received(&self) -> tokio::sync::broadcast::Receiver<NetMsgEventArgs> {
            self.inner.net_msg_received()
        }

        fn connected(&self) -> tokio::sync::broadcast::Receiver<()> {
            self.inner.connected()
        }

        fn disconnected(&self) -> tokio::sync::broadcast::Receiver<DisconnectedEventArgs> {
            self.inner.disconnected()
        }
    }

    /// A connection whose `connect` always fails.
    struct FailingConnectConnection {
        inner: Arc<TestConnection>,
    }

    impl FailingConnectConnection {
        fn new(end_point: SocketAddr) -> Arc<Self> {
            Arc::new(Self {
                inner: TestConnection::new(end_point),
            })
        }
    }

    #[async_trait]
    impl IConnection for FailingConnectConnection {
        fn current_end_point(&self) -> Option<SocketAddr> {
            self.inner.current_end_point()
        }

        fn protocol_types(&self) -> ProtocolTypes {
            self.inner.protocol_types()
        }

        async fn connect(
            &self,
            _end_point: SocketAddr,
            _timeout: Duration,
        ) -> Result<(), SteamError> {
            Err(SteamError::Connection("connect refused".to_owned()))
        }

        async fn disconnect(&self, user_initiated: bool) {
            self.inner.disconnect(user_initiated).await;
        }

        async fn send(&self, data: Bytes) -> Result<(), SteamError> {
            self.inner.send(data).await
        }

        fn local_ip(&self) -> Option<IpAddr> {
            self.inner.local_ip()
        }
    }

    impl ConnectionEvents for FailingConnectConnection {
        fn events(&self) -> mpsc::Receiver<ConnectionEvent> {
            self.inner.events()
        }

        fn net_msg_received(&self) -> tokio::sync::broadcast::Receiver<NetMsgEventArgs> {
            self.inner.net_msg_received()
        }

        fn connected(&self) -> tokio::sync::broadcast::Receiver<()> {
            self.inner.connected()
        }

        fn disconnected(&self) -> tokio::sync::broadcast::Receiver<DisconnectedEventArgs> {
            self.inner.disconnected()
        }
    }

    /// Records disconnects and blocks inside `on_client_disconnected` until
    /// released.
    struct GatedDisconnectDispatcher {
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
        events: Mutex<Vec<String>>,
    }

    impl GatedDisconnectDispatcher {
        fn new() -> Self {
            Self {
                reached: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                events: Mutex::new(Vec::new()),
            }
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().expect("event lock").clone()
        }
    }

    #[async_trait]
    impl ClientMsgDispatcher for GatedDisconnectDispatcher {
        async fn on_client_msg_received(
            &self,
            _client: &CMClient,
            _packet: &dyn IPacketMsg,
        ) -> bool {
            true
        }

        async fn on_client_connected(&self, _client: &CMClient) {}

        async fn on_client_disconnected(&self, _client: &CMClient, user_initiated: bool) {
            self.events
                .lock()
                .expect("event lock")
                .push(format!("disconnected:{user_initiated}"));
            self.reached.notify_one();
            self.release.notified().await;
        }
    }

    #[tokio::test]
    async fn failed_connect_announces_once_when_the_factory_fails() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));
        let factory: ConnectionFactory =
            Arc::new(|_, _, _| Err(SteamError::Connection("factory failed".to_owned())));
        *client.connection_factory.write() = Some(factory);

        let result = client
            .connect(Some(socket_record([127, 0, 0, 2], 27017)))
            .await;

        assert!(matches!(result, Err(SteamError::Connection(_))));
        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_none());
    }

    #[tokio::test]
    async fn failed_connect_announces_once_when_no_candidate_exists() {
        let configuration = Arc::new(SteamConfiguration::create(|builder| {
            builder.with_directory_fetch(false);
        }));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));

        let result = client.connect(None).await;

        assert!(matches!(result, Err(SteamError::Connection(_))));
        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn failed_connect_announces_once_when_the_transport_fails() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));
        let record = socket_record([127, 0, 0, 2], 27017);
        let connection = FailingConnectConnection::new(
            record.end_point().expect("socket server has an address"),
        );
        *client.connection_factory.write() = Some(dyn_connection_factory(connection));

        let result = client.connect(Some(record)).await;

        assert!(matches!(result, Err(SteamError::Connection(_))));
        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_none());
    }

    #[tokio::test]
    async fn failed_steam_client_connect_posts_exactly_one_disconnected_callback() {
        let steam_client = SteamClient::with_identifier("test");
        let client = steam_client.cm_client().clone();
        let factory: ConnectionFactory =
            Arc::new(|_, _, _| Err(SteamError::Connection("factory failed".to_owned())));
        *client.connection_factory.write() = Some(factory);

        steam_client
            .connect(Some(socket_record([127, 0, 0, 2], 27017)))
            .expect("the connect task is spawned");

        let callback = steam_client
            .wait_for_callback_timeout(Duration::from_secs(5))
            .await
            .expect("a failed connect posts a DisconnectedCallback");
        let disconnected = callback
            .as_any()
            .downcast_ref::<DisconnectedCallback>()
            .expect("the callback is a DisconnectedCallback");
        assert!(!disconnected.user_initiated());

        // Give the spawned task time to finish, then assert nothing else was
        // posted and the reservation was released.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            steam_client.get_callback().is_none(),
            "a failed connect must be announced exactly once"
        );
        assert!(!client.connecting.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn end_session_announcement_is_drained_before_a_new_session_installs() {
        let dispatcher = Arc::new(GatedDisconnectDispatcher::new());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        let old_connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        attach_connection(&client, &old_connection, first.clone());
        *client.connection_factory.write() = Some(new_connection_factory(&new_connection));

        let old_connection: Arc<dyn Connection> = old_connection;
        let ending = client.clone();
        let end_task = tokio::spawn(async move {
            ending.end_session(1, &old_connection, false).await;
        });
        dispatcher.reached.notified().await;

        let connecting = client.clone();
        let second_record = second.clone();
        let mut connect_task =
            tokio::spawn(async move { connecting.connect(Some(second_record)).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut connect_task)
                .await
                .is_err(),
            "connect must wait for the in-flight end_session announcement"
        );
        assert!(client.connection.read().is_none());

        dispatcher.release.notify_one();
        end_task.await.expect("the end_session task finishes");
        connect_task
            .await
            .expect("the connect task finishes")
            .expect("the new session connects");

        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());
    }

    #[tokio::test]
    async fn failed_connect_announcement_is_drained_before_a_new_session_installs() {
        let dispatcher = Arc::new(GatedDisconnectDispatcher::new());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let second = socket_record([127, 0, 0, 2], 27017);
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        client.generation.store(1, Ordering::SeqCst);
        client.reset_logoff_state(1);

        let announcing = client.clone();
        let announce_task = tokio::spawn(async move {
            announcing.announce_failed_connect(1).await;
        });
        dispatcher.reached.notified().await;

        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        *client.connection_factory.write() = Some(new_connection_factory(&new_connection));
        let connecting = client.clone();
        let second_record = second.clone();
        let mut connect_task =
            tokio::spawn(async move { connecting.connect(Some(second_record)).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut connect_task)
                .await
                .is_err(),
            "connect must wait for the in-flight failed-connect announcement"
        );
        assert_eq!(1, client.generation.load(Ordering::SeqCst));

        dispatcher.release.notify_one();
        announce_task.await.expect("the announcement task finishes");
        connect_task
            .await
            .expect("the connect task finishes")
            .expect("the new session connects");

        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());
    }

    #[tokio::test]
    async fn successful_transport_connect_after_a_disconnect_is_closed_and_cancelled() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let second = socket_record([127, 0, 0, 2], 27017);
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        let connection =
            GatedConnectConnection::new(second.end_point().expect("socket server has an address"));
        *client.connection_factory.write() = Some(dyn_connection_factory(connection.clone()));

        let connecting = client.clone();
        let second_record = second.clone();
        let connect_task =
            tokio::spawn(async move { connecting.connect(Some(second_record)).await });

        connection.connect_reached.notified().await;

        // A concurrent `disconnect` claims the generation and tears the session
        // down while the transport is still connecting.
        client.disconnect().await;
        assert_eq!(vec![true], connection.disconnects());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(vec!["disconnected:true".to_owned()], dispatcher.events());

        // The transport's connect then succeeds.
        connection.connect_release.notify_one();
        let result = connect_task.await.expect("the connect task finishes");

        assert!(matches!(result, Err(SteamError::Cancelled)));
        assert_eq!(
            vec![true, false],
            connection.disconnects(),
            "the live transport must be closed again after its connect returned"
        );
        assert!(client.connection.read().is_none());
        assert!(client.outbound.read().is_none());
        assert_eq!(
            vec!["disconnected:true".to_owned()],
            dispatcher.events(),
            "the disconnect was already announced once"
        );
    }

    #[tokio::test]
    async fn connect_superseded_during_transport_connect_returns_cancelled_and_announces_once() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let second = socket_record([127, 0, 0, 2], 27017);
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        let connection =
            GatedConnectConnection::new(second.end_point().expect("socket server has an address"));
        *client.connection_factory.write() = Some(dyn_connection_factory(connection.clone()));

        let connecting = client.clone();
        let second_record = second.clone();
        let connect_task =
            tokio::spawn(async move { connecting.connect(Some(second_record)).await });
        connection.connect_reached.notified().await;

        // A newer session supersedes generation 1 without claiming it.
        client.generation.fetch_add(1, Ordering::SeqCst);
        connection.connect_release.notify_one();
        let result = connect_task.await.expect("the connect task finishes");

        assert!(matches!(result, Err(SteamError::Cancelled)));
        assert_eq!(vec![false], connection.disconnects());
        assert!(
            client.connection.read().is_none(),
            "a stale connect must not leave its connection installed"
        );
        assert!(client.outbound.read().is_none());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
    }

    #[tokio::test]
    async fn connect_fails_cancelled_without_installing_a_token_when_its_generation_was_claimed() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher.clone(),
        ));
        // The next generation (1) was already claimed by a concurrent disconnect.
        client.announced_generation.store(1, Ordering::SeqCst);

        let result = client
            .connect(Some(socket_record([127, 0, 0, 2], 27017)))
            .await;

        assert!(matches!(result, Err(SteamError::Cancelled)));
        assert_eq!(1, client.generation.load(Ordering::SeqCst));
        assert!(
            client.connection_cancellation.read().is_none(),
            "a claimed generation must not get a fresh token"
        );
        assert!(client.connection.read().is_none());
        assert!(
            dispatcher.events().is_empty(),
            "the generation was already announced"
        );
    }

    #[tokio::test]
    async fn concurrent_connect_is_rejected_while_a_connect_is_in_flight() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let second = socket_record([127, 0, 0, 2], 27017);
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        let connection =
            GatedConnectConnection::new(second.end_point().expect("socket server has an address"));
        *client.connection_factory.write() = Some(dyn_connection_factory(connection.clone()));

        let connecting = client.clone();
        let second_record = second.clone();
        let connect_task =
            tokio::spawn(async move { connecting.connect(Some(second_record)).await });
        connection.connect_reached.notified().await;

        let rejected = client.connect(Some(second.clone())).await;
        assert!(
            matches!(rejected, Err(SteamError::InvalidArgument(_))),
            "a second connect while one is in flight must be rejected"
        );
        assert_eq!(1, client.generation.load(Ordering::SeqCst));
        assert_eq!(0, client.announced_generation.load(Ordering::SeqCst));
        assert!(dispatcher.events().is_empty());

        connection.connect_release.notify_one();
        connect_task
            .await
            .expect("the connect task finishes")
            .expect("the first connect succeeds");
        assert_eq!(1, client.generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());
    }

    #[tokio::test]
    async fn steam_client_rejects_a_second_connect_while_one_is_in_flight() {
        let steam_client = SteamClient::with_identifier("test");
        let client = steam_client.cm_client().clone();
        let second = socket_record([127, 0, 0, 2], 27017);
        let connection =
            GatedConnectConnection::new(second.end_point().expect("socket server has an address"));
        *client.connection_factory.write() = Some(dyn_connection_factory(connection.clone()));

        steam_client
            .connect(Some(second.clone()))
            .expect("the first connect is spawned");
        connection.connect_reached.notified().await;

        let rejected = steam_client.connect(Some(second.clone()));
        assert!(
            matches!(rejected, Err(SteamError::InvalidArgument(_))),
            "a second connect while the first is still connecting must be rejected"
        );

        connection.connect_release.notify_one();
        for _ in 0..100 {
            if !client.connecting.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!client.connecting.load(Ordering::SeqCst));
        assert_eq!(1, client.generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());
        assert!(steam_client.get_callback().is_none());
    }

    #[tokio::test]
    async fn connected_event_for_a_claimed_generation_is_ignored() {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let (client, connection, first, second) = client_with_two_servers(dispatcher.clone());
        client.servers().mark_server_as_bad(&first);
        client.connected_handled.store(false, Ordering::SeqCst);
        client.is_connected.store(false, Ordering::SeqCst);
        // A concurrent disconnect already claimed this generation.
        client.announced_generation.store(1, Ordering::SeqCst);

        let connection: Arc<dyn Connection> = connection;
        client.handle_connected(&connection, 1).await;

        assert!(!client.connected_handled.load(Ordering::SeqCst));
        assert!(!client.is_connected());
        assert!(dispatcher.events().is_empty());
        assert_eq!(
            Some(ServerRecord::new(
                second.endpoint().clone(),
                ProtocolTypes::TCP
            )),
            client
                .servers()
                .get_next_server_candidate(ProtocolTypes::TCP),
            "a claimed generation must not be marked good"
        );
    }

    #[test]
    fn reset_logoff_state_ignores_older_generations() {
        let client = client(Arc::new(CountingDispatcher::default()));
        client.reset_logoff_state(5);
        client.reset_logoff_state(3);

        assert_eq!(5, client.logoff.lock().generation);
        assert!(!client.record_logoff(4));
    }

    /// Re-enters `CMClient::connect` from inside `on_client_disconnected` and
    /// records the outcome, like a task reacting to `DisconnectedCallback` at
    /// once.
    struct ReconnectingOnDisconnectDispatcher {
        client: std::sync::OnceLock<Arc<CMClient>>,
        next: ServerRecord,
        reconnects: AtomicUsize,
        events: Mutex<Vec<String>>,
    }

    impl ReconnectingOnDisconnectDispatcher {
        fn new(next: ServerRecord, reconnects: usize) -> Self {
            Self {
                client: std::sync::OnceLock::new(),
                next,
                reconnects: AtomicUsize::new(reconnects),
                events: Mutex::new(Vec::new()),
            }
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().expect("event lock").clone()
        }
    }

    #[async_trait]
    impl ClientMsgDispatcher for ReconnectingOnDisconnectDispatcher {
        async fn on_client_msg_received(
            &self,
            _client: &CMClient,
            _packet: &dyn IPacketMsg,
        ) -> bool {
            true
        }

        async fn on_client_connected(&self, _client: &CMClient) {}

        async fn on_client_disconnected(&self, _client: &CMClient, user_initiated: bool) {
            self.events
                .lock()
                .expect("event lock")
                .push(format!("disconnected:{user_initiated}"));

            if self.reconnects.load(Ordering::SeqCst) > 0 {
                self.reconnects.fetch_sub(1, Ordering::SeqCst);
                let client = self
                    .client
                    .get()
                    .expect("the client handle is installed")
                    .clone();
                let result = client.connect(Some(self.next.clone())).await;
                self.events
                    .lock()
                    .expect("event lock")
                    .push(format!("reconnected:{}", result.is_ok()));
            }
        }
    }

    #[tokio::test]
    async fn wait_for_teardowns_ignores_the_current_tasks_own_teardown() {
        let client = Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            Arc::new(RecordingDispatcher::default()),
        ));

        // A guard claimed by this task must not make this task wait on itself.
        let own_teardown = {
            let _slot = client.connection.write();
            client.claim_teardown_locked(1)
        };
        assert!(own_teardown.is_some());
        assert_eq!(1, client.teardowns_in_flight.load(Ordering::SeqCst));
        tokio::time::timeout(Duration::from_millis(200), client.wait_for_teardowns())
            .await
            .expect("an own-task teardown must not block the waiter");

        // Another task's guard still blocks until it finishes.
        let claimed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let other = {
            let other_client = client.clone();
            let claimed = claimed.clone();
            let release = release.clone();
            tokio::spawn(async move {
                let guard = {
                    let _slot = other_client.connection.write();
                    other_client.claim_teardown_locked(2)
                };
                assert!(guard.is_some());
                claimed.notify_one();
                release.notified().await;
                drop(guard);
            })
        };

        claimed.notified().await;
        assert_eq!(2, client.teardowns_in_flight.load(Ordering::SeqCst));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), client.wait_for_teardowns())
                .await
                .is_err(),
            "another task's teardown must still be awaited"
        );

        release.notify_one();
        other.await.expect("the other task finishes");
        tokio::time::timeout(Duration::from_millis(200), client.wait_for_teardowns())
            .await
            .expect("the wait completes once the other teardown finishes");
        drop(own_teardown);
        assert_eq!(0, client.teardowns_in_flight.load(Ordering::SeqCst));
        assert!(client.teardown_owners.lock().is_empty());
    }

    #[tokio::test]
    async fn reentrant_connect_from_on_client_disconnected_does_not_deadlock() {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        let dispatcher = Arc::new(ReconnectingOnDisconnectDispatcher::new(second.clone(), 1));
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        dispatcher
            .client
            .set(client.clone())
            .ok()
            .expect("the client handle is installed once");

        let old_connection =
            TestConnection::new(first.end_point().expect("socket server has an address"));
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        attach_connection(&client, &old_connection, first.clone());
        *client.session_id.write() = Some(42);
        *client.connection_factory.write() = Some(new_connection_factory(&new_connection));

        tokio::time::timeout(Duration::from_secs(1), client.disconnect_with(false))
            .await
            .expect("disconnecting must not hang when the dispatcher re-enters connect");

        assert_eq!(
            vec![
                "disconnected:false".to_owned(),
                "reconnected:true".to_owned()
            ],
            dispatcher.events()
        );
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert_eq!(vec![false], old_connection.disconnects());
        assert!(new_connection.disconnects().is_empty());
        assert!(client.connection.read().is_some());
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn cancelling_disconnect_after_it_claimed_still_announces_and_does_not_block_the_next_connect(
    ) {
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let configuration = Arc::new(SteamConfiguration::create_default());
        let first = socket_record([127, 0, 0, 1], 27017);
        let second = socket_record([127, 0, 0, 2], 27017);
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        let gated = GatedDisconnectConnection::new(
            first.end_point().expect("socket server has an address"),
        );
        client.generation.store(1, Ordering::SeqCst);
        client.is_connected.store(true, Ordering::SeqCst);
        *client.current_record.write() = Some(first.clone());
        let gated_connection: Arc<dyn Connection> = gated.clone();
        *client.connection.write() = Some(gated_connection);
        *client.session_id.write() = Some(42);

        let disconnecting = client.clone();
        let disconnect_task = tokio::spawn(async move {
            disconnecting.disconnect_with(false).await;
        });

        // The announcement is delivered before the transport close blocks, so
        // aborting the task can't lose it.
        gated.reached.notified().await;
        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(1, client.announced_generation.load(Ordering::SeqCst));
        assert!(!client.is_connected());
        assert!(client.session_id().is_none());

        disconnect_task.abort();
        assert!(disconnect_task.await.is_err());

        assert_eq!(vec!["disconnected:false".to_owned()], dispatcher.events());
        assert_eq!(vec![false], gated.disconnects());
        assert_eq!(0, client.teardowns_in_flight.load(Ordering::SeqCst));
        assert!(client.teardown_owners.lock().is_empty());

        // The aborted teardown released its in-flight registration, so the next
        // session installs normally.
        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        *client.connection_factory.write() = Some(new_connection_factory(&new_connection));
        client
            .connect(Some(second.clone()))
            .await
            .expect("the next session connects");
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());
    }

    #[tokio::test]
    async fn a_failed_connect_releases_its_slot_before_announcing() {
        let configuration = Arc::new(SteamConfiguration::create_default());
        let second = socket_record([127, 0, 0, 2], 27017);
        let dispatcher = Arc::new(ReconnectingOnDisconnectDispatcher::new(second.clone(), 1));
        let client = Arc::new(CMClient::new(configuration, "test", dispatcher.clone()));
        dispatcher
            .client
            .set(client.clone())
            .ok()
            .expect("the client handle is installed once");

        let new_connection =
            TestConnection::new(second.end_point().expect("socket server has an address"));
        let factory_connection = new_connection.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let factory: ConnectionFactory = Arc::new(
            move |_client: &CMClient, _record: &ServerRecord, _protocol: ProtocolTypes| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(SteamError::Connection("first attempt fails".to_owned()));
                }
                let connection: Arc<dyn Connection> = factory_connection.clone();
                Ok(connection)
            },
        );
        *client.connection_factory.write() = Some(factory);

        let result = client.connect(Some(second.clone())).await;

        assert!(matches!(result, Err(SteamError::Connection(_))));
        assert_eq!(
            vec![
                "disconnected:false".to_owned(),
                "reconnected:true".to_owned()
            ],
            dispatcher.events(),
            "the connect slot must be released before the failure is announced"
        );
        // The retry from the callback installed generation 2.
        assert_eq!(2, client.generation.load(Ordering::SeqCst));
        assert!(client.connection.read().is_some());
    }

    fn connected_steam_client() -> (Arc<SteamClient>, Arc<TestConnection>) {
        let steam_client = SteamClient::new();
        let record = socket_record([127, 0, 0, 1], 27017);
        let connection =
            TestConnection::new(record.end_point().expect("socket server has an address"));
        attach_connection(steam_client.cm_client(), &connection, record);
        (steam_client, connection)
    }

    #[tokio::test]
    async fn gc_oversized_payload_is_dropped_without_a_callback() {
        let client = SteamClient::new();
        let packet = client_from_gc_packet(
            570,
            make_gc_msg(77, false),
            vec![0u8; MAX_GC_PAYLOAD_SIZE + 1],
        );

        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn gc_orphan_job_reply_is_dropped_for_a_connected_client() {
        let (client, _connection) = connected_steam_client();
        let orphan_job = JobID::from_value(0x4444);
        let packet = client_from_gc_packet(
            570,
            make_gc_msg(77, false),
            plain_gc_message(orphan_job.value()),
        );

        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn gc_registered_app_push_is_delivered_and_unregistered_push_is_dropped() {
        let (client, _connection) = connected_steam_client();
        let gc = client
            .get_handler::<SteamGameCoordinator>()
            .expect("SteamGameCoordinator is registered by default");
        gc.register_app(570);

        let push = client_from_gc_packet(
            570,
            make_gc_msg(77, false),
            plain_gc_message(JobID::INVALID.value()),
        );
        assert!(client.receive_test_packet_msg(&push).await);
        let callback = client
            .get_callback()
            .expect("a registered app's GC push posts MessageCallback");
        let callback = callback
            .as_any()
            .downcast_ref::<MessageCallback>()
            .expect("the callback is a MessageCallback");
        assert_eq!(570, callback.app_id());
        assert_eq!(JobID::INVALID, callback.message().target_job_id());

        let unregistered = client_from_gc_packet(
            999,
            make_gc_msg(77, false),
            plain_gc_message(JobID::INVALID.value()),
        );
        assert!(client.receive_test_packet_msg(&unregistered).await);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn gc_pending_job_reply_is_still_delivered() {
        let (client, _connection) = connected_steam_client();
        let job_id = JobID::from_value(0x5555);
        let _job = client
            .job_manager()
            .start_job::<DisconnectedCallback>(job_id);
        assert!(client.job_manager().is_job_pending(job_id));

        let packet = client_from_gc_packet(
            570,
            make_gc_msg(77, false),
            plain_gc_message(job_id.value()),
        );
        assert!(client.receive_test_packet_msg(&packet).await);
        let callback = client
            .get_callback()
            .expect("a reply to a pending job posts MessageCallback");
        let callback = callback
            .as_any()
            .downcast_ref::<MessageCallback>()
            .expect("the callback is a MessageCallback");
        assert_eq!(job_id, callback.message().target_job_id());
    }

    #[tokio::test]
    async fn game_server_ticket_auth_flow_requires_logon_and_registered_ticket() {
        let (client, _connection) = connected_steam_client();
        assert!(client.remove_handler_type::<SteamAuthTicket>());
        let cm = client.cm_client().clone();
        let (outbound, mut queued) = mpsc::unbounded_channel();
        *cm.outbound.write() = Some(outbound);
        let handler = client
            .get_handler::<SteamGameServer>()
            .expect("SteamGameServer is registered by default");
        let steam_id = SteamID::from_id(76561198000000123);

        // Before a game-server logon, a ticket-auth verdict is ignored.
        let before_logon = ticket_auth_complete_packet(77, steam_id);
        assert!(
            cm.dispatch_client_msg(Some(&before_logon as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert!(client.get_callback().is_none());

        // Drive the real log_on path through a proto OK logon response.
        let details = GameServerLogOnDetails {
            token: Some("game-server-token".to_owned()),
            app_id: 480,
        };
        handler
            .log_on(&details)
            .expect("the game server logon is queued");
        let queued_bytes = queued
            .try_recv()
            .expect("the game server logon frame is queued");
        let queued_packet = cm
            .get_packet_msg(queued_bytes.to_vec())
            .expect("the queued logon frame parses");
        assert_eq!(EMsg::ClientLogonGameServer, queued_packet.msg_type());
        assert!(queued_packet.is_proto());
        let logon_response = logon_ok_packet();
        assert!(
            cm.dispatch_client_msg(Some(&logon_response as &dyn IPacketMsg), 0, 1)
                .await
        );
        let mut logged_on = false;
        while let Some(callback) = client.get_callback() {
            if callback.as_any().is::<LoggedOnCallback>() {
                logged_on = true;
            }
        }
        assert!(
            logged_on,
            "the logon response reaches SteamUser/SteamGameServer"
        );

        // Correlated ticket auth is accepted after registration; a replay is
        // not posted a second time.
        handler.register_ticket_auth(77, steam_id);
        let after_logon = ticket_auth_complete_packet(77, steam_id);
        assert!(
            cm.dispatch_client_msg(Some(&after_logon as &dyn IPacketMsg), 0, 1)
                .await
        );
        let callback = client
            .get_callback()
            .expect("the registered ticket auth posts TicketAuthCallback");
        let callback = callback
            .as_any()
            .downcast_ref::<TicketAuthCallback>()
            .expect("the callback is a TicketAuthCallback");
        assert_eq!(77, callback.ticket_crc());
        assert_eq!(steam_id, callback.steam_id());

        assert!(
            cm.dispatch_client_msg(Some(&after_logon as &dyn IPacketMsg), 0, 1)
                .await
        );
        assert!(client.get_callback().is_none());
    }
}
