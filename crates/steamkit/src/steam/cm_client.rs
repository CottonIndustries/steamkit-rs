//! The base client that owns the connection to a CM server.
//!
//! [`SteamClient`](crate::steam::steam_client::steam_client::SteamClient) owns a `CMClient`
//! and plugs into it through the [`ClientMsgDispatcher`] trait.

use std::fmt;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::RwLock;
use prost::Message;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::base::client_msg::{ClientMsgProtobuf, IClientMsg, SteamIDRaw};
use crate::base::generated::steam_language::{EMsg, EResult};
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
use crate::types::steam_id::SteamID;
use crate::util::debug_log::{format_with_args, DebugLog};
use crate::util::debug_network_listener::IDebugNetworkListener;
use crate::util::net_helpers::NetHelpers;
use steamkit_protos::steam::{
    CMsgClientHello, CMsgClientHeartBeat, CMsgClientLogonResponse, CMsgClientLoggedOff,
    CMsgClientSessionToken, CMsgMulti, CMsgProtoBufHeader,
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

/// How many CM servers to try when the server asks us to move.

/// successful logon before giving up and reporting the disconnect. Without a
/// limit, a server that keeps closing the connection would make the client
/// reconnect (and repeat its logon) forever.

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
        return Ok(Arc::new(EnvelopeEncryptedConnection::with_debug_network_listener(
            Arc::new(TcpConnection::new()),
            universe,
            debug_network_listener,
        )));
    }

    if protocol.has(ProtocolTypes::UDP) {
        return Ok(Arc::new(EnvelopeEncryptedConnection::with_debug_network_listener(
            Arc::new(UdpConnection::new()),
            universe,
            debug_network_listener,
        )));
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
    is_connected: AtomicBool,
    connected_handled: AtomicBool,
    session_token: AtomicU64,
    cell_id: RwLock<Option<u32>>,
    session_id: RwLock<Option<i32>>,
    steam_id: RwLock<Option<SteamID>>,
    public_ip: RwLock<Option<IpAddr>>,
    ip_country_code: RwLock<Option<String>>,
    user_country_code: RwLock<Option<String>>,
    debug_network_listener: RwLock<Option<Arc<dyn IDebugNetworkListener>>>,
    heart_beat: RwLock<Option<HeartBeat>>,
}

/// A connection plus its event stream. The dispatch loop owns this so it can
/// swap it out when the server asks us to move.
struct ConnectionSession {
    connection: Arc<dyn Connection>,
    /// The connection's events, in order, none dropped.
    events: mpsc::UnboundedReceiver<ConnectionEvent>,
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
            is_connected: AtomicBool::new(false),
            connected_handled: AtomicBool::new(false),
            session_token: AtomicU64::new(0),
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
        self.connection.read().as_ref().and_then(|connection| connection.local_ip())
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
        self.session_token.load(Ordering::SeqCst)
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

    /// Asks the client to drop the connection, like the C# callback-type
    /// mismatch path.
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

