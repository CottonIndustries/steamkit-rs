//! The client that connects to the Steam network.
//!
//! It owns a [`CMClient`] for the connection itself and adds the message
//! handlers and the callback queue on top.

use std::any::{Any, TypeId};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use crate::base::client_msg::IClientMsg;
use crate::base::generated::steam_language::EMsg;
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamError;
use crate::steam::authentication::steam_authentication::SteamAuthentication;
use crate::steam::cm_client::{CMClient, ClientMsgDispatcher};
use crate::steam::discovery::server_record::ServerRecord;
use crate::steam::discovery::smart_cm_server_list::SmartCMServerList;
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::handlers::steam_apps::steam_apps::SteamApps;
use crate::steam::handlers::steam_auth_ticket::steam_auth_ticket::SteamAuthTicket;
use crate::steam::handlers::steam_cloud::steam_cloud::SteamCloud;
use crate::steam::handlers::steam_content::steam_content::SteamContent;
use crate::steam::handlers::steam_friends::steam_friends::SteamFriends;
use crate::steam::handlers::steam_game_coordinator::steam_game_coordinator::SteamGameCoordinator;
use crate::steam::handlers::steam_game_server::steam_game_server::SteamGameServer;
use crate::steam::handlers::steam_master_server::steam_master_server::SteamMasterServer;
use crate::steam::handlers::steam_matchmaking::steam_matchmaking::SteamMatchmaking;
use crate::steam::handlers::steam_networking::steam_networking::SteamNetworking;
use crate::steam::handlers::steam_screenshots::steam_screenshots::SteamScreenshots;
use crate::steam::handlers::steam_unified_messages::steam_unified_messages::SteamUnifiedMessages;
use crate::steam::handlers::steam_user::callbacks::{LoggedOffCallback, LoggedOnCallback};
use crate::steam::handlers::steam_user::steam_user::SteamUser;
use crate::steam::handlers::steam_user_stats::steam_user_stats::SteamUserStats;
use crate::steam::handlers::steam_workshop::steam_workshop::SteamWorkshop;
use crate::steam::steam_client::async_job_manager::AsyncJobManager;
use crate::steam::steam_client::callback_mgr::callback_mgr::{
    CallbackManager, SubscriptionGuard, SubscriptionId,
};
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::steam::steam_client::callbacks::{ConnectedCallback, DisconnectedCallback};
use crate::steam::steam_client::configuration::steam_configuration::SteamConfiguration;
use crate::types::job_id::{AsyncJob, JobID};

/// Seconds between the Unix epoch and the epoch of Steam's global ids
/// (2005-01-01T00:00:00Z).
const GLOBAL_ID_EPOCH_SECONDS: u64 = 1_104_537_600;

/// The most application callbacks retained in the callback queue. The
/// application drains the queue; once it is full, the oldest application
/// callback is dropped to make room for a new one, so a hostile CM server
/// cannot grow the queue without bound. A maximum-size multi-result job (16 384
/// results) can exceed this cap on its own, so its results still complete the
/// job even when they are not retained. Lifecycle callbacks are exempt and
/// never dropped, and a job waiting for a callback still gets it when the queue
/// is full. This bounds the number of retained callbacks, not their bytes; each
/// callback constructor bounds the data it copies from the peer.
const MAX_QUEUED_CALLBACKS: usize = 4096;

/// Whether `msg` is a lifecycle callback that must never be dropped from a full
/// queue. A flood of application callbacks must not hide connect, disconnect or
/// logon/logoff notifications.
fn is_lifecycle_callback(msg: &dyn CallbackMsg) -> bool {
    let type_id = msg.as_any().type_id();
    type_id == TypeId::of::<ConnectedCallback>()
        || type_id == TypeId::of::<DisconnectedCallback>()
        || type_id == TypeId::of::<LoggedOnCallback>()
        || type_id == TypeId::of::<LoggedOffCallback>()
}

/// The bounded callback queue, tracking how many application callbacks it holds
/// separately from the exempt lifecycle callbacks.
struct CallbackQueue {
    entries: VecDeque<Box<dyn CallbackMsg>>,
    data_count: usize,
}

impl CallbackQueue {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            data_count: 0,
        }
    }

    fn push_back(&mut self, msg: Box<dyn CallbackMsg>) {
        if !is_lifecycle_callback(&*msg) {
            self.data_count += 1;
        }
        self.entries.push_back(msg);
    }

    fn pop_front(&mut self) -> Option<Box<dyn CallbackMsg>> {
        let msg = self.entries.pop_front()?;
        if !is_lifecycle_callback(&*msg) {
            self.data_count -= 1;
        }
        Some(msg)
    }

    /// Drops the oldest application callback, keeping lifecycle callbacks.
    fn evict_oldest_data(&mut self) -> bool {
        let Some(index) = self
            .entries
            .iter()
            .position(|queued| !is_lifecycle_callback(&**queued))
        else {
            return false;
        };

        self.entries.remove(index);
        self.data_count -= 1;
        true
    }
}

