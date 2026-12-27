//! One WebSocket connection attempt: URI construction, message framing, the
//! read loop and the send path.
//!
//! The socket itself is behind the [`WebSocketSocket`] and [`WebSocketFactory`]
//! traits. [`TungsteniteWebSocketSocket`] is the real implementation; tests can
//! plug in their own.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use futures::{Sink, SinkExt, Stream, StreamExt};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::Error as WebSocketError;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::error::SteamError;
use crate::steam::discovery::server_record::is_valid_host;

use super::disconnected_event_args::DisconnectedEventArgs;
use super::i_connection::ConnectionEventSenders;
use super::net_msg_event_args::NetMsgEventArgs;

/// The path of the Steam websocket endpoint.
pub const WEBSOCKET_PATH: &str = "/cmsocket/";

/// The scheme of the Steam websocket endpoint.
pub const WEBSOCKET_SCHEME: &str = "wss";

/// The name of the header that carries the `User-Agent` of the upgrade request.
const USER_AGENT: HeaderName = HeaderName::from_static("user-agent");

/// The type of a websocket message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSocketMessageType {
    /// A UTF-8 text message.
    Text,
    /// A binary message.
    Binary,
    /// The close frame.
    Close,
}

/// The outcome of a single websocket receive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSocketReceive {
    /// The number of bytes carried by the message.
    pub data: Bytes,
    /// Whether this was the last chunk of the message.
    pub end_of_message: bool,
    /// The type of the message.
    pub message_type: WebSocketMessageType,
}

/// How often a keep-alive control frame is sent, matching the .NET
/// `ClientWebSocket.KeepAliveInterval` default.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// The largest complete websocket message the transport accepts: the same
/// 16 MiB frame budget as the TCP transport, plus the envelope overhead
/// (16-byte IV and up to one AES block of padding).
///
/// [`WebSocketContext`] enforces this on every chunk and on the running total
/// of a message reassembled from several chunks. A custom [`WebSocketFactory`]
/// or [`WebSocketSocket`] that opens its own websocket should pass this value
/// as the `max_message_size` and `max_frame_size` of its configuration.
pub const WS_MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024 + 32;

/// The most continuation chunks accepted while reassembling one binary
/// message. A shipped websocket delivers every message whole (one chunk), so
/// this only bounds a custom [`WebSocketSocket`] that keeps a message open
/// with empty or tiny chunks.
pub(super) const MAX_WEBSOCKET_REASSEMBLY_CHUNKS: usize = 4096;

/// The most bytes of a text frame that get written to the debug log.
const MAX_LOGGED_TEXT_BYTES: usize = 256;

/// The tungstenite configuration shared by every WebSocket opening path.
fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(WS_MAX_MESSAGE_SIZE))
        .max_frame_size(Some(WS_MAX_MESSAGE_SIZE))
}

/// A WebSocket socket.
#[async_trait]
pub trait WebSocketSocket: Send + Sync {
    /// Sends a binary message.
    async fn send_binary(&self, data: Bytes) -> Result<(), SteamError>;

    /// Receives the next chunk of a message.
    ///
    /// Implementations must either return each whole message in one call with
    /// `end_of_message = true`, or split messages into chunks while honouring
    /// [`WS_MAX_MESSAGE_SIZE`]: [`WebSocketContext`] sums the chunks of a
    /// message and disconnects when the total would exceed the limit or when
    /// the message takes more than a bounded number of continuation chunks,
    /// so a socket that keeps a message open past the budget is dropped.
    async fn receive(&self) -> Result<WebSocketReceive, SteamError>;

    /// Sends a keep-alive control frame.
    ///
    /// The default implementation does nothing.
    async fn keep_alive(&self) -> Result<(), SteamError> {
        Ok(())
    }

    /// Closes the socket.
    async fn close(&self) -> Result<(), SteamError>;

    /// Whether the socket is still open.
    fn is_open(&self) -> bool;
}

