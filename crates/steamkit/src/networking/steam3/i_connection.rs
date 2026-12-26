//! The connection trait and its events.
//!
//! [`IConnection`] is implemented by the transports (TCP, UDP, WebSocket). Their
//! events come through [`ConnectionEvents`], in two forms:
//!
//! * [`ConnectionEvents::events`] is one ordered stream of
//!   [`ConnectionEvent`]s that applies back-pressure instead of dropping
//!   events while the stream stays open. Anything protocol-related should use
//!   this, and the crate itself only uses this.
//! * Three per-event `broadcast` receivers, for callers that only care about one
//!   kind of event. A receiver that falls more than [`CONNECTION_EVENT_CAPACITY`]
//!   events behind gets `RecvError::Lagged` and loses events, and the three
//!   channels aren't ordered relative to each other.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc};

use crate::error::SteamError;

use super::disconnected_event_args::DisconnectedEventArgs;
use super::net_msg_event_args::NetMsgEventArgs;
use super::protocol_type::ProtocolTypes;

/// Capacity of each per-event broadcast channel.
pub const CONNECTION_EVENT_CAPACITY: usize = 64;

/// Capacity of every subscriber's ordered event stream, in events.
///
/// One event can carry a frame of up to 16 MiB, so a subscriber holds at most
/// this many queued events plus one event a parked producer is handing over:
/// `(CONNECTION_EVENT_QUEUE_CAPACITY + 1) * 16 MiB` (272 MiB) in the worst
/// case. A producer that finds the stream full waits for the subscriber to
/// drain it, which stops the transport reading ahead from the network. Sixteen
/// events leave room for ordinary bursts without letting a hostile peer queue
/// an unbounded amount.
pub const CONNECTION_EVENT_QUEUE_CAPACITY: usize = 16;

/// A transport connection to a CM server.
#[async_trait]
pub trait IConnection: Send + Sync {
    /// The remote endpoint of the current connection.
    ///
    /// This is `Some` between the `Connected` and `Disconnected` events,
    /// inclusive.
    fn current_end_point(&self) -> Option<SocketAddr>;

    /// The type of communication protocol that this connection uses.
    fn protocol_types(&self) -> ProtocolTypes;

    /// Connects to the specified endpoint.
    async fn connect(&self, end_point: SocketAddr, timeout: Duration) -> Result<(), SteamError>;

    /// Disconnects. `user_initiated` is `true` when the caller asked for it.
    async fn disconnect(&self, user_initiated: bool);

    /// Sends the specified data packet.
    async fn send(&self, data: Bytes) -> Result<(), SteamError>;

    /// The local IP of the underlying socket, when one is bound.
    fn local_ip(&self) -> Option<IpAddr>;
}

/// One event raised by a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionEvent {
    /// A message was received.
    NetMsgReceived(NetMsgEventArgs),
    /// The connection is established.
    Connected,
    /// The connection is gone.
    Disconnected(DisconnectedEventArgs),
}

/// The events of a connection. Every [`IConnection`] in this crate implements
/// this too.
pub trait ConnectionEvents: Send + Sync {
    /// Subscribes to all three events as one stream.
    ///
    /// The stream holds up to [`CONNECTION_EVENT_QUEUE_CAPACITY`] queued events
    /// (plus at most one event a blocked producer is handing over) and delivers
    /// them in the order the connection raised them. A producer that fills it
    /// waits for this subscriber to drain it, so `NetMsgReceived` and
    /// `Connected` events are not dropped for being slow, and the connection
    /// stops reading from the network while this subscriber is behind.
    ///
    /// If the stream is still full when the connection goes away, it ends
    /// after the events already queued (and any event already in flight)
    /// instead of delivering a `Disconnected` event. A receiver that is kept
    /// alive with a full queue keeps a producer waiting, including a later
    /// `connect` on a reused transport: keep draining it or drop it.
    ///
    /// Subscribe before calling `connect`, or the first events are missed.
    fn events(&self) -> mpsc::Receiver<ConnectionEvent>;

