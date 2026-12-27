//! Generating auth session tickets and handling Steam's verification of them.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::Mutex;
use rand::Rng;
use steamkit_protos::steam::{
    CMsgAuthTicket, CMsgClientAuthList, CMsgClientAuthListAck, CMsgClientGameConnectTokens,
    CMsgClientTicketAuthComplete,
};
use tokio::sync::Notify;

use crate::base::client_msg::{ClientMsgProtobuf, IClientMsg};
use crate::base::generated::steam_language::{EMsg, EResult};
use crate::base::packet_base::IPacketMsg;
use crate::error::{SteamError, SteamResult};
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::handlers::steam_apps::steam_apps::SteamApps;
use crate::steam::steam_client::steam_client::SteamClient;

use super::callbacks::{TicketAcceptedCallback, TicketAuthCompleteCallback};
use super::ticket_info::TicketInfo;

/// Size of a Web API ticket: 2560 bytes, per
/// <https://partner.steamgames.com/doc/api/ISteamUser#GetTicketForWebApiResponse_t>.
const WEB_API_TICKET_SIZE: usize = 2560;

/// How long to wait for Steam to acknowledge a ticket.
const TICKET_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// The most game connect tokens kept, whatever the server asks for. Real
/// tokens are 52 bytes.
const MAX_GAME_CONNECT_TOKENS: u32 = 64;
const MAX_GAME_CONNECT_TOKEN_LEN: usize = 1024;

/// Most issued tickets whose authentication completion is still awaited.
const MAX_PENDING_TICKET_AUTHS: usize = 1024;

/// The sequence number put into every generated ticket. Shared by all handler
/// instances.
static SEQUENCE: AtomicU32 = AtomicU32::new(0);

/// The type of an auth session ticket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum TicketType {
    /// A regular auth session ticket.
    AuthSession = 2,

    /// A Web API auth session ticket.
    WebApiTicket = 5,
}

impl TicketType {
    /// The numeric value of this ticket type.
    pub const fn value(self) -> u32 {
        self as u32
    }
}

/// Generates auth session tickets and handles Steam's verification of them.
pub struct SteamAuthTicket {
    client: Weak<SteamClient>,
    game_connect_tokens: Mutex<VecDeque<Vec<u8>>>,
    tickets_by_game: Mutex<HashMap<u32, Vec<CMsgAuthTicket>>>,
    ticket_acks: DashMap<u32, Arc<Notify>>,
    /// CRCs of tickets issued by this handler whose `ClientTicketAuthComplete`
    /// has not been seen yet. `ticket_acks` only lives while the auth list is
    /// being acknowledged; completions can arrive much later.
    pending_ticket_auths: Mutex<VecDeque<u32>>,
}

impl std::fmt::Debug for SteamAuthTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteamAuthTicket")
            .field(
                "game_connect_tokens",
                &self.game_connect_tokens.lock().len(),
            )
            .field("ticket_acks", &self.ticket_acks.len())
            .field(
                "pending_ticket_auths",
                &self.pending_ticket_auths.lock().len(),
            )
            .finish()
    }
}

impl SteamAuthTicket {
    /// Creates the handler and stores a weak back-reference to the client.
    pub fn new(client: &Arc<SteamClient>) -> Self {
        Self {
            client: Arc::downgrade(client),
            game_connect_tokens: Mutex::new(VecDeque::new()),
            tickets_by_game: Mutex::new(HashMap::new()),
            ticket_acks: DashMap::new(),
            pending_ticket_auths: Mutex::new(VecDeque::new()),
        }
    }

    /// Upgrades the weak client reference.
    fn client(&self) -> SteamResult<Arc<SteamClient>> {
        self.client
            .upgrade()
            .ok_or_else(|| SteamError::Connection("SteamClient has been dropped".to_string()))
    }

    /// Generates an auth session ticket for `appid` and waits for Steam to
    /// accept it.
    pub async fn get_auth_session_ticket(&self, appid: u32) -> SteamResult<TicketInfo> {
        self.get_auth_session_ticket_internal(appid, TicketType::AuthSession, None)
            .await
    }