/// Creates websocket sockets.
#[async_trait]
pub trait WebSocketFactory: Send + Sync {
    /// Connects to `uri`, giving up after `timeout`.
    async fn connect(
        &self,
        uri: &str,
        timeout: Duration,
    ) -> Result<Arc<dyn WebSocketSocket>, SteamError>;
}

/// A single WebSocket connection attempt, with its own read loop.
#[derive(Debug)]
pub struct WebSocketContext {
    end_point: SocketAddr,
    uri: String,
    events: ConnectionEventSenders,
    cancel: CancellationToken,
    disconnect_notified: AtomicBool,
}

impl WebSocketContext {
    /// Creates a context for the given endpoint.
    pub fn new(end_point: SocketAddr, events: ConnectionEventSenders) -> Self {
        Self::new_with_uri(end_point, construct_uri(end_point), events)
    }

    /// Creates a context for the given endpoint and URI. The URI is passed in
    /// because it needs the host name, which `end_point` doesn't have.
    pub fn new_with_uri(
        end_point: SocketAddr,
        uri: String,
        events: ConnectionEventSenders,
    ) -> Self {
        Self {
            end_point,
            uri,
            events,
            cancel: CancellationToken::new(),
            disconnect_notified: AtomicBool::new(false),
        }
    }

    /// The endpoint this context is connected to.
    pub fn end_point(&self) -> SocketAddr {
        self.end_point
    }

    /// The websocket URI this context connects to.
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// Whether the context has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Cancels the run loop.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Raises the `Disconnected` event exactly once.
    pub async fn notify_disconnected(&self, user_initiated: bool) {
        if !self.disconnect_notified.swap(true, Ordering::SeqCst) {
            self.events
                .emit_disconnected(DisconnectedEventArgs::new(user_initiated))
                .await;
        }
    }

    /// Starts the read loop.
    pub fn start(self: Arc<Self>, socket: Arc<dyn WebSocketSocket>) {
        tokio::spawn(async move {
            self.run_loop(socket).await;
        });
    }

    async fn run_loop(self: Arc<Self>, socket: Arc<dyn WebSocketSocket>) {
        if self.cancel.is_cancelled() {
            self.notify_disconnected(false).await;
            return;
        }

        self.events.emit_connected().await;

        let mut keep_alive = tokio::time::interval_at(
            tokio::time::Instant::now() + KEEP_ALIVE_INTERVAL,
            KEEP_ALIVE_INTERVAL,
        );

        'read: loop {
            if self.cancel.is_cancelled() {
                break;
            }

            let received = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break,
                _ = keep_alive.tick() => {
                    if socket.keep_alive().await.is_err() {
                        break;
                    }

                    continue;
                }
                result = socket.receive() => result,
            };

            let Ok(received) = received else {
                break;
            };