    /// Subscribes to the `NetMsgReceived` event.
    fn net_msg_received(&self) -> broadcast::Receiver<NetMsgEventArgs>;

    /// Subscribes to the `Connected` event.
    fn connected(&self) -> broadcast::Receiver<()>;

    /// Subscribes to the `Disconnected` event.
    fn disconnected(&self) -> broadcast::Receiver<DisconnectedEventArgs>;
}

/// A connection that also publishes its events.
/// [`EnvelopeEncryptedConnection`](super::envelope_encrypted_connection::EnvelopeEncryptedConnection)
/// takes its inner connection as an `Arc<dyn Connection>`.
pub trait Connection: IConnection + ConnectionEvents {}

impl<T> Connection for T where T: IConnection + ConnectionEvents + ?Sized {}

/// The sending halves of the connection event channels, used by every
/// connection type. Clones share the same channels.
#[derive(Clone, Debug)]
pub struct ConnectionEventSenders {
    net_msg_received: broadcast::Sender<NetMsgEventArgs>,
    connected: broadcast::Sender<()>,
    disconnected: broadcast::Sender<DisconnectedEventArgs>,
    /// Subscribers of the ordered stream.
    subscribers: Arc<Mutex<SubscriberRegistry>>,
    /// Held from before an event is handed to any subscriber until it has been
    /// handed to all of them, which gives events raised from different tasks
    /// one order that every subscriber agrees on.
    order: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Default)]
struct SubscriberRegistry {
    next_id: u64,
    subscribers: Vec<OrderedSubscriber>,
}

#[derive(Debug)]
struct OrderedSubscriber {
    id: u64,
    sender: mpsc::Sender<ConnectionEvent>,
}