    /// Connects to a CM server; if `cm_server` is `None`, the next one from the
    /// server list is used.
    ///
    /// Any disconnect is reported, and it's up to you to call this again.
    pub async fn connect(self: &Arc<Self>, cm_server: Option<ServerRecord>) -> Result<(), SteamError> {
        self.disconnect_with(true).await;

        // A new session; never repeat an earlier session's logon on it.
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let cancellation = CancellationToken::new();
        *self.connection_cancellation.write() = Some(cancellation.clone());
        self.expect_disconnection.store(false, Ordering::SeqCst);
        self.connected_handled.store(false, Ordering::SeqCst);

        let record = match cm_server {
            Some(record) => Some(record),
            None => {
                self.servers
                    .get_next_server_candidate_async(self.configuration.protocol_types())
                    .await?
            }
        };

        let Some(record) = record else {
            self.log_debug("CMClient", "Server record task returned no result.");
            self.announced_generation.fetch_max(generation, Ordering::SeqCst);
            self.on_client_disconnected(false).await;
            return Err(SteamError::Connection("no server candidate is available".to_owned()));
        };

        *self.current_record.write() = Some(record.clone());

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
                    self.announced_generation.fetch_max(generation, Ordering::SeqCst);
                    self.on_client_disconnected(false).await;
                    return Err(error);
                }
            },
        };

        let session = match self.open_session(record, generation).await {
            Ok(session) => session,
            Err(error) => {
                self.announced_generation.fetch_max(generation, Ordering::SeqCst);
                self.on_client_disconnected(false).await;
                return Err(error);
            }
        };
        let connect_target = session.connection.clone();

        let this = Arc::clone(self);
        let task_cancellation = cancellation.clone();
        tokio::spawn(async move {
            this.dispatch_loop(session, task_cancellation, generation).await;
        });

        if let Err(error) = connect_target.connect(end_point, self.connection_timeout()).await {
            self.log_debug("CMClient", &format!("Unhandled exception when attempting to connect to Steam: {}", error));
            // The dispatch loop has nothing to serve. Some transports also raise
            // `Disconnected` for a failed attempt; the generation check in
            // `end_session` makes sure the failure is announced once and doesn't
            // start a move to another server.
            cancellation.cancel();
            self.end_session(generation, &connect_target, false).await;
            return Err(error);
        }

        Ok(())
    }

    /// Disconnects. Counts as user-initiated.
    pub async fn disconnect(&self) {
        self.disconnect_with(true).await;
    }

    /// Disconnects, saying whether it was user-initiated.
    pub async fn disconnect_with(&self, user_initiated: bool) {
        let generation = self.generation.load(Ordering::SeqCst);

        self.stop_heart_beat();

        // Cancel the dispatch loop first so it never acts on the `Disconnected`
        // event this raises.
        if let Some(cancellation) = self.connection_cancellation.write().take() {
            cancellation.cancel();
        }

        // Dropping the outbound queue stops the writer task.
        *self.outbound.write() = None;

        let connection = self.connection.write().take();
        if let Some(connection) = &connection {
            connection.disconnect(user_initiated).await;
        }

        // The connection can be missing while we're moving to another server;
        // the session is still live, so announce its end here.
        if self.claim_disconnect_announcement(generation) {
            self.teardown(connection.as_ref(), user_initiated).await;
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
            if self.generation.load(Ordering::SeqCst) != generation {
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

    /// Removes `connection` from the client, if it's still the client's
    /// connection and `generation` is still current.
    fn release_connection(&self, generation: u64, connection: &Arc<dyn Connection>) {
        let mut slot = self.connection.write();
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        if slot.as_ref().is_some_and(|current| same_connection(current, connection)) {
            *slot = None;
            *self.outbound.write() = None;
        }
    }

    /// Claims the right to announce the disconnect of `generation`. Returns
    /// `true` exactly once per generation, so the dispatch loop and a concurrent
    /// `disconnect` don't both announce it.
    fn claim_disconnect_announcement(&self, generation: u64) -> bool {
        self.announced_generation.fetch_max(generation, Ordering::SeqCst) < generation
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
        let current = {
            let mut slot = self.connection.write();
            if self.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let current = slot.take();
            *self.outbound.write() = None;
            current
        };

        if !self.claim_disconnect_announcement(generation) {
            return;
        }

        let connection = current.unwrap_or_else(|| connection.clone());
        self.teardown(Some(&connection), user_initiated).await;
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

        // Remember the logon so it can be repeated on another CM server.
        if msg.msg_type() == EMsg::ClientLogon {
        }

        let outbound = self.outbound.read().clone();
        let Some(outbound) = outbound else {
            return Err(SteamError::Connection(
                "the client is not connected to Steam".to_owned(),
            ));
        };

        outbound
            .send(Bytes::from(serialized))
            .map_err(|_| SteamError::Connection("the connection to Steam has been closed".to_owned()))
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
        self.dispatcher.on_client_disconnected(self, user_initiated).await;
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
            EMsg::ChannelEncryptRequest | EMsg::ChannelEncryptResponse | EMsg::ChannelEncryptResult => {
                return match PacketMsg::new(e_msg, data) {
                    Ok(packet) => Some(Box::new(packet) as Box<dyn IPacketMsg>),
                    Err(error) => {
                        self.log_debug("CMClient", &format!("Exception deserializing emsg {}: {}", e_msg.value(), error));
                        None
                    }
                };
            }
            _ => {}
        }

        let result = if raw & PROTO_MASK != 0 {
            PacketClientMsgProtobuf::new(e_msg, data).map(|packet| Box::new(packet) as Box<dyn IPacketMsg>)
        } else {
            PacketClientMsg::new(e_msg, data).map(|packet| Box::new(packet) as Box<dyn IPacketMsg>)
        };

        match result {
            Ok(packet) => Some(packet),
            Err(error) => {
                self.log_debug(
                    "CMClient",
                    &format!("Exception deserializing emsg {} ({}): {}", e_msg.value(), raw & PROTO_MASK != 0, error),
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
                        self.log_debug("CMClient", "Packet message failed to parse, shutting down connection");
                        self.disconnect_with(false).await;
                        break;
                    };

                    self.log_debug(
                        "CMClient",
                        &format!("CM: <-- {:?}", packet.msg_type()),
                    );

                    if !self.dispatch_client_msg(Some(packet.as_ref())).await {
                        break;
                    }
                }
                Some(ConnectionEvent::Connected) => {
                    self.handle_connected(&session.connection).await;
                }
                Some(ConnectionEvent::Disconnected(args)) => {
                    self.end_session(generation, &session.connection, args.user_initiated)
                        .await;
                    break;
                }
                None => {
                    // The connection went away without a disconnect event.
                    self.end_session(generation, &session.connection, false).await;
                    break;
                }
            }
        }
    }

    /// Handles the connection's `Connected` event.
    async fn handle_connected(&self, connection: &Arc<dyn Connection>) {
        if self.connected_handled.swap(true, Ordering::SeqCst) {
            return;
        }

        if let Some(record) = self.current_record.read().clone() {
            self.servers.try_mark(&record, connection.protocol_types(), ServerQuality::Good);
        }

        self.is_connected.store(true, Ordering::SeqCst);

        self.on_client_connected().await;

        // logon after the new server's hello.
    }

    /// Runs the dispatch pipeline for a received message: the base handling
    /// first, then the dispatcher.
    async fn dispatch_client_msg(self: &Arc<Self>, packet: Option<&dyn IPacketMsg>) -> bool {
        let Some(packet) = packet else {
            self.log_debug("CMClient", "Packet message failed to parse, shutting down connection");
            self.disconnect_with(false).await;
            return false;
        };

        if !self.on_client_msg_received(packet).await {
            return false;
        }

        self.dispatcher.on_client_msg_received(self, packet).await
    }

    /// The base handling of a received message.
    async fn on_client_msg_received(self: &Arc<Self>, packet: &dyn IPacketMsg) -> bool {
        // Multi messages are logged after they're unpacked.
        if packet.msg_type() != EMsg::Multi {
            if let Some(listener) = self.debug_network_listener.read().clone() {
                listener.on_incoming_network_message(packet.msg_type(), packet.get_data());
            }
        }

        match packet.msg_type() {
            EMsg::Multi => return self.handle_multi(packet).await,
            EMsg::ClientLogOnResponse => self.handle_logon_response(packet).await,
            EMsg::ClientLoggedOff => self.handle_logged_off(packet).await,
            EMsg::ClientServerUnavailable => self.handle_server_unavailable(packet).await,
            EMsg::ClientSessionToken => self.handle_session_token(packet).await,
            _ => {}
        }

        true
    }

    /// Unpacks a `Multi` message and dispatches the messages it carries.
    async fn handle_multi(self: &Arc<Self>, packet: &dyn IPacketMsg) -> bool {
        if !packet.is_proto() {
            self.log_debug("CMClient", "HandleMulti got non-proto MsgMulti!!");
            return true;
        }

        let Ok(msg_multi) = ClientMsgProtobuf::<CMsgMulti>::from_packet(packet) else {
            return true;
        };

        let payload = msg_multi.body().message_body.clone().unwrap_or_default();
        let unzipped = msg_multi.body().size_unzipped.unwrap_or(0);

        let data = if unzipped > 0 {
            // The peer chooses `size_unzipped`; never let it drive an
            // unbounded allocation behind the frame cap.
            let Some(expected_len) = checked_multi_size(unzipped) else {
                self.log_debug("CMClient", "HandleMulti got implausible size_unzipped");
                return false;
            };
            match decompress_gzip(&payload, expected_len) {
                Ok(data) => data,
                Err(error) => {
                    self.log_debug("CMClient", &format!("Failed to decompress multi message: {}", error));
                    return true;
                }
            }
        } else {
            payload
        };

        let mut offset = 0usize;
        while offset + 4 <= data.len() {
            let sub_size = i32::from_le_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]);
            offset += 4;

            if sub_size <= 0 {
                break;
            }

            let sub_size = sub_size as usize;
            if offset + sub_size > data.len() {
                break;
            }

            let sub_data = data[offset..offset + sub_size].to_vec();
            offset += sub_size;

            match self.get_packet_msg(sub_data) {
                Some(sub_packet) => {
                    // Boxed, or unpacking and dispatching would be an
                    // infinitely sized async recursion.
                    if !Box::pin(self.dispatch_client_msg(Some(sub_packet.as_ref()))).await {
                        return false;
                    }
                }
                // An unparseable message inside a Multi disconnects. Just
                // returning `false` would end the dispatch loop and leave the
                // connection open with nobody reading it.
                None => return Box::pin(self.dispatch_client_msg(None)).await,
            }
        }

        true
    }

    async fn handle_logon_response(self: &Arc<Self>, packet: &dyn IPacketMsg) {
        if !packet.is_proto() {
            // A non-protobuf logon response comes from connecting without ever
            // sending a ClientLogon. It always fails; nothing to do.
            self.log_debug(
                "CMClient",
                "Got non-proto logon response, this is indicative of no logon attempt after connecting.",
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

            let heartbeat_seconds = response.body().legacy_out_of_game_heartbeat_seconds.unwrap_or(0);

            self.restart_heart_beat(Duration::from_secs(heartbeat_seconds.max(0) as u64));

            // We're logged on, so the moves that got us here are done.
        } else if logon_result == EResult::TryAnotherCM || logon_result == EResult::ServiceUnavailable {
            let connection = self.connection.read().clone();
            if let Some(connection) = connection {
                if connection.current_end_point().is_some() {
                    if let Some(record) = self.current_record.read().clone() {
                        self.servers.try_mark(&record, connection.protocol_types(), ServerQuality::Bad);
                    }
                }
            }

            // Move to another server ourselves; the connection this arrived on
            // is still perfectly healthy.
        } else {
            // The logon was refused (wrong password, expired token, Steam Guard
            // code needed). It would fail the same way on another server, and
            // retrying a wrong password is how accounts get rate limited.
        }
    }

    async fn handle_logged_off(self: &Arc<Self>, packet: &dyn IPacketMsg) {
        *self.session_id.write() = None;
        *self.steam_id.write() = None;
        *self.cell_id.write() = None;
        *self.public_ip.write() = None;
        *self.ip_country_code.write() = None;
        *self.user_country_code.write() = None;

        self.stop_heart_beat();

        // The session is over; never log back on automatically. Especially not
        // after `LoggedInElsewhere`: logging back on would kick the other
        // session, which would then do the same to us.

        if !packet.is_proto() {
            return;
        }

        let Ok(logoff) = ClientMsgProtobuf::<CMsgClientLoggedOff>::from_packet(packet) else {
            return;
        };

        let logoff_result = logoff
            .body()
            .eresult
            .and_then(EResult::from_value)
            .unwrap_or(EResult::Invalid);

        if logoff_result == EResult::TryAnotherCM || logoff_result == EResult::ServiceUnavailable {
            let connection = self.connection.read().clone();
            if let Some(connection) = connection {
                if connection.current_end_point().is_some() {
                    if let Some(record) = self.current_record.read().clone() {
                        self.servers.try_mark(&record, connection.protocol_types(), ServerQuality::Bad);
                    }
                }
            }
        }
    }

    async fn handle_server_unavailable(self: &Arc<Self>, packet: &dyn IPacketMsg) {
        self.log_debug(
            "SteamClient",
            &format!("A server was not available for request: '{}'", packet.msg_type().value()),
        );
        self.disconnect_with(false).await;
    }

    async fn handle_session_token(self: &Arc<Self>, packet: &dyn IPacketMsg) {
        let Ok(token) = ClientMsgProtobuf::<CMsgClientSessionToken>::from_packet(packet) else {
            return;
        };

        self.session_token.store(token.body().token.unwrap_or(0), Ordering::SeqCst);
    }

    /// Resets the session state and announces the disconnect. Callers make sure
    /// this runs once per session.
    async fn teardown(&self, connection: Option<&Arc<dyn Connection>>, user_initiated: bool) {
        self.is_connected.store(false, Ordering::SeqCst);

        let expect_disconnection = self.expect_disconnection.load(Ordering::SeqCst);

        if !user_initiated && !expect_disconnection {
            if let Some(connection) = connection {
                if connection.current_end_point().is_some() {
                    if let Some(record) = self.current_record.read().clone() {
                        self.servers.try_mark(&record, connection.protocol_types(), ServerQuality::Bad);
                    }
                }
            }
        }

        if user_initiated {
            // The user disconnected, so the session is over.
        }

        *self.session_id.write() = None;
        *self.steam_id.write() = None;

        self.stop_heart_beat();

        self.on_client_disconnected(user_initiated || expect_disconnection).await;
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

/// Whether two handles point at the same connection. Only the data pointers
/// are compared, since the vtable half of a `dyn` pointer isn't guaranteed to
/// be unique.
fn same_connection(a: &Arc<dyn Connection>, b: &Arc<dyn Connection>) -> bool {
    std::ptr::eq(Arc::as_ptr(a) as *const (), Arc::as_ptr(b) as *const ())
}

/// Upper bound for a decompressed `CMsgMulti` body; mirrors the TCP frame cap.
const MAX_MULTI_UNZIPPED_SIZE: usize = 16 * 1024 * 1024;

/// The announced decompressed size of a `Multi` body, or `None` when it is
/// implausibly large.
fn checked_multi_size(unzipped: u32) -> Option<usize> {
    let size = unzipped as usize;
    (size <= MAX_MULTI_UNZIPPED_SIZE).then_some(size)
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingDispatcher {
        received: AtomicUsize,
    }

    #[async_trait]
    impl ClientMsgDispatcher for CountingDispatcher {
        async fn on_client_msg_received(&self, _client: &CMClient, _packet: &dyn IPacketMsg) -> bool {
            self.received.fetch_add(1, Ordering::SeqCst);
            true
        }

        async fn on_client_connected(&self, _client: &CMClient) {}

        async fn on_client_disconnected(&self, _client: &CMClient, _user_initiated: bool) {}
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

    fn multi_packet(payload: Vec<u8>, size_unzipped: u32) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgMulti>::new(EMsg::Multi);
        message.body_mut().message_body = Some(payload);
        message.body_mut().size_unzipped = Some(size_unzipped);

        PacketClientMsgProtobuf::new(EMsg::Multi, message.serialize())
            .expect("a serialized multi message is a valid packet")
    }

    fn client(dispatcher: Arc<CountingDispatcher>) -> Arc<CMClient> {
        Arc::new(CMClient::new(
            Arc::new(SteamConfiguration::create_default()),
            "test",
            dispatcher,
        ))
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
        assert_eq!(
            None,
            checked_multi_size(MAX_MULTI_UNZIPPED_SIZE as u32 + 1)
        );
        assert_eq!(None, checked_multi_size(u32::MAX));
    }

    #[tokio::test]
    async fn handle_multi_rejects_an_announced_size_larger_than_the_output() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let body = sub_messages(&[
            ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat).serialize(),
        ]);
        let packet = multi_packet(gzip(&body), body.len() as u32 + 1);

        assert!(client.handle_multi(&packet).await);
        assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_multi_rejects_an_implausible_announced_size() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let packet = multi_packet(gzip(b"anything"), MAX_MULTI_UNZIPPED_SIZE as u32 + 1);

        assert!(!client.handle_multi(&packet).await);
        assert_eq!(0, dispatcher.received.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_multi_dispatches_the_messages_of_a_valid_gzip_multi() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let client = client(dispatcher.clone());

        let body = sub_messages(&[
            ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat).serialize(),
            ClientMsgProtobuf::<CMsgClientHeartBeat>::new(EMsg::ClientHeartBeat).serialize(),
        ]);
        let packet = multi_packet(gzip(&body), body.len() as u32);

        assert!(client.handle_multi(&packet).await);
        assert_eq!(2, dispatcher.received.load(Ordering::SeqCst));
    }
}