/// A registered client message handler.
struct HandlerEntry {
    type_id: Option<TypeId>,
    handler: Arc<dyn ClientMsgHandler>,
    any: Option<Arc<dyn Any + Send + Sync>>,
}

/// Forwards the [`CMClient`] events to the [`SteamClient`].
struct SteamClientDispatcher {
    client: Weak<SteamClient>,
}

#[async_trait]
impl ClientMsgDispatcher for SteamClientDispatcher {
    async fn on_client_msg_received(&self, _client: &CMClient, packet: &dyn IPacketMsg) -> bool {
        match self.client.upgrade() {
            Some(client) => client.on_client_msg_received(packet).await,
            None => false,
        }
    }

    async fn on_client_connected(&self, _client: &CMClient) {
        if let Some(client) = self.client.upgrade() {
            client.on_client_connected().await;
        }
    }

    async fn on_client_disconnected(&self, _client: &CMClient, user_initiated: bool) {
        if let Some(client) = self.client.upgrade() {
            client.on_client_disconnected(user_initiated).await;
        }
    }
}

/// A client that connects to the Steam network. Also keeps the message handlers
/// and the callback queue.
pub struct SteamClient {
    cm: Arc<CMClient>,
    weak: Weak<SteamClient>,
    handlers: RwLock<Vec<HandlerEntry>>,
    current_job_id: AtomicU32,
    process_start_time: u32,
    callback_queue: Mutex<CallbackQueue>,
    callback_notify: tokio::sync::Notify,
    job_manager: AsyncJobManager,
    callback_manager: CallbackManager,
    authentication: std::sync::OnceLock<SteamAuthentication>,
}

impl fmt::Debug for SteamClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteamClient")
            .field("id", &self.cm.id())
            .field("is_connected", &self.cm.is_connected())
            .field("handlers", &self.handlers.read().len())
            .finish()
    }
}

impl SteamClient {
    /// Creates a client with the default configuration.
    pub fn new() -> Arc<SteamClient> {
        Self::with_configuration(Arc::new(SteamConfiguration::create_default()))
    }

    /// Creates a client with the given configuration.
    pub fn with_config(config: SteamConfiguration) -> Arc<SteamClient> {
        Self::with_configuration(Arc::new(config))
    }

    /// Creates a client with the default configuration and the given identifier.
    pub fn with_identifier(identifier: impl Into<String>) -> Arc<SteamClient> {
        Self::with_configuration_and_identifier(
            Arc::new(SteamConfiguration::create_default()),
            identifier,
        )
    }

    /// Creates a client with the given shared configuration.
    pub fn with_configuration(configuration: Arc<SteamConfiguration>) -> Arc<SteamClient> {
        Self::with_configuration_and_identifier(configuration, random_identifier())
    }

    /// Creates a client with the given configuration and identifier. An empty
    /// identifier is replaced with a generated one.
    pub fn with_configuration_and_identifier(
        configuration: Arc<SteamConfiguration>,
        identifier: impl Into<String>,
    ) -> Arc<SteamClient> {
        let identifier = identifier.into();
        assert!(!identifier.is_empty(), "identifier must not be empty");

        // Start gathering machine info now so it's (hopefully) ready by the
        // time we log on.
        crate::util::hardware_utils::HardwareUtils::init(
            configuration.machine_info_provider().clone(),
        );

        let client = Arc::new_cyclic(|weak| {
            let dispatcher: Arc<dyn ClientMsgDispatcher> = Arc::new(SteamClientDispatcher {
                client: weak.clone(),
            });
            let cm = Arc::new(CMClient::new(
                configuration.clone(),
                &identifier,
                dispatcher,
            ));

            SteamClient {
                cm,
                weak: weak.clone(),
                handlers: RwLock::new(Vec::new()),
                current_job_id: AtomicU32::new(0),
                process_start_time: capture_process_start_time(),
                callback_queue: Mutex::new(CallbackQueue::new()),
                callback_notify: tokio::sync::Notify::new(),
                job_manager: AsyncJobManager::new(),
                callback_manager: CallbackManager::new(),
                authentication: std::sync::OnceLock::new(),
            }
        });

        add_default_handlers(&client);

        // The callback manager creates unified services on demand, the way the
        // C# one does, so it needs a way back to the handler.
        if let Some(unified) = client.get_handler::<SteamUnifiedMessages>() {
            client
                .callback_manager
                .set_unified_messages(Arc::downgrade(&unified));
        }

        client
    }

    /// The configuration for this client.
    pub fn configuration(&self) -> &SteamConfiguration {
        self.cm.configuration()
    }

    /// The configuration, shared with any other clients using it.
    pub(crate) fn configuration_arc(&self) -> &Arc<SteamConfiguration> {
        self.cm.configuration()
    }