    /// Generates a Web API auth session ticket for `appid` and waits for Steam
    /// to accept it. `identity` is a string identifying the remote service
    /// that will check the ticket.
    pub async fn get_auth_ticket_for_web_api(
        &self,
        appid: u32,
        identity: &str,
    ) -> SteamResult<TicketInfo> {
        self.get_auth_session_ticket_internal(appid, TicketType::WebApiTicket, Some(identity))
            .await
    }

    /// The shared implementation of [`SteamAuthTicket::get_auth_session_ticket`]
    /// and [`SteamAuthTicket::get_auth_ticket_for_web_api`].
    pub(crate) async fn get_auth_session_ticket_internal(
        &self,
        appid: u32,
        ticket_type: TicketType,
        identity: Option<&str>,
    ) -> SteamResult<TicketInfo> {
        let client = self.client()?;

        if client.cell_id().is_none() {
            return Err(SteamError::Connection("User not logged in.".to_string()));
        }

        let apps = client.get_required_handler::<SteamApps>()?;
        let app_ticket = apps.get_app_ownership_ticket(appid).await?;

        if app_ticket.result() != EResult::OK {
            return Err(SteamError::Other(format!(
                "Failed to obtain app ownership ticket. Result: {:?}. \
                 The user may not own the game or there was an error.",
                app_ticket.result()
            )));
        }

        let game_connect_token = {
            let mut tokens = self.game_connect_tokens.lock();
            tokens.pop_front()
        };

        let Some(game_connect_token) = game_connect_token else {
            return Err(SteamError::Other(
                "There's no available game connect tokens left.".to_string(),
            ));
        };

        let auth_ticket = build_auth_ticket(&game_connect_token, ticket_type);

        // Same as the Steam client: prefix the identity with "str:" and
        // null-terminate it.
        let server_secret = identity
            .filter(|identity| !identity.is_empty())
            .map(|identity| {
                let mut secret = format!("str:{identity}").into_bytes();
                secret.push(0);
                secret
            });

        let crc =
            self.register_and_send_ticket(&client, appid, &auth_ticket, server_secret.as_deref())?;

        // Wait for Steam to ack this ticket (matched by CRC). Steam no longer
        // reliably re-acks repeated auth lists, so a missing ack isn't a
        // failure: the ticket is submitted and gets validated server-side
        // through BeginAuthSession.
        if !self.wait_for_ticket_ack(crc).await {
            tracing::warn!(
                "Ticket CRC {} for app {} was not acknowledged by Steam within {}s; \
                 returning it anyway as it validates server-side (see issue #1567).",
                crc,
                appid,
                TICKET_ACK_TIMEOUT.as_secs()
            );
        }

        let token = combine_tickets(
            &auth_ticket,
            app_ticket.ticket(),
            ticket_type == TicketType::WebApiTicket,
        );

        Ok(TicketInfo::new(&client, appid, crc, token))
    }

    /// Registers the ticket for `appid`, sends the auth list to Steam and
    /// returns the ticket's CRC32.
    fn register_and_send_ticket(
        &self,
        client: &Arc<SteamClient>,
        appid: u32,
        auth_token: &[u8],
        server_secret: Option<&[u8]>,
    ) -> SteamResult<u32> {
        let crc = self.record_issued_ticket(appid, auth_token, server_secret);

        // Register the ack waiter before sending so we can't miss the ack.
        self.ticket_acks.insert(crc, Arc::new(Notify::new()));

        if let Err(error) = self.send_tickets(client) {
            self.ticket_acks.remove(&crc);
            self.forget_pending_ticket_auth(crc);
            return Err(error);
        }

        Ok(crc)
    }