            match received.message_type {
                WebSocketMessageType::Binary => {
                    // The limit applies to the whole message, not to a single
                    // chunk: this checks the first chunk and the running total
                    // across the continuation chunks below.
                    if received.data.len() > WS_MAX_MESSAGE_SIZE {
                        self.notify_disconnected(false).await;
                        return;
                    }

                    let WebSocketReceive {
                        data,
                        mut end_of_message,
                        ..
                    } = received;

                    let mut message = data.to_vec();
                    // Release the socket's buffer before the message is
                    // reassembled and queued so it isn't held twice.
                    drop(data);

                    let mut continuation_chunks = 0usize;

                    while !end_of_message {
                        if self.cancel.is_cancelled() {
                            break 'read;
                        }

                        // A socket that never finishes a message with empty or
                        // tiny chunks would otherwise keep this loop busy
                        // forever without ever crossing the byte budget.
                        continuation_chunks += 1;
                        if continuation_chunks > MAX_WEBSOCKET_REASSEMBLY_CHUNKS {
                            tracing::debug!(
                                "WebSocketContext: dropping a binary message with more than {} continuation chunks",
                                MAX_WEBSOCKET_REASSEMBLY_CHUNKS
                            );
                            self.notify_disconnected(false).await;
                            return;
                        }

                        let received = tokio::select! {
                            biased;
                            _ = self.cancel.cancelled() => break 'read,
                            result = socket.receive() => result,
                        };

                        let Ok(next) = received else {
                            self.notify_disconnected(false).await;
                            return;
                        };

                        if next.message_type != WebSocketMessageType::Binary {
                            self.notify_disconnected(false).await;
                            return;
                        }

                        // `message.len()` never exceeds `WS_MAX_MESSAGE_SIZE`,
                        // so the subtraction cannot underflow; this refuses
                        // the chunk that would push the total over the budget.
                        if next.data.len() > WS_MAX_MESSAGE_SIZE - message.len() {
                            self.notify_disconnected(false).await;
                            return;
                        }

                        message.extend_from_slice(&next.data);
                        end_of_message = next.end_of_message;
                    }

                    if !message.is_empty() {
                        self.events
                            .emit_net_msg_received(NetMsgEventArgs {
                                data: message,
                                end_point: self.end_point,
                            })
                            .await;
                    }
                }
                WebSocketMessageType::Text => {
                    let logged = &received.data[..received.data.len().min(MAX_LOGGED_TEXT_BYTES)];
                    tracing::debug!(
                        "WebSocketContext: Received websocket text message ({} bytes): \"{}\"",
                        received.data.len(),
                        String::from_utf8_lossy(logged)
                    );
                    self.notify_disconnected(false).await;
                    return;
                }
                WebSocketMessageType::Close => {
                    self.notify_disconnected(false).await;
                    return;
                }
            }
        }

        let _ = socket.close().await;
        self.notify_disconnected(false).await;
    }
}

/// Builds the WebSocket URI for an endpoint.
pub fn construct_uri(end_point: SocketAddr) -> String {
    uri_for_host(&format_host(end_point.ip()), end_point.port())
}

/// Builds the WebSocket URI for a host name and port.
///
/// The host is validated first: it comes from a server list, and a host such
/// as `cmp1.steamserver.net@attacker.example` would otherwise be re-interpreted
/// by the URL parser and connect to `attacker.example`.
pub fn construct_uri_for_host(host: &str, port: u16) -> Result<String, SteamError> {
    if !is_valid_host(host) {
        return Err(SteamError::InvalidArgument(format!(
            "Invalid host for a WebSocket URI: {host:?}"
        )));
    }

    Ok(uri_for_host(host, port))
}

fn uri_for_host(host: &str, port: u16) -> String {
    format!("{WEBSOCKET_SCHEME}://{host}:{port}{WEBSOCKET_PATH}")
}

fn format_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

type TungsteniteSink = Box<dyn Sink<Message, Error = WebSocketError> + Unpin + Send>;

type TungsteniteStream = Box<dyn Stream<Item = Result<Message, WebSocketError>> + Unpin + Send>;

/// A WebSocket socket backed by `tokio-tungstenite`.
pub struct TungsteniteWebSocketSocket {
    sink: tokio::sync::Mutex<Option<TungsteniteSink>>,
    stream: tokio::sync::Mutex<Option<TungsteniteStream>>,
    open: AtomicBool,
}

impl std::fmt::Debug for TungsteniteWebSocketSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TungsteniteWebSocketSocket")
            .field("open", &self.open.load(Ordering::SeqCst))
            .finish()
    }
}

impl TungsteniteWebSocketSocket {
    fn new<S>(socket: tokio_tungstenite::WebSocketStream<S>) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (sink, stream) = socket.split();

        Self {
            sink: tokio::sync::Mutex::new(Some(Box::new(sink))),
            stream: tokio::sync::Mutex::new(Some(Box::new(stream))),
            open: AtomicBool::new(true),
        }
    }
}