    /// A unique identifier for this client.
    pub fn identifier(&self) -> &str {
        self.cm.id()
    }

    /// Same as [`SteamClient::identifier`].
    pub fn id(&self) -> &str {
        self.cm.id()
    }

    /// The list of CM servers.
    pub fn servers(&self) -> &Arc<SmartCMServerList> {
        self.cm.servers()
    }

    /// The local IP of the connection.
    pub fn local_ip(&self) -> Option<std::net::IpAddr> {
        self.cm.local_ip()
    }

    /// The endpoint we're connected to.
    pub fn current_end_point(&self) -> Option<crate::steam::discovery::server_record::EndPoint> {
        self.cm.current_end_point()
    }

    /// Our public IP address, known after a successful logon.
    pub fn public_ip(&self) -> Option<std::net::IpAddr> {
        self.cm.public_ip()
    }

    /// The country code of our public IP, according to Steam.
    pub fn ip_country_code(&self) -> Option<String> {
        self.cm.ip_country_code()
    }

    /// The country code of the account.
    pub fn user_country_code(&self) -> Option<String> {
        self.cm.user_country_code()
    }

    /// The universe of this client.
    pub fn universe(&self) -> crate::base::generated::steam_language::EUniverse {
        self.cm.universe()
    }

    /// Whether we're connected to a CM server.
    pub fn is_connected(&self) -> bool {
        self.cm.is_connected()
    }

    /// The session token assigned by the server.
    pub fn session_token(&self) -> u64 {
        self.cm.session_token()
    }

    /// The cell id Steam recommends for this client.
    pub fn cell_id(&self) -> Option<u32> {
        self.cm.cell_id()
    }

    /// The session id.
    pub fn session_id(&self) -> Option<i32> {
        self.cm.session_id()
    }

    /// The SteamID.
    pub fn steam_id(&self) -> Option<crate::types::steam_id::SteamID> {
        self.cm.steam_id()
    }

    /// The timeout for connecting to a CM server.
    pub fn connection_timeout(&self) -> Duration {
        self.cm.connection_timeout()
    }

    /// The debug network listener, if any.
    pub fn debug_network_listener(
        &self,
    ) -> Option<Arc<dyn crate::util::debug_network_listener::IDebugNetworkListener>> {
        self.cm.debug_network_listener()
    }

    /// Sets the debug network listener.
    pub fn set_debug_network_listener(
        &self,
        listener: Option<Arc<dyn crate::util::debug_network_listener::IDebugNetworkListener>>,
    ) {
        self.cm.set_debug_network_listener(listener);
    }

    /// Whether the server is about to close the connection on purpose (e.g. after a log off).
    pub fn expect_disconnection(&self) -> bool {
        self.cm.expect_disconnection()
    }

    /// Sets whether the server is about to close the connection on purpose.
    pub fn set_expect_disconnection(&self, expect: bool) {
        self.cm.set_expect_disconnection(expect);
    }

    /// The underlying CM client.
    pub fn cm_client(&self) -> &Arc<CMClient> {
        &self.cm
    }

    /// The job manager tracking this client's pending requests.
    pub fn job_manager(&self) -> &AsyncJobManager {
        &self.job_manager
    }

    /// The callback manager that routes callbacks to subscribers.
    pub fn callback_manager(&self) -> &CallbackManager {
        &self.callback_manager
    }

    /// The authentication handler.
    pub fn authentication(&self) -> &SteamAuthentication {
        self.authentication
            .get_or_init(|| SteamAuthentication::new(self.weak.clone()))
    }

    /// Adds a message handler that can be fetched with
    /// [`SteamClient::get_handler`] later.
    pub fn add_handler<T>(&self, handler: T) -> Result<(), SteamError>
    where
        T: ClientMsgHandler + 'static,
    {
        let type_id = TypeId::of::<T>();

        if self
            .handlers
            .read()
            .iter()
            .any(|entry| entry.type_id == Some(type_id))
        {
            return Err(SteamError::InvalidArgument(format!(
                "a handler of type \"{:?}\" is already registered",
                type_id
            )));
        }

        let handler: Arc<T> = Arc::new(handler);
        let as_handler: Arc<dyn ClientMsgHandler> = handler.clone();
        let as_any: Arc<dyn Any + Send + Sync> = handler;

        self.handlers.write().push(HandlerEntry {
            type_id: Some(type_id),
            handler: as_handler,
            any: Some(as_any),
        });

        Ok(())
    }

    /// Removes a handler.
    pub fn remove_handler(&self, handler: &Arc<dyn ClientMsgHandler>) -> bool {
        let mut handlers = self.handlers.write();
        let before = handlers.len();
        handlers.retain(|entry| !Arc::ptr_eq(&entry.handler, handler));
        handlers.len() != before
    }