    /// Records a ticket in its app's auth list and as pending authentication,
    /// returning the ticket's CRC32.
    fn record_issued_ticket(
        &self,
        appid: u32,
        auth_token: &[u8],
        server_secret: Option<&[u8]>,
    ) -> u32 {
        let crc = crc32fast::hash(auth_token);

        {
            let mut tickets = self.tickets_by_game.lock();

            // Add the ticket to the list of the specified game.
            tickets.entry(appid).or_default().push(CMsgAuthTicket {
                gameid: Some(u64::from(appid)),
                ticket: Some(auth_token.to_vec()),
                ticket_crc: Some(crc),
                server_secret: server_secret.map(|secret| secret.to_vec()),
                ..Default::default()
            });
        }

        self.register_pending_ticket_auth(crc);

        crc
    }

    /// Records an issued ticket's CRC until its authentication completes.
    fn register_pending_ticket_auth(&self, ticket_crc: u32) {
        let mut pending = self.pending_ticket_auths.lock();
        if let Some(index) = pending.iter().position(|&crc| crc == ticket_crc) {
            pending.remove(index);
        }
        pending.push_back(ticket_crc);
        while pending.len() > MAX_PENDING_TICKET_AUTHS {
            pending.pop_front();
        }
    }

    /// Consumes a pending ticket CRC. Returns `true` only when the ticket was
    /// issued by this handler and its completion has not been seen yet.
    fn consume_pending_ticket_auth(&self, ticket_crc: u32) -> bool {
        let mut pending = self.pending_ticket_auths.lock();
        let Some(index) = pending.iter().position(|&crc| crc == ticket_crc) else {
            return false;
        };
        pending.remove(index);
        true
    }

    /// Drops a pending ticket CRC, e.g. when its ticket is cancelled.
    fn forget_pending_ticket_auth(&self, ticket_crc: u32) {
        self.pending_ticket_auths
            .lock()
            .retain(|&crc| crc != ticket_crc);
    }

    /// Removes the ticket from its app's auth list, so Steam stops honoring it.
    pub(crate) fn cancel_auth_ticket(&self, ticket: &TicketInfo) {
        let crc = ticket.ticket_crc();
        {
            let mut tickets = self.tickets_by_game.lock();
            if let Some(tickets) = tickets.get_mut(&ticket.app_id()) {
                tickets.retain(|entry| entry.ticket_crc != Some(crc));
            }
        }
        self.forget_pending_ticket_auth(crc);

        if let Ok(client) = self.client() {
            if let Err(error) = self.send_tickets(&client) {
                tracing::warn!("failed to send the auth list after cancelling a ticket: {error}");
            }
        }
    }

    /// Sends the current auth list to Steam.
    fn send_tickets(&self, client: &Arc<SteamClient>) -> SteamResult<()> {
        let mut auth = ClientMsgProtobuf::<CMsgClientAuthList>::new(EMsg::ClientAuthList);

        {
            let tokens = self.game_connect_tokens.lock();
            auth.body.tokens_left = Some(tokens.len() as u32);
        }

        {
            let tickets = self.tickets_by_game.lock();

            // Flatten the map into a ticket list.
            auth.body.app_ids = tickets.keys().copied().collect();
            auth.body.tickets = tickets.values().flatten().cloned().collect();
        }

        let job_id = client.get_next_job_id();
        auth.set_source_job_id(job_id);

        client.send(&auth)?;

        Ok(())
    }

    /// Waits for Steam to ack the ticket with the given CRC. Returns `false` if
    /// it didn't arrive in time.
    async fn wait_for_ticket_ack(&self, crc: u32) -> bool {
        let Some(notifier) = self
            .ticket_acks
            .get(&crc)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return false;
        };

        let acknowledged = tokio::time::timeout(TICKET_ACK_TIMEOUT, notifier.notified()).await;

        self.ticket_acks.remove(&crc);