#[async_trait]
impl WebSocketSocket for TungsteniteWebSocketSocket {
    async fn send_binary(&self, data: Bytes) -> Result<(), SteamError> {
        let mut guard = self.sink.lock().await;

        let Some(sink) = guard.as_mut() else {
            return Err(SteamError::Connection("websocket is closed".to_string()));
        };

        sink.send(Message::Binary(data))
            .await
            .map_err(|err| SteamError::Connection(format!("websocket send failed: {err}")))
    }

    async fn keep_alive(&self) -> Result<(), SteamError> {
        let mut guard = self.sink.lock().await;

        let Some(sink) = guard.as_mut() else {
            return Err(SteamError::Connection("websocket is closed".to_string()));
        };

        sink.send(Message::Pong(Bytes::new()))
            .await
            .map_err(|err| SteamError::Connection(format!("websocket keep-alive failed: {err}")))
    }

    async fn receive(&self) -> Result<WebSocketReceive, SteamError> {
        let mut guard = self.stream.lock().await;

        let Some(stream) = guard.as_mut() else {
            return Err(SteamError::Connection("websocket is closed".to_string()));
        };

        match stream.next().await {
            Some(Ok(Message::Binary(payload))) => Ok(WebSocketReceive {
                data: payload.into(),
                end_of_message: true,
                message_type: WebSocketMessageType::Binary,
            }),
            Some(Ok(Message::Text(text))) => Ok(WebSocketReceive {
                data: Bytes::copy_from_slice(text.as_str().as_bytes()),
                end_of_message: true,
                message_type: WebSocketMessageType::Text,
            }),
            Some(Ok(Message::Close(_))) => {
                self.open.store(false, Ordering::SeqCst);

                Ok(WebSocketReceive {
                    data: Bytes::new(),
                    end_of_message: true,
                    message_type: WebSocketMessageType::Close,
                })
            }
            Some(Ok(_)) => Ok(WebSocketReceive {
                data: Bytes::new(),
                end_of_message: true,
                message_type: WebSocketMessageType::Binary,
            }),
            Some(Err(err)) => Err(SteamError::Connection(format!(
                "websocket read failed: {err}"
            ))),
            None => {
                self.open.store(false, Ordering::SeqCst);

                Err(SteamError::Connection("websocket stream ended".to_string()))
            }
        }
    }

    async fn close(&self) -> Result<(), SteamError> {
        self.open.store(false, Ordering::SeqCst);

        let sink = self.sink.lock().await.take();
        if let Some(mut sink) = sink {
            let _ = sink.close().await;
        }

        Ok(())
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }
}

/// Creates `tokio-tungstenite` backed websocket sockets.
#[derive(Clone, Debug, Default)]
pub struct TungsteniteWebSocketFactory {
    user_agent: Option<String>,
}

impl TungsteniteWebSocketFactory {
    /// Creates a factory that sends no `User-Agent` header.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a factory that sends the given `User-Agent` with the upgrade
    /// request.
    pub fn with_user_agent(user_agent: impl Into<String>) -> Self {
        Self {
            user_agent: Some(user_agent.into()),
        }
    }
}

#[async_trait]
impl WebSocketFactory for TungsteniteWebSocketFactory {
    async fn connect(
        &self,
        uri: &str,
        timeout: Duration,
    ) -> Result<Arc<dyn WebSocketSocket>, SteamError> {
        let request = match &self.user_agent {
            Some(user_agent) => {
                let mut request: Request<()> = uri.into_client_request().map_err(|error| {
                    SteamError::Connection(format!("invalid websocket URI: {error}"))
                })?;

                request.headers_mut().insert(
                    USER_AGENT,
                    HeaderValue::from_str(user_agent).map_err(|error| {
                        SteamError::Connection(format!("invalid user agent: {error}"))
                    })?,
                );

                request
            }
            None => uri.into_client_request().map_err(|error| {
                SteamError::Connection(format!("invalid websocket URI: {error}"))
            })?,
        };

        let host = request.uri().host().unwrap_or_default().to_string();
        let port = request.uri().port_u16().unwrap_or(443);

        let connect = async {
            if let Some(proxy) = super::proxy::proxy_for(&host, port) {
                let stream = super::proxy::connect_through(&proxy, &host, port).await?;

                return tokio_tungstenite::client_async_tls_with_config(
                    request,
                    stream,
                    Some(websocket_config()),
                    None,
                )
                .await
                .map_err(|error| {
                    SteamError::Connection(format!("websocket handshake failed: {error}"))
                });
            }

            tokio_tungstenite::connect_async_with_config(request, Some(websocket_config()), false)
                .await
                .map_err(|error| {
                    SteamError::Connection(format!("websocket handshake failed: {error}"))
                })
        };

        let (socket, _response) = match tokio::time::timeout(timeout, connect).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(SteamError::Timeout(timeout)),
        };