    /// Removes the handler of type `T`.
    pub fn remove_handler_type<T>(&self) -> bool
    where
        T: ClientMsgHandler + 'static,
    {
        let type_id = TypeId::of::<T>();
        let mut handlers = self.handlers.write();
        let before = handlers.len();
        handlers.retain(|entry| entry.type_id != Some(type_id));
        handlers.len() != before
    }

    /// The handler of type `T`, if it's registered.
    pub fn get_handler<T>(&self) -> Option<Arc<T>>
    where
        T: ClientMsgHandler + 'static,
    {
        let type_id = TypeId::of::<T>();
        let handlers = self.handlers.read();
        let entry = handlers
            .iter()
            .find(|entry| entry.type_id == Some(type_id))?;
        entry.any.clone()?.downcast::<T>().ok()
    }

    /// The handler of type `T`, or an error if it isn't registered.
    pub fn get_required_handler<T>(&self) -> Result<Arc<T>, SteamError>
    where
        T: ClientMsgHandler + 'static,
    {
        self.get_handler::<T>().ok_or_else(|| {
            SteamError::NotFound(format!(
                "a handler of type \"{:?}\" is not registered",
                TypeId::of::<T>()
            ))
        })
    }

    /// Takes the next callback off the queue, if there is one.
    pub fn get_callback(&self) -> Option<Box<dyn CallbackMsg>> {
        self.callback_queue.lock().pop_front()
    }

    /// Waits for the next callback and takes it off the queue.
    pub async fn wait_for_callback(&self) -> Result<Box<dyn CallbackMsg>, SteamError> {
        loop {
            if let Some(callback) = self.get_callback() {
                return Ok(callback);
            }

            let notified = self.callback_notify.notified();

            if let Some(callback) = self.get_callback() {
                return Ok(callback);
            }

            notified.await;
        }
    }

    /// Waits for the next callback and takes it off the queue. `None` if the
    /// timeout runs out first.
    pub async fn wait_for_callback_timeout(
        &self,
        timeout: Duration,
    ) -> Option<Box<dyn CallbackMsg>> {
        tokio::time::timeout(timeout, self.wait_for_callback())
            .await
            .ok()
            .and_then(Result::ok)
    }