        acknowledged.is_ok()
    }

    /// Handles a `ClientAuthListAck` message.
    fn handle_ticket_acknowledged(
        &self,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<TicketAcceptedCallback> {
        let auth_ack = ClientMsgProtobuf::<CMsgClientAuthListAck>::from_packet(packet_msg)?;

        // Match acks by ticket CRC, not job id: since Steam's 2025-08 change it
        // no longer echoes the job id on repeated auth lists (SteamKit issue
        // #1567).
        for crc in &auth_ack.body.ticket_crc {
            if let Some(entry) = self.ticket_acks.get(crc) {
                entry.value().notify_one();
            }
        }

        Ok(TicketAcceptedCallback::new(
            auth_ack.target_job_id(),
            &auth_ack.body,
        ))
    }

    /// Handles a `ClientGameConnectTokens` message.
    fn handle_game_connect_tokens(&self, packet_msg: &dyn IPacketMsg) -> SteamResult<()> {
        let body = ClientMsgProtobuf::<CMsgClientGameConnectTokens>::from_packet(packet_msg)?;

        let max_tokens_to_keep = body.body.max_tokens_to_keep.unwrap_or_default();

        let mut tokens = self.game_connect_tokens.lock();
        keep_game_connect_tokens(&mut tokens, &body.body.tokens, max_tokens_to_keep);

        Ok(())
    }

    /// Drops every retained game connect token and pending ticket-auth
    /// expectation. Called when the connection goes away so tokens from one
    /// server are not reused with another and completions are not trusted
    /// across sessions.
    pub(crate) fn clear_game_connect_tokens(&self) {
        self.game_connect_tokens.lock().clear();
        self.pending_ticket_auths.lock().clear();
    }
}

/// Appends the peer-supplied tokens, dropping oversized ones and keeping at
/// most the smaller of the server's limit and [`MAX_GAME_CONNECT_TOKENS`].
/// Trimming happens as tokens are added, so the deque stays bounded even for a
/// message carrying thousands of tokens.
fn keep_game_connect_tokens(
    tokens: &mut VecDeque<Vec<u8>>,
    new_tokens: &[Vec<u8>],
    max_tokens_to_keep: u32,
) {
    let max_tokens_to_keep = max_tokens_to_keep.min(MAX_GAME_CONNECT_TOKENS) as usize;

    for token in new_tokens {
        if token.len() > MAX_GAME_CONNECT_TOKEN_LEN {
            continue;
        }

        tokens.push_back(token.clone());

        if tokens.len() > max_tokens_to_keep {
            tokens.pop_front();
        }
    }
}

/// Builds the auth ticket for the given game connect token.
fn build_auth_ticket(game_connect_token: &[u8], ticket_type: TicketType) -> Vec<u8> {
    const SESSION_SIZE: u32 = 4 // unknown, always 1
        + 4 // TicketType, 2 or 5
        + 4 // public IP v4, optional
        + 4 // private IP v4, optional
        + 4 // timestamp & uint.MaxValue
        + 4; // sequence

    let mut ticket = Vec::with_capacity(game_connect_token.len() + 4 + SESSION_SIZE as usize);

    ticket.extend_from_slice(&(game_connect_token.len() as u32).to_le_bytes());
    ticket.extend_from_slice(game_connect_token);

    ticket.extend_from_slice(&SESSION_SIZE.to_le_bytes());
    ticket.extend_from_slice(&1u32.to_le_bytes());
    ticket.extend_from_slice(&ticket_type.value().to_le_bytes());
    ticket.extend_from_slice(&random_bytes(8));
    ticket.extend_from_slice(&timestamp().to_le_bytes());
    ticket.extend_from_slice(
        &SEQUENCE
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
            .to_le_bytes(),
    );

    ticket
}