impl ConnectionEventSenders {
    /// Creates the event channels; `capacity` is the size of each broadcast channel.
    pub fn new(capacity: usize) -> Self {
        let (net_msg_received, _) = broadcast::channel(capacity);
        let (connected, _) = broadcast::channel(capacity);
        let (disconnected, _) = broadcast::channel(capacity);

        Self {
            net_msg_received,
            connected,
            disconnected,
            subscribers: Arc::new(Mutex::new(SubscriberRegistry::default())),
            order: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Creates a new set of event channels with [`CONNECTION_EVENT_CAPACITY`].
    pub fn with_default_capacity() -> Self {
        Self::new(CONNECTION_EVENT_CAPACITY)
    }

    /// Subscribes to the ordered, lossless stream of all three events.
    ///
    /// The stream holds up to [`CONNECTION_EVENT_QUEUE_CAPACITY`] events.
    pub fn subscribe_events(&self) -> mpsc::Receiver<ConnectionEvent> {
        let (sender, receiver) = mpsc::channel(CONNECTION_EVENT_QUEUE_CAPACITY);
        let mut registry = self.subscribers.lock();
        let id = registry.next_id;
        registry.next_id = registry.next_id.wrapping_add(1);
        registry.subscribers.push(OrderedSubscriber { id, sender });
        receiver
    }

    /// The number of live subscribers of the ordered stream.
    pub fn event_subscriber_count(&self) -> usize {
        let mut registry = self.subscribers.lock();
        registry
            .subscribers
            .retain(|subscriber| !subscriber.sender.is_closed());
        registry.subscribers.len()
    }

    /// Subscribes to the `NetMsgReceived` event.
    pub fn subscribe_net_msg_received(&self) -> broadcast::Receiver<NetMsgEventArgs> {
        self.net_msg_received.subscribe()
    }

    /// Subscribes to the `Connected` event.
    pub fn subscribe_connected(&self) -> broadcast::Receiver<()> {
        self.connected.subscribe()
    }

    /// Subscribes to the `Disconnected` event.
    pub fn subscribe_disconnected(&self) -> broadcast::Receiver<DisconnectedEventArgs> {
        self.disconnected.subscribe()
    }

    /// Raises the `NetMsgReceived` event. It's dropped if nobody is subscribed.
    ///
    /// Waits for each subscriber whose ordered stream is full to drain it;
    /// that wait is what applies back-pressure to the transport.
    pub async fn emit_net_msg_received(&self, args: NetMsgEventArgs) {
        if self.net_msg_received.receiver_count() > 0 {
            let _ = self.net_msg_received.send(args.clone());
        }
        self.publish_ordered(ConnectionEvent::NetMsgReceived(args))
            .await;
    }

    /// Raises the `Connected` event.
    pub async fn emit_connected(&self) {
        let _ = self.connected.send(());
        self.publish_ordered(ConnectionEvent::Connected).await;
    }

    /// Raises the `Disconnected` event.
    ///
    /// Teardown never waits for queue space. When no other ordered publish is
    /// in flight the event is handed to every subscriber that has room, and a
    /// subscriber whose stream is full is closed instead. When an ordered
    /// publish is in flight every subscriber's stream is closed, so the
    /// disconnect can never overtake that earlier event. A closed stream still
    /// yields the events already queued (and the in-flight event, if it lands)
    /// and then ends without a `Disconnected` item, so the consumer sees the
    /// disconnect as the end of the stream. This keeps a disconnect from
    /// waiting on a consumer that is itself blocked in `disconnect`.
    pub async fn emit_disconnected(&self, args: DisconnectedEventArgs) {
        let _ = self.disconnected.send(args);

        match self.order.try_lock() {
            Ok(_order) => {
                self.publish_disconnected(ConnectionEvent::Disconnected(args));
            }
            Err(_) => {
                // An ordered publish holds the lock and may already have
                // cloned its senders, so enqueueing the disconnect now could
                // overtake that event. Close every subscriber's stream instead:
                // the in-flight event lands (if the receiver drains) and the
                // stream then ends after the events already queued.
                self.subscribers.lock().subscribers.clear();
            }
        }
    }

    /// Hands an event to every subscriber of the ordered stream in order,
    /// waiting for capacity where a subscriber is behind, and drops the ones
    /// that have gone away.
    async fn publish_ordered(&self, event: ConnectionEvent) {
        let _order = self.order.lock().await;

        let targets: Vec<OrderedSubscriber> = {
            let registry = self.subscribers.lock();
            registry
                .subscribers
                .iter()
                .map(|subscriber| OrderedSubscriber {
                    id: subscriber.id,
                    sender: subscriber.sender.clone(),
                })
                .collect()
        };

        let Some((last, rest)) = targets.split_last() else {
            return;
        };

        let mut closed = Vec::new();
        for subscriber in rest {
            if subscriber.sender.send(event.clone()).await.is_err() {
                closed.push(subscriber.id);
            }
        }
        if last.sender.send(event).await.is_err() {
            closed.push(last.id);
        }

        if !closed.is_empty() {
            self.remove_subscribers(&closed);
        }
    }

    /// Hands the final event to the subscribers that have room, without
    /// waiting, and closes the streams of the rest. Called with the `order`
    /// lock held, so no ordered publish is in flight and the disconnect is
    /// strictly after every earlier event.
    fn publish_disconnected(&self, event: ConnectionEvent) {
        let mut registry = self.subscribers.lock();

        if let [only] = registry.subscribers.as_slice() {
            // Common case: one subscriber, so no need to clone the event.
            if only.sender.try_send(event).is_err() {
                registry.subscribers.clear();
            }
            return;
        }

        registry
            .subscribers
            .retain(|subscriber| subscriber.sender.try_send(event.clone()).is_ok());
    }

    fn remove_subscribers(&self, ids: &[u64]) {
        let mut registry = self.subscribers.lock();
        registry
            .subscribers
            .retain(|subscriber| !ids.contains(&subscriber.id));
    }
}

impl Default for ConnectionEventSenders {
    fn default() -> Self {
        Self::with_default_capacity()
    }
}