    /// Waits for the next callback and takes it off the queue.
    pub async fn wait_for_callback_async(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Box<dyn CallbackMsg>, SteamError> {
        tokio::select! {
            _ = cancellation.cancelled() => Err(SteamError::Cancelled),
            callback = self.wait_for_callback() => callback,
        }
    }

    /// Posts a callback to the queue, and hands it to the job waiting for it, if
    /// any. Mostly used by message handlers.
    pub fn post_callback(&self, msg: Box<dyn CallbackMsg>) {
        let job_id = msg.job_id();

        let mut queue = self.callback_queue.lock();

        // The queue is bounded so a hostile peer cannot retain memory in it
        // without bound. Lifecycle callbacks are always retained; a new
        // application callback evicts the oldest application callback.
        if !is_lifecycle_callback(&*msg)
            && queue.data_count >= MAX_QUEUED_CALLBACKS
            && !queue.evict_oldest_data()
        {
            drop(queue);

            // A job waiting for this callback still gets it.
            tracing::debug!(
                job_id = job_id.value(),
                "callback queue is full; delivering the callback to its job only"
            );
            let _ = self.job_manager.try_complete_job(job_id, &*msg);
            return;
        }

        queue.push_back(msg);
        self.callback_notify.notify_one();

        // C# queues the callback before completing the job, so a waiter that
        // wakes up can already see it.
        let callback = queue.entries.back().expect("the callback was just pushed");

        // A callback whose type does not match a pending job fails only
        // that job; it never tears down the session (a hostile CM must not
        // be able to cancel every in-flight request with one mis-typed
        // reply).
        let _ = self.job_manager.try_complete_job(job_id, &**callback);
    }

    /// Posts a callback of a known type.
    pub fn post_callback_typed<T>(&self, msg: T)
    where
        T: CallbackMsg + 'static,
    {
        self.post_callback(Box::new(msg));
    }

    /// Runs one queued callback. Returns `false` if the queue was empty.
    pub fn run_callbacks(&self) -> bool {
        match self.get_callback() {
            Some(callback) => {
                self.callback_manager.dispatch(callback);
                true
            }
            None => false,
        }
    }

    /// Waits for one callback and runs it.
    pub async fn run_wait_callbacks(&self) -> Result<(), SteamError> {
        let callback = self.wait_for_callback().await?;
        self.callback_manager.dispatch_async(callback).await;
        Ok(())
    }

    /// Waits for one callback and runs it. Returns `false` if the timeout runs
    /// out first.
    pub async fn run_wait_callbacks_timeout(&self, timeout: Duration) -> bool {
        match self.wait_for_callback_timeout(timeout).await {
            Some(callback) => {
                self.callback_manager.dispatch_async(callback).await;
                true
            }
            None => false,
        }
    }

    /// Runs all queued callbacks, waiting up to `timeout` for the first one.
    pub async fn run_wait_all_callbacks(&self, timeout: Duration) {
        if !self.run_wait_callbacks_timeout(timeout).await {
            return;
        }

        while let Some(callback) = self.get_callback() {
            self.callback_manager.dispatch_async(callback).await;
        }
    }

    /// Subscribes `callback_func` to callbacks of type `T`.
    pub fn subscribe<T>(&self, callback_func: Box<dyn Fn(&T) + Send + Sync>) -> SubscriptionId
    where
        T: CallbackMsg + 'static,
    {
        self.callback_manager.subscribe(callback_func)
    }

    /// Subscribes like [`subscribe`](Self::subscribe), but returns a guard that
    /// unsubscribes when it goes out of scope, like a C# `using`.
    pub fn subscribe_guarded<T>(
        &self,
        callback_func: Box<dyn Fn(&T) + Send + Sync>,
    ) -> SubscriptionGuard<'_>
    where
        T: CallbackMsg + 'static,
    {
        self.callback_manager.subscribe_guarded::<T>(callback_func)
    }

    /// Subscribes `callback_func` to callbacks of type `T` for one job.
    pub fn subscribe_job<T>(
        &self,
        job_id: JobID,
        callback_func: Box<dyn Fn(&T) + Send + Sync>,
    ) -> SubscriptionId
    where
        T: CallbackMsg + 'static,
    {
        self.callback_manager.subscribe_job(job_id, callback_func)
    }

    /// Removes a subscription.
    pub fn unsubscribe(&self, id: SubscriptionId) {
        self.callback_manager.unsubscribe(id);
    }

    /// The next job id for a job-based message. Thread-safe.
    pub fn get_next_job_id(&self) -> JobID {
        let sequence = self
            .current_job_id
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
            & 0xF_FFFF;
        let value = (u64::from(self.process_start_time) << 20) | u64::from(sequence);
        JobID::from_value(value)
    }

    /// Creates and registers a job for a request that's about to be sent. Fails
    /// right away if the client isn't connected.
    pub fn start_job<T>(&self, job_id: JobID) -> AsyncJob<T>
    where
        T: CallbackMsg + Clone + 'static,
    {
        let job = self.job_manager.start_job::<T>(job_id);

        if !self.is_connected() {
            self.job_manager.fail_job(job_id);
        }

        job
    }

    /// Connects to a CM server; if `cm_server` is `None`, the next one from the
    /// server list is used.
    ///
    /// Any disconnect is posted as a `DisconnectedCallback`, and it's up to you
    /// to call this again. Fails with [`SteamError::InvalidArgument`] while a
    /// connection is already established or still being established.
    pub fn connect(self: &Arc<Self>, cm_server: Option<ServerRecord>) -> Result<(), SteamError> {
        if self.cm.is_connected() {
            return Err(SteamError::InvalidArgument(
                "a connection is already in progress".to_string(),
            ));
        }

        let Some(reservation) = self.cm.reserve_connect() else {
            return Err(SteamError::InvalidArgument(
                "a connection is already in progress".to_string(),
            ));
        };

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            drop(reservation);
            return Err(SteamError::Connection(
                "connect needs a Tokio runtime".to_string(),
            ));
        };

        let client = Arc::clone(self);

        handle.spawn(async move {
            // `CMClient` announces every failed connect exactly once, so this
            // task only logs.
            if let Err(error) = client.cm.connect_reserved(reservation, cm_server).await {
                client.log_debug("SteamClient", &format!("Failed to connect: {error}"));
            }
        });

        Ok(())
    }

    /// Disconnects.
    pub async fn disconnect(&self) {
        self.cm.disconnect().await;
    }

    /// Sends a client message.
    pub fn send(&self, msg: &dyn IClientMsg) -> Result<(), SteamError> {
        self.cm.send(msg)
    }

    /// Writes a line to the debug log.
    pub fn log_debug(&self, category: &str, message: &str) {
        self.cm.log_debug(category, message);
    }

    /// Writes a line to the debug log, filling `{0}`, `{1}`, ... in `message`
    /// from `args`, like the C# `LogDebug(category, message, params object[])`.
    pub fn log_debug_args(&self, category: &str, message: &str, args: &[&str]) {
        self.cm.log_debug_args(category, message, args);
    }

    /// Feeds a packet into the client as if it came from the connection, so
    /// tests can drive the handlers without a live connection. Returns `true`
    /// if every handler accepted it.
    pub async fn receive_test_packet_msg(&self, packet: &dyn IPacketMsg) -> bool {
        self.on_client_msg_received(packet).await
    }