/// Combines the auth ticket and the app ownership ticket into one token.
fn combine_tickets(auth_ticket: &[u8], app_ticket: &[u8], pad_to_web_api_size: bool) -> Vec<u8> {
    let len = app_ticket.len();

    let raw_size = auth_ticket.len() + 4 + app_ticket.len();
    let target = if pad_to_web_api_size {
        raw_size.max(WEB_API_TICKET_SIZE)
    } else {
        raw_size
    };

    let mut token = vec![0u8; target];

    token[..auth_ticket.len()].copy_from_slice(auth_ticket);
    token[auth_ticket.len()..auth_ticket.len() + 4].copy_from_slice(&(len as u32).to_le_bytes());
    token[auth_ticket.len() + 4..raw_size].copy_from_slice(app_ticket);

    // A Web API ticket is always 2560 bytes; whatever follows the tickets is
    // just leftover memory.
    if pad_to_web_api_size && raw_size < target {
        let trash = random_bytes(target - raw_size);
        token[raw_size..target].copy_from_slice(&trash);
    }

    token
}

/// `len` random bytes.
fn random_bytes(len: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; len];
    rand::rng().fill_bytes(&mut buffer);
    buffer
}

/// A monotonic tick counter. Only used as a nonce inside the ticket.
fn timestamp() -> u32 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

    let start = START.get_or_init(Instant::now);
    start.elapsed().as_nanos() as u32
}