        Ok(Arc::new(TungsteniteWebSocketSocket::new(socket)))
    }
}

/// Creates websocket sockets through a configured `reqwest::Client`, so the
/// client's proxy, TLS and custom handlers apply to the upgrade, like the C#
/// `ClientWebSocket.ConnectAsync(uri, invoker, ...)`.
#[derive(Clone, Debug)]
pub struct ReqwestWebSocketFactory {
    client: reqwest::Client,
}

impl ReqwestWebSocketFactory {
    /// Creates a factory that opens sockets through `client`.
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl WebSocketFactory for ReqwestWebSocketFactory {
    async fn connect(
        &self,
        uri: &str,
        timeout: Duration,
    ) -> Result<Arc<dyn WebSocketSocket>, SteamError> {
        let http_uri = websocket_uri_to_http(uri)?;

        let key = base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 16]>());

        let request = self
            .client
            .get(http_uri)
            .version(reqwest::Version::HTTP_11)
            .header(reqwest::header::CONNECTION, "Upgrade")
            .header(reqwest::header::UPGRADE, "websocket")
            .header(reqwest::header::SEC_WEBSOCKET_VERSION, "13")
            .header(reqwest::header::SEC_WEBSOCKET_KEY, &key);

        let response = tokio::time::timeout(timeout, request.send())
            .await
            .map_err(|_| SteamError::Timeout(timeout))?
            .map_err(|error| {
                SteamError::Connection(format!("websocket upgrade failed: {error}"))
            })?;

        if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            return Err(SteamError::Connection(format!(
                "websocket upgrade failed: HTTP {}",
                response.status()
            )));
        }

        let accept = response
            .headers()
            .get(reqwest::header::SEC_WEBSOCKET_ACCEPT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();

        if accept != websocket_accept_key(&key) {
            return Err(SteamError::Connection(
                "websocket upgrade failed: bad Sec-WebSocket-Accept".to_string(),
            ));
        }

        let upgraded = response.upgrade().await.map_err(|error| {
            SteamError::Connection(format!("websocket upgrade failed: {error}"))
        })?;

        let socket = tokio_tungstenite::WebSocketStream::from_raw_socket(
            upgraded,
            Role::Client,
            Some(websocket_config()),
        )
        .await;

        Ok(Arc::new(TungsteniteWebSocketSocket::new(socket)))
    }
}

fn websocket_uri_to_http(uri: &str) -> Result<String, SteamError> {
    if let Some(rest) = uri.strip_prefix("wss://") {
        return Ok(format!("https://{rest}"));
    }

    if let Some(rest) = uri.strip_prefix("ws://") {
        return Ok(format!("http://{rest}"));
    }

    Err(SteamError::Connection(format!(
        "invalid websocket URI: {uri}"
    )))
}

fn websocket_accept_key(key: &str) -> String {
    const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(GUID.as_bytes());

    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_config_matches_the_cm_frame_budget() {
        let config = websocket_config();

        assert_eq!(Some(16 * 1024 * 1024 + 32), config.max_message_size);
        assert_eq!(Some(16 * 1024 * 1024 + 32), config.max_frame_size);
        assert_eq!(Some(WS_MAX_MESSAGE_SIZE), config.max_message_size);
    }
}