    /// Fails a pending job only when a `DestJobFailed` notice plausibly
    /// answers one of our requests.
    fn handle_dest_job_failed(&self, packet: &dyn IPacketMsg) {
        let job_id = packet.target_job_id();
        if job_id == JobID::INVALID || !self.job_manager.is_job_pending(job_id) {
            tracing::debug!(
                job_id = job_id.value(),
                "ignoring DestJobFailed for an unknown or invalid job"
            );
            return;
        }

        // Upstream SteamKit2 fails the target job regardless of `jobid_source`
        // (a CM-generated source id can legitimately differ from INVALID/0/the
        // target), so only log unusual sources and keep the pending-target gate.
        let source_job_id = packet.source_job_id();
        if source_job_id != JobID::INVALID
            && source_job_id != JobID::from_value(0)
            && source_job_id != job_id
        {
            tracing::debug!(
                job_id = job_id.value(),
                source_job_id = source_job_id.value(),
                "DestJobFailed has an unusual source job id; failing the target job anyway"
            );
        }

        self.job_manager.fail_job(job_id);
    }

    /// Handles a received client message, after the [`CMClient`] has had its
    /// turn.
    async fn on_client_msg_received(&self, packet: &dyn IPacketMsg) -> bool {
        // Some messages are handled here before the registered handlers see
        // them.
        match packet.msg_type() {
            EMsg::JobHeartbeat => self.job_manager.heartbeat_job(packet.target_job_id()),
            EMsg::DestJobFailed => self.handle_dest_job_failed(packet),
            _ => {}
        }

        let handlers: Vec<Arc<dyn ClientMsgHandler>> = self
            .handlers
            .read()
            .iter()
            .map(|entry| entry.handler.clone())
            .collect();

        for handler in handlers {
            if let Err(error) = handler.handle_msg(self, packet).await {
                self.log_debug(
                    "SteamClient",
                    &format!("Unhandled exception from handler: {}", error),
                );
                // Returning `false` makes `CMClient` drop only the session the
                // packet came from, so a stale dispatch loop can't tear down a
                // newer connection.
                return false;
            }
        }

        if self.cm.take_disconnect_request() {
            return false;
        }

        true
    }

    /// Called once the client is securely connected.
    async fn on_client_connected(&self) {
        self.job_manager.set_timeouts_enabled(true);
        self.post_callback_typed(ConnectedCallback::new());
    }

    /// Called when the connection is gone.
    async fn on_client_disconnected(&self, user_initiated: bool) {
        self.post_callback_typed(DisconnectedCallback::new(user_initiated));

        // We're disconnected, so cancel all pending jobs.
        self.job_manager.cancel_pending_jobs();
        self.job_manager.set_timeouts_enabled(false);

        self.clear_handler_caches();
    }

    fn clear_handler_caches(&self) {
        if let Some(handler) = self.get_handler::<SteamMatchmaking>() {
            handler.clear_lobby_cache();
        }
        if let Some(handler) = self.get_handler::<SteamGameServer>() {
            handler.clear_auth_state();
        }
        if let Some(handler) = self.get_handler::<SteamAuthTicket>() {
            handler.clear_game_connect_tokens();
        }
        if let Some(handler) = self.get_handler::<SteamFriends>() {
            handler.clear_local_user();
        }
    }
}

/// Adds the built-in handlers. SteamFriends has to come before SteamUser
/// because of `AccountInfoCallback`.
fn add_default_handlers(client: &Arc<SteamClient>) {
    let _ = client.add_handler(SteamFriends::new(client));
    let _ = client.add_handler(SteamUser::new(client));
    let _ = client.add_handler(SteamApps::new(client));
    let _ = client.add_handler(SteamGameCoordinator::new(client));
    let _ = client.add_handler(SteamGameServer::new(client));
    let _ = client.add_handler(SteamUserStats::new(client));
    let _ = client.add_handler(SteamMasterServer::new(client));
    let _ = client.add_handler(SteamCloud::new(client));
    let _ = client.add_handler(SteamWorkshop::new(client));
    let _ = client.add_handler(SteamUnifiedMessages::new(client));
    let _ = client.add_handler(SteamScreenshots::new(client));
    let _ = client.add_handler(SteamMatchmaking::new(client));
    let _ = client.add_handler(SteamNetworking::new(client));
    let _ = client.add_handler(SteamContent::new(client));
    let _ = client.add_handler(SteamAuthTicket::new(client));
}

fn random_identifier() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn capture_process_start_time() -> u32 {
    static PROCESS_START_TIME: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

    *PROCESS_START_TIME.get_or_init(|| {
        let seconds = process_start_unix_seconds().unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        });

        (seconds.saturating_sub(GLOBAL_ID_EPOCH_SECONDS) as u32) & 0x3FFF_FFFF
    })
}

#[cfg(windows)]
fn process_start_unix_seconds() -> Option<u64> {
    let script = format!(
        "([DateTimeOffset](Get-Process -Id {}).StartTime).ToUnixTimeSeconds()",
        std::process::id()
    );

    crate::util::win32_helpers::run_powershell(&script)
        .ok()?
        .parse()
        .ok()
}