#[async_trait]
impl ClientMsgHandler for SteamAuthTicket {
    async fn handle_msg(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        match packet_msg.msg_type() {
            EMsg::ClientAuthListAck => {
                let callback = self.handle_ticket_acknowledged(packet_msg)?;
                client.post_callback(Box::new(callback));
            }
            EMsg::ClientTicketAuthComplete => {
                let complete =
                    ClientMsgProtobuf::<CMsgClientTicketAuthComplete>::from_packet(packet_msg)?;
                // Only completions for tickets this handler issued are
                // delivered; the peer's job id is used only once the message
                // is correlated with such a ticket.
                match complete.body.ticket_crc {
                    Some(ticket_crc) if self.consume_pending_ticket_auth(ticket_crc) => {
                        let callback = TicketAuthCompleteCallback::new(
                            complete.target_job_id(),
                            &complete.body,
                        );
                        client.post_callback(Box::new(callback));
                    }
                    _ => {
                        tracing::debug!("dropping uncorrelated ClientTicketAuthComplete");
                    }
                }
            }
            EMsg::ClientGameConnectTokens => {
                self.handle_game_connect_tokens(packet_msg)?;
            }
            EMsg::ClientLogOff => {
                // Drop all game connect tokens and pending ticket state on log off.
                self.game_connect_tokens.lock().clear();
                self.pending_ticket_auths.lock().clear();
            }
            // Not a message we handle.
            _ => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use steamkit_protos::steam::CMsgClientLogOff;

    use crate::base::generated::steam_language::EAuthSessionResponse;
    use crate::base::packet_base::PacketClientMsgProtobuf;
    use crate::steam::handlers::steam_game_server::steam_game_server::SteamGameServer;
    use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
    use crate::types::game_id::GameID;
    use crate::types::job_id::JobID;
    use crate::types::steam_id::SteamID;

    use super::*;

    fn client_and_handler() -> (Arc<SteamClient>, Arc<SteamAuthTicket>) {
        let client = SteamClient::new();
        // Isolate the handler under test from SteamGameServer's own
        // ticket-auth handling.
        assert!(client.remove_handler_type::<SteamGameServer>());
        let handler = client
            .get_handler::<SteamAuthTicket>()
            .expect("SteamAuthTicket is registered by default");
        (client, handler)
    }

    fn ticket_auth_complete_packet(
        ticket_crc: Option<u32>,
        target_job_id: JobID,
    ) -> PacketClientMsgProtobuf {
        let mut message =
            ClientMsgProtobuf::<CMsgClientTicketAuthComplete>::new(EMsg::ClientTicketAuthComplete);
        message.set_target_job_id(target_job_id);
        message.body_mut().steam_id = Some(76561198000000010);
        message.body_mut().game_id = Some(480);
        message.body_mut().estate = Some(3);
        message.body_mut().eauth_session_response = Some(EAuthSessionResponse::OK.value() as u32);
        message.body_mut().ticket_crc = ticket_crc;
        message.body_mut().ticket_sequence = Some(77);
        message.body_mut().owner_steam_id = Some(76561198000000020);
        PacketClientMsgProtobuf::new(EMsg::ClientTicketAuthComplete, message.serialize())
            .expect("a serialized ticket auth complete message is a valid packet")
    }

    fn logged_off_packet() -> PacketClientMsgProtobuf {
        let message = ClientMsgProtobuf::<CMsgClientLogOff>::new(EMsg::ClientLogOff);
        PacketClientMsgProtobuf::new(EMsg::ClientLogOff, message.serialize())
            .expect("a serialized log off message is a valid packet")
    }

    #[test]
    fn server_limit_is_clamped_to_the_cap() {
        let mut tokens = VecDeque::new();
        let new_tokens = vec![vec![1u8; 52]; 1000];

        keep_game_connect_tokens(&mut tokens, &new_tokens, u32::MAX);

        assert_eq!(tokens.len(), MAX_GAME_CONNECT_TOKENS as usize);
        assert!(tokens.iter().all(|token| token.len() == 52));
    }

    #[test]
    fn a_smaller_server_limit_is_respected() {
        let mut tokens = VecDeque::new();

        keep_game_connect_tokens(&mut tokens, &vec![vec![1u8]; 20], 10);

        assert_eq!(tokens.len(), 10);
    }

    #[test]
    fn oversized_tokens_are_dropped() {
        let mut tokens = VecDeque::new();

        keep_game_connect_tokens(
            &mut tokens,
            &[vec![0u8; MAX_GAME_CONNECT_TOKEN_LEN + 1]],
            10,
        );
        assert!(tokens.is_empty());

        keep_game_connect_tokens(&mut tokens, &[vec![0u8; MAX_GAME_CONNECT_TOKEN_LEN]], 10);
        assert_eq!(tokens.len(), 1);
    }

    #[test]
    fn the_oldest_tokens_are_dropped_first() {
        let mut tokens = VecDeque::new();

        keep_game_connect_tokens(&mut tokens, &[vec![1u8], vec![2u8], vec![3u8]], 2);

        assert_eq!(tokens, VecDeque::from(vec![vec![2u8], vec![3u8]]));
    }

    #[test]
    fn clear_game_connect_tokens_empties_the_deque() {
        let client = SteamClient::new();
        let handler = client
            .get_handler::<SteamAuthTicket>()
            .expect("SteamAuthTicket is registered by default");

        handler.game_connect_tokens.lock().push_back(vec![1, 2, 3]);
        handler.register_pending_ticket_auth(42);
        handler.clear_game_connect_tokens();

        assert!(handler.game_connect_tokens.lock().is_empty());
        assert!(handler.pending_ticket_auths.lock().is_empty());
    }

    #[test]
    fn pending_ticket_auths_are_bounded_and_deduplicated() {
        let client = SteamClient::new();
        let handler = client
            .get_handler::<SteamAuthTicket>()
            .expect("SteamAuthTicket is registered by default");

        for crc in 0..(MAX_PENDING_TICKET_AUTHS as u32 + 10) {
            handler.register_pending_ticket_auth(crc);
        }
        assert_eq!(
            MAX_PENDING_TICKET_AUTHS,
            handler.pending_ticket_auths.lock().len()
        );
        assert!(!handler.consume_pending_ticket_auth(0));
        assert!(handler.consume_pending_ticket_auth(MAX_PENDING_TICKET_AUTHS as u32 + 9));

        handler.pending_ticket_auths.lock().clear();
        handler.register_pending_ticket_auth(7);
        handler.register_pending_ticket_auth(7);
        assert_eq!(1, handler.pending_ticket_auths.lock().len());
        assert!(handler.consume_pending_ticket_auth(7));
        assert!(!handler.consume_pending_ticket_auth(7));
    }

    #[tokio::test]
    async fn unsolicited_ticket_auth_complete_is_ignored() {
        let (client, _handler) = client_and_handler();
        let job_id = JobID::from_value(0x5151);
        let _job = client
            .job_manager()
            .start_job::<TicketAuthCompleteCallback>(job_id);

        let packet = ticket_auth_complete_packet(Some(0xDEAD_BEEF), job_id);
        assert!(client.receive_test_packet_msg(&packet).await);

        assert!(
            client.get_callback().is_none(),
            "a completion for a ticket the handler never issued must be dropped"
        );
        assert!(
            client.job_manager().is_job_pending(job_id),
            "an unsolicited completion must not complete a pending job"
        );
    }

    #[tokio::test]
    async fn issued_ticket_completion_posts_correlated_callback_and_consumes_it() {
        let (client, handler) = client_and_handler();
        let crc = handler.record_issued_ticket(480, b"auth-ticket", None);
        let job_id = JobID::from_value(0x6161);
        let _job = client
            .job_manager()
            .start_job::<TicketAuthCompleteCallback>(job_id);

        let packet = ticket_auth_complete_packet(Some(crc), job_id);
        assert!(client.receive_test_packet_msg(&packet).await);

        let callback = client
            .get_callback()
            .expect("a completion for an issued ticket posts TicketAuthCompleteCallback");
        let callback = callback
            .as_any()
            .downcast_ref::<TicketAuthCompleteCallback>()
            .expect("the callback is a TicketAuthCompleteCallback");
        assert_eq!(crc, callback.ticket_crc());
        assert_eq!(77, callback.ticket_sequence());
        assert_eq!(EAuthSessionResponse::OK, callback.auth_session_response());
        assert_eq!(3, callback.state());
        assert_eq!(GameID::from_value(480), callback.game_id());
        assert_eq!(SteamID::from_id(76561198000000010), callback.steam_id());
        assert_eq!(
            SteamID::from_id(76561198000000020),
            callback.owner_steam_id()
        );
        assert_eq!(job_id, callback.job_id());
        assert!(!client.job_manager().is_job_pending(job_id));

        // Replaying the same completion must not post a second callback.
        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn ticket_auth_complete_requires_the_issued_crc() {
        let (client, handler) = client_and_handler();
        let crc = handler.record_issued_ticket(480, b"auth-ticket", None);

        let wrong_crc = ticket_auth_complete_packet(Some(crc.wrapping_add(1)), JobID::INVALID);
        assert!(client.receive_test_packet_msg(&wrong_crc).await);
        assert!(client.get_callback().is_none());

        let missing_crc = ticket_auth_complete_packet(None, JobID::INVALID);
        assert!(client.receive_test_packet_msg(&missing_crc).await);
        assert!(client.get_callback().is_none());

        let correct = ticket_auth_complete_packet(Some(crc), JobID::INVALID);
        assert!(client.receive_test_packet_msg(&correct).await);
        assert!(client.get_callback().is_some());
    }

    #[tokio::test]
    async fn cancelled_ticket_completion_is_ignored() {
        let (client, handler) = client_and_handler();
        let crc = handler.record_issued_ticket(480, b"auth-ticket", None);
        let info = TicketInfo::new(&client, 480, crc, b"combined-token".to_vec());
        drop(info);

        let removed = handler
            .tickets_by_game
            .lock()
            .get(&480)
            .is_none_or(|tickets| tickets.iter().all(|entry| entry.ticket_crc != Some(crc)));
        assert!(
            removed,
            "dropping TicketInfo removes its ticket from the auth list"
        );

        let packet = ticket_auth_complete_packet(Some(crc), JobID::INVALID);
        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn logoff_clears_pending_ticket_auths() {
        let (client, handler) = client_and_handler();
        let crc = handler.record_issued_ticket(480, b"auth-ticket", None);

        assert!(client.receive_test_packet_msg(&logged_off_packet()).await);
        assert!(handler.pending_ticket_auths.lock().is_empty());

        let packet = ticket_auth_complete_packet(Some(crc), JobID::INVALID);
        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(client.get_callback().is_none());
    }
}