#[cfg(not(windows))]
fn process_start_unix_seconds() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use std::any::Any;

    use steamkit_protos::steam::CMsgClientLoggedOff;

    use crate::base::client_msg::{ClientMsgProtobuf, SteamProtobufHeaderOnly};
    use crate::base::generated::steam_language::EResult;
    use crate::base::generated::steam_language_internal::{MsgHdr, SteamSerializable};
    use crate::base::packet_base::{PacketClientMsgProtobuf, PacketMsg};
    use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsgBase;

    use super::*;

    #[derive(Clone, Debug)]
    struct TestCallback {
        base: CallbackMsgBase,
        id: u64,
    }

    impl TestCallback {
        fn new(job_id: JobID) -> Self {
            Self {
                base: CallbackMsgBase::with_job_id(job_id),
                id: 0,
            }
        }

        fn numbered(job_id: JobID, id: u64) -> Self {
            Self {
                base: CallbackMsgBase::with_job_id(job_id),
                id,
            }
        }
    }

    impl CallbackMsg for TestCallback {
        fn job_id(&self) -> JobID {
            self.base.job_id()
        }

        fn set_job_id(&mut self, id: JobID) {
            self.base.set_job_id(id);
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[derive(Clone, Debug)]
    struct OtherCallback {
        base: CallbackMsgBase,
    }

    impl OtherCallback {
        fn new(job_id: JobID) -> Self {
            Self {
                base: CallbackMsgBase::with_job_id(job_id),
            }
        }
    }

    impl CallbackMsg for OtherCallback {
        fn job_id(&self) -> JobID {
            self.base.job_id()
        }

        fn set_job_id(&mut self, id: JobID) {
            self.base.set_job_id(id);
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn callback_queue_drops_oldest_past_the_cap_but_still_completes_jobs() {
        let client = SteamClient::new();
        let unknown = JobID::from_value(0xDEAD_BEEF);
        let overflow = 8u64;

        for id in 0..(MAX_QUEUED_CALLBACKS as u64 + overflow) {
            client.post_callback(Box::new(TestCallback::numbered(unknown, id)));
        }

        let job_id = JobID::from_value(0xCAFE);
        let job = client.job_manager().start_job::<TestCallback>(job_id);
        let task = job.to_task();

        client.post_callback(Box::new(TestCallback::new(job_id)));

        let completed = task
            .wait()
            .await
            .expect("a callback over the queue cap still completes its job");
        assert_eq!(job_id, completed.job_id());

        let mut ids = Vec::new();
        while let Some(callback) = client.get_callback() {
            let callback = callback
                .as_any()
                .downcast_ref::<TestCallback>()
                .expect("all queued callbacks are TestCallbacks");
            ids.push(callback.id);
        }

        assert_eq!(MAX_QUEUED_CALLBACKS, ids.len());
        assert_eq!(
            overflow + 1,
            ids[0],
            "the oldest callbacks were evicted, not the newest"
        );
        assert_eq!(
            Some(&0),
            ids.last(),
            "the just-posted job callback is queued"
        );
    }

    #[tokio::test]
    async fn lifecycle_callbacks_survive_a_full_callback_queue() {
        let client = SteamClient::new();
        let unknown = JobID::from_value(0xDEAD_BEEF);

        for id in 0..(MAX_QUEUED_CALLBACKS as u64) {
            client.post_callback(Box::new(TestCallback::numbered(unknown, id)));
        }

        client.on_client_connected().await;
        client.on_client_disconnected(true).await;
        client.post_callback(Box::new(LoggedOnCallback::from_result(EResult::OK)));

        let mut message = ClientMsgProtobuf::<CMsgClientLoggedOff>::new(EMsg::ClientLoggedOff);
        message.body_mut().eresult = Some(EResult::OK.value());
        let packet = PacketClientMsgProtobuf::new(EMsg::ClientLoggedOff, message.serialize())
            .expect("a serialized logged off message is a valid packet");
        assert!(client.receive_test_packet_msg(&packet).await);

        // A further application callback is accepted by evicting an older
        // application callback, never a lifecycle one.
        client.post_callback(Box::new(TestCallback::numbered(
            unknown,
            MAX_QUEUED_CALLBACKS as u64,
        )));

        let mut connected = 0usize;
        let mut disconnected = 0usize;
        let mut logged_on = 0usize;
        let mut logged_off = 0usize;
        let mut data = 0usize;

        while let Some(callback) = client.get_callback() {
            let type_id = callback.as_any().type_id();
            if type_id == TypeId::of::<ConnectedCallback>() {
                connected += 1;
            } else if type_id == TypeId::of::<DisconnectedCallback>() {
                disconnected += 1;
            } else if type_id == TypeId::of::<LoggedOnCallback>() {
                logged_on += 1;
            } else if type_id == TypeId::of::<LoggedOffCallback>() {
                logged_off += 1;
            } else {
                data += 1;
            }
        }

        assert_eq!(1, connected);
        assert_eq!(1, disconnected);
        assert_eq!(1, logged_on);
        assert_eq!(1, logged_off);
        assert_eq!(MAX_QUEUED_CALLBACKS, data);
    }

    #[tokio::test]
    async fn wrong_type_callback_fails_the_job_without_requesting_a_disconnect() {
        let client = SteamClient::new();
        let job_id = JobID::from_value(0x1111);
        let job = client.job_manager().start_job::<TestCallback>(job_id);
        let task = job.to_task();

        client.post_callback(Box::new(OtherCallback::new(job_id)));

        match task.wait().await {
            Err(SteamError::Malformed(_)) => {}
            other => panic!("the job must fail with Malformed, got: {other:?}"),
        }

        assert!(
            !client.cm_client().take_disconnect_request(),
            "a callback-type mismatch must not tear down the session"
        );
    }

    #[tokio::test]
    async fn callback_for_unknown_job_id_keeps_the_session_and_the_pending_job() {
        let client = SteamClient::new();
        let pending_id = JobID::from_value(0x2222);
        let job = client.job_manager().start_job::<TestCallback>(pending_id);
        let task = job.to_task();

        client.post_callback(Box::new(TestCallback::new(JobID::from_value(0x9999))));

        assert!(
            !client.cm_client().take_disconnect_request(),
            "an unknown job id must not tear down the session"
        );
        assert!(
            client.job_manager().is_job_pending(pending_id),
            "the unrelated pending job must survive"
        );

        client.post_callback(Box::new(TestCallback::new(pending_id)));
        let completed = task.wait().await.expect("the pending job still completes");
        assert_eq!(pending_id, completed.job_id());
    }

    fn dest_job_failed_packet(target: JobID, source: JobID) -> PacketMsg {
        let header = MsgHdr {
            msg: EMsg::DestJobFailed,
            target_job_id: target.value(),
            source_job_id: source.value(),
        };
        let mut data = Vec::new();
        header.write(&mut data);
        PacketMsg::new(EMsg::DestJobFailed, data).expect("a DestJobFailed header is a valid packet")
    }

    fn dest_job_failed_proto_packet(target: JobID) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<SteamProtobufHeaderOnly>::new(EMsg::DestJobFailed);
        message.proto_header_mut().jobid_target = Some(target.value());
        PacketClientMsgProtobuf::new(EMsg::DestJobFailed, message.serialize())
            .expect("a proto DestJobFailed header is a valid packet")
    }

    #[tokio::test]
    async fn dest_job_failed_requires_a_matching_pending_job_and_consistent_source() {
        let client = SteamClient::new();
        let unknown_target = JobID::from_value(0x9999);
        let pending_id = JobID::from_value(0x3333);
        let other_id = JobID::from_value(0x4444);
        let task = client
            .job_manager()
            .start_job::<TestCallback>(pending_id)
            .to_task();

        let unknown = dest_job_failed_packet(unknown_target, JobID::INVALID);
        assert!(client.receive_test_packet_msg(&unknown).await);
        assert!(
            client.job_manager().is_job_pending(pending_id),
            "an unknown target job id must not fail a pending job"
        );

        // The pending target is authoritative regardless of the source header;
        // a CM-generated or contradictory source still fails the job.
        let arbitrary = dest_job_failed_packet(pending_id, other_id);
        assert!(client.receive_test_packet_msg(&arbitrary).await);
        match task.wait().await {
            Err(SteamError::JobFailed) => {}
            other => panic!("the pending job must fail with JobFailed, got: {other:?}"),
        }
        assert!(!client.job_manager().is_job_pending(pending_id));

        let dead_source_id = JobID::from_value(0x5555);
        let dead_task = client
            .job_manager()
            .start_job::<OtherCallback>(dead_source_id)
            .to_task();
        let dead_source = dest_job_failed_packet(dead_source_id, JobID::from_value(0xDEAD));
        assert!(client.receive_test_packet_msg(&dead_source).await);
        match dead_task.wait().await {
            Err(SteamError::JobFailed) => {}
            other => panic!("the pending job must fail with JobFailed, got: {other:?}"),
        }

        // The proto path has an absent source id (parsed as 0) and must fail a
        // pending target the same way.
        let proto_id = JobID::from_value(0x6666);
        let proto_task = client
            .job_manager()
            .start_job::<OtherCallback>(proto_id)
            .to_task();
        let proto_packet = dest_job_failed_proto_packet(proto_id);
        assert!(proto_packet.is_proto());
        assert_eq!(JobID::from_value(0), proto_packet.source_job_id());
        assert!(client.receive_test_packet_msg(&proto_packet).await);
        match proto_task.wait().await {
            Err(SteamError::JobFailed) => {}
            other => panic!("the pending proto job must fail with JobFailed, got: {other:?}"),
        }
    }
}
