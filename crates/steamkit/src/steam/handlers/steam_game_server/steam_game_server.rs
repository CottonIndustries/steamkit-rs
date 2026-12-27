//! Logging on as a game server and reporting its status.

use std::collections::VecDeque;
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use parking_lot::Mutex;
use steamkit_protos::steam::{
    CMsgClientLogOff, CMsgClientLogon, CMsgClientLogonResponse, CMsgClientTicketAuthComplete,
    CMsgGsServerType,
};

use crate::base::client_msg::{ClientMsgProtobuf, IClientMsg};
use crate::base::generated::steam_language::internal::MsgClientLogon;
use crate::base::generated::steam_language::{EAccountType, EMsg, EResult, EServerFlags};
use crate::base::packet_base::IPacketMsg;
use crate::error::{SteamError, SteamResult};
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::handlers::steam_user::callbacks::LoggedOnCallback;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::steam::steam_client::steam_client::SteamClient;
use crate::types::steam_id::SteamID;
use crate::util::net_helpers::NetHelpers;

use super::callbacks::{StatusReplyCallback, TicketAuthCallback};

/// Most ticket-authentication expectations a game server retains.
const MAX_PENDING_TICKET_AUTHS: usize = 1024;

/// Game-server logon and ticket correlation state.
#[derive(Default)]
struct GameServerAuthState {
    logon_pending: bool,
    logged_on: bool,
    pending_tickets: VecDeque<(u32, u64)>,
}

/// What's needed to log on as a game server.
#[derive(Clone, Debug, Default)]
pub struct LogOnDetails {
    /// The game server's login token.
    pub token: Option<String>,
    /// The app id this game server will serve.
    pub app_id: u32,
}

/// The current status of the game server.
#[derive(Clone, Debug)]
pub struct StatusDetails {
    /// The app id this game server is serving.
    pub app_id: u32,
    /// The server's basic state, as an `EServerFlags` bit mask.
    pub server_flags: u32,
    /// The directory the game data is in.
    pub game_directory: Option<String>,
    /// The IP address the game server listens on.
    pub address: Option<IpAddr>,
    /// The port the game server listens on.
    pub port: u32,
    /// The port the game server responds to queries on.
    pub query_port: u32,
    /// The current version of the game server.
    pub version: Option<String>,
}

impl Default for StatusDetails {
    fn default() -> Self {
        Self {
            app_id: 0,
            server_flags: EServerFlags::None.value() as u32,
            game_directory: None,
            address: None,
            port: 0,
            query_port: 0,
            version: None,
        }
    }
}

/// Interacts with the Steam network as a game server.
pub struct SteamGameServer {
    client: Weak<SteamClient>,
    auth: Mutex<GameServerAuthState>,
}

impl fmt::Debug for SteamGameServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteamGameServer").finish_non_exhaustive()
    }
}

impl SteamGameServer {
    /// Creates the handler and stores a weak back-reference to the client.
    pub fn new(client: &Arc<SteamClient>) -> Self {
        Self {
            client: Arc::downgrade(client),
            auth: Mutex::new(GameServerAuthState::default()),
        }
    }

    /// Upgrades the weak client reference.
    fn client(&self) -> SteamResult<Arc<SteamClient>> {
        self.client
            .upgrade()
            .ok_or_else(|| SteamError::Connection("SteamClient has been dropped".to_string()))
    }

    /// Registers a ticket the game server is expecting Steam to authenticate,
    /// keyed by the ticket's CRC32 and the SteamID it was presented for.
    pub fn register_ticket_auth(&self, ticket_crc: u32, steam_id: SteamID) {
        let mut auth = self.auth.lock();
        let key = (ticket_crc, steam_id.value());
        if let Some(index) = auth
            .pending_tickets
            .iter()
            .position(|&registered| registered == key)
        {
            auth.pending_tickets.remove(index);
        }
        auth.pending_tickets.push_back(key);
        while auth.pending_tickets.len() > MAX_PENDING_TICKET_AUTHS {
            auth.pending_tickets.pop_front();
        }
    }

    pub(crate) fn clear_auth_state(&self) {
        *self.auth.lock() = GameServerAuthState::default();
    }

    fn send_logon(&self, client: &SteamClient, logon: &dyn IClientMsg) -> SteamResult<()> {
        *self.auth.lock() = GameServerAuthState {
            logon_pending: true,
            ..GameServerAuthState::default()
        };
        if let Err(error) = client.send(logon) {
            self.clear_auth_state();
            return Err(error);
        }
        Ok(())
    }

    /// Whether the server is about to close the connection on purpose.
    pub fn expect_disconnection(&self) -> bool {
        self.client()
            .map(|client| client.expect_disconnection())
            .unwrap_or(false)
    }

    /// Logs on as a persistent game server. The client has to be connected
    /// already. The result comes in a [`LoggedOnCallback`].
    pub fn log_on(&self, details: &LogOnDetails) -> SteamResult<()> {
        let client = self.client()?;

        let token = details.token.as_deref().unwrap_or_default();
        if token.is_empty() {
            return Err(SteamError::InvalidArgument(
                "LogOn requires a game server token to be set in 'details'.".to_string(),
            ));
        }

        if !client.is_connected() {
            self.clear_auth_state();
            client.post_callback(Box::new(LoggedOnCallback::from_result(
                EResult::NoConnection,
            )));
            return Ok(());
        }

        let universe = client.configuration().universe();
        let gs_id = SteamID::from_parts_instanced(EAccountType::GameServer, universe, 0, 0);

        let mut logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogonGameServer);

        logon.set_session_id(0);
        // Write the raw id: `set_steam_id` rebuilds the id from its parts and
        // would use the desktop account instance, but a game server id has
        // instance 0.
        logon.proto_header_mut().steamid = Some(gs_id.convert_to_u64());

        let local_ip = client.local_ip().ok_or_else(|| {
            SteamError::Connection("the local IP address is not known yet".to_string())
        })?;
        let mut obfuscated_ip = NetHelpers::get_msg_ip_address(&local_ip);
        NetHelpers::obfuscate_private_ip(&mut obfuscated_ip);
        logon.body.obfuscated_private_ip = Some(obfuscated_ip);

        logon.body.protocol_version = Some(MsgClientLogon::CURRENT_PROTOCOL);
        logon.body.client_os_type = Some(crate::util::utils::get_os_type() as u32);
        logon.body.game_server_app_id = Some(details.app_id as i32);
        logon.body.machine_id = crate::util::hardware_utils::get_machine_id(
            client.configuration().machine_info_provider(),
        );
        logon.body.game_server_token = Some(token.to_string());

        self.send_logon(&client, &logon)
    }

    /// Logs on as an anonymous game server. The client has to be connected
    /// already. The result comes in a [`LoggedOnCallback`].
    ///
    /// `app_id` is the app this server serves, or 0 for the default.
    pub fn log_on_anonymous(&self, app_id: u32) -> SteamResult<()> {
        let client = self.client()?;

        if !client.is_connected() {
            self.clear_auth_state();
            client.post_callback(Box::new(LoggedOnCallback::from_result(
                EResult::NoConnection,
            )));
            return Ok(());
        }

        let universe = client.configuration().universe();
        let gs_id = SteamID::from_parts_instanced(EAccountType::AnonGameServer, universe, 0, 0);

        let mut logon = ClientMsgProtobuf::<CMsgClientLogon>::new(EMsg::ClientLogon);

        logon.set_session_id(0);
        // Write the raw id: `set_steam_id` rebuilds the id from its parts and
        // would use the desktop account instance, but an anonymous game server
        // id has instance 0.
        logon.proto_header_mut().steamid = Some(gs_id.convert_to_u64());

        let local_ip = client.local_ip().ok_or_else(|| {
            SteamError::Connection("the local IP address is not known yet".to_string())
        })?;
        let mut obfuscated_ip = NetHelpers::get_msg_ip_address(&local_ip);
        NetHelpers::obfuscate_private_ip(&mut obfuscated_ip);
        logon.body.obfuscated_private_ip = Some(obfuscated_ip);

        logon.body.protocol_version = Some(MsgClientLogon::CURRENT_PROTOCOL);
        logon.body.client_os_type = Some(crate::util::utils::get_os_type() as u32);
        logon.body.game_server_app_id = Some(app_id as i32);
        logon.body.machine_id = crate::util::hardware_utils::get_machine_id(
            client.configuration().machine_info_provider(),
        );

        self.send_logon(&client, &logon)
    }

    /// Logs off. The server then disconnects us and a `DisconnectedCallback`
    /// is posted.
    pub fn log_off(&self) -> SteamResult<()> {
        // Logging off ends the local game-server session even if the send
        // fails; never keep logged-on or pending ticket-auth state around.
        self.clear_auth_state();
        let client = self.client()?;

        client.set_expect_disconnection(true);

        let log_off = ClientMsgProtobuf::<CMsgClientLogOff>::new(EMsg::ClientLogOff);
        client.send(&log_off)
    }

    /// Sends the server's status to Steam. The reply comes in a
    /// [`StatusReplyCallback`].
    pub fn send_status(&self, details: &StatusDetails) -> SteamResult<()> {
        let client = self.client()?;

        let game_ip_address = match details.address {
            Some(IpAddr::V4(v4)) => Some(u32::from_be_bytes(v4.octets())),
            Some(IpAddr::V6(_)) => {
                return Err(SteamError::InvalidArgument(
                    "Only IPv4 addresses are supported.".to_string(),
                ))
            }
            None => None,
        };

        let mut status = ClientMsgProtobuf::<CMsgGsServerType>::new(EMsg::GSServerType);

        status.body.app_id_served = Some(details.app_id);
        status.body.flags = Some(details.server_flags);
        status.body.game_dir = details.game_directory.clone();
        status.body.game_port = Some(details.port);
        status.body.game_query_port = Some(details.query_port);
        status.body.game_version = details.version.clone();
        status.body.deprecated_game_ip_address = game_ip_address;

        client.send(&status)?;

        Ok(())
    }

    fn handle_logon_response(&self, packet_msg: &dyn IPacketMsg) {
        let mut auth = self.auth.lock();
        if !auth.logon_pending {
            return;
        }
        auth.logon_pending = false;

        let accepted = ClientMsgProtobuf::<CMsgClientLogonResponse>::from_packet(packet_msg)
            .ok()
            .and_then(|response| response.body().eresult.and_then(EResult::from_value))
            == Some(EResult::OK);
        if accepted {
            auth.logged_on = true;
        } else {
            auth.logged_on = false;
            auth.pending_tickets.clear();
        }
    }

    /// Consumes a registered `(ticket_crc, steam_id)` expectation and builds
    /// the callback only when the message answers one.
    fn accept_ticket_auth(
        &self,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<Option<TicketAuthCallback>> {
        let complete = ClientMsgProtobuf::<CMsgClientTicketAuthComplete>::from_packet(packet_msg)?;
        let body = &complete.body;
        let mut auth = self.auth.lock();
        if !auth.logged_on {
            return Ok(None);
        }
        let key = (
            body.ticket_crc.unwrap_or_default(),
            body.steam_id.unwrap_or_default(),
        );
        let Some(index) = auth
            .pending_tickets
            .iter()
            .position(|&registered| registered == key)
        else {
            return Ok(None);
        };
        auth.pending_tickets.remove(index);
        Ok(Some(TicketAuthCallback::from_body(body)))
    }
}

#[async_trait]
impl ClientMsgHandler for SteamGameServer {
    async fn handle_msg(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let callback: Option<Box<dyn CallbackMsg>> = match packet_msg.msg_type() {
            EMsg::GSStatusReply => Some(Box::new(StatusReplyCallback::from_packet(packet_msg)?)),
            EMsg::ClientLogOnResponse => {
                self.handle_logon_response(packet_msg);
                None
            }
            EMsg::ClientLoggedOff => {
                self.clear_auth_state();
                None
            }
            EMsg::ClientTicketAuthComplete => match self.accept_ticket_auth(packet_msg)? {
                Some(callback) => Some(Box::new(callback)),
                None => {
                    tracing::debug!("dropping uncorrelated ClientTicketAuthComplete");
                    None
                }
            },
            // Not a message we handle.
            _ => None,
        };

        if let Some(callback) = callback {
            client.post_callback(callback);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use steamkit_protos::steam::CMsgClientLoggedOff;

    use crate::base::packet_base::PacketClientMsgProtobuf;
    use crate::steam::handlers::steam_auth_ticket::steam_auth_ticket::SteamAuthTicket;

    use super::*;

    fn logon_ok_packet() -> PacketClientMsgProtobuf {
        let mut message =
            ClientMsgProtobuf::<CMsgClientLogonResponse>::new(EMsg::ClientLogOnResponse);
        message.body_mut().eresult = Some(EResult::OK as i32);
        PacketClientMsgProtobuf::new(EMsg::ClientLogOnResponse, message.serialize())
            .expect("a serialized logon response is a valid packet")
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

    fn logged_off_packet() -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgClientLoggedOff>::new(EMsg::ClientLoggedOff);
        message.body_mut().eresult = Some(EResult::OK as i32);
        PacketClientMsgProtobuf::new(EMsg::ClientLoggedOff, message.serialize())
            .expect("a serialized logged off message is a valid packet")
    }

    fn client_and_handler() -> (Arc<SteamClient>, Arc<SteamGameServer>) {
        let client = SteamClient::new();
        // Isolate the game-server handler from SteamAuthTicket's own
        // unconditional ticket-auth callback.
        assert!(client.remove_handler_type::<SteamAuthTicket>());
        let handler = client
            .get_handler::<SteamGameServer>()
            .expect("SteamGameServer is registered by default");
        (client, handler)
    }

    #[tokio::test]
    async fn unsolicited_ticket_auth_complete_is_ignored() {
        let (client, handler) = client_and_handler();
        let steam_id = SteamID::from_id(76561198000000001);
        handler.register_ticket_auth(7, steam_id);

        let packet = ticket_auth_complete_packet(7, steam_id);
        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(
            client.get_callback().is_none(),
            "ticket auth before a game-server logon must be dropped"
        );
    }

    #[tokio::test]
    async fn registered_ticket_auth_complete_after_logon_posts_one_callback() {
        let (client, handler) = client_and_handler();
        handler.auth.lock().logon_pending = true;
        assert!(client.receive_test_packet_msg(&logon_ok_packet()).await);
        assert!(handler.auth.lock().logged_on);
        while client.get_callback().is_some() {}

        let steam_id = SteamID::from_id(76561198000000002);
        handler.register_ticket_auth(42, steam_id);
        let packet = ticket_auth_complete_packet(42, steam_id);
        assert!(client.receive_test_packet_msg(&packet).await);

        let callback = client
            .get_callback()
            .expect("a registered ticket auth posts TicketAuthCallback");
        let callback = callback
            .as_any()
            .downcast_ref::<TicketAuthCallback>()
            .expect("the callback is a TicketAuthCallback");
        assert_eq!(42, callback.ticket_crc());
        assert_eq!(steam_id, callback.steam_id());
        assert_eq!(9, callback.ticket_sequence());

        // A replay of the same ticket does not post a second callback.
        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn ticket_auth_complete_requires_the_registered_crc_and_steam_id() {
        let (client, handler) = client_and_handler();
        handler.auth.lock().logon_pending = true;
        assert!(client.receive_test_packet_msg(&logon_ok_packet()).await);
        while client.get_callback().is_some() {}

        let steam_id = SteamID::from_id(76561198000000003);
        handler.register_ticket_auth(11, steam_id);

        let wrong_steam_id = ticket_auth_complete_packet(11, SteamID::from_id(76561198000000004));
        assert!(client.receive_test_packet_msg(&wrong_steam_id).await);
        assert!(client.get_callback().is_none());

        let wrong_crc = ticket_auth_complete_packet(12, steam_id);
        assert!(client.receive_test_packet_msg(&wrong_crc).await);
        assert!(client.get_callback().is_none());

        let correct = ticket_auth_complete_packet(11, steam_id);
        assert!(client.receive_test_packet_msg(&correct).await);
        let callback = client
            .get_callback()
            .expect("the still-registered ticket is accepted");
        let callback = callback
            .as_any()
            .downcast_ref::<TicketAuthCallback>()
            .expect("the callback is a TicketAuthCallback");
        assert_eq!(11, callback.ticket_crc());
        assert_eq!(steam_id, callback.steam_id());
    }

    #[tokio::test]
    async fn logoff_clears_game_server_ticket_auth_state() {
        let (client, handler) = client_and_handler();
        handler.auth.lock().logon_pending = true;
        assert!(client.receive_test_packet_msg(&logon_ok_packet()).await);
        while client.get_callback().is_some() {}

        let steam_id = SteamID::from_id(76561198000000005);
        handler.register_ticket_auth(13, steam_id);
        assert!(client.receive_test_packet_msg(&logged_off_packet()).await);
        while client.get_callback().is_some() {}
        assert!(!handler.auth.lock().logged_on);
        assert!(handler.auth.lock().pending_tickets.is_empty());

        let packet = ticket_auth_complete_packet(13, steam_id);
        assert!(client.receive_test_packet_msg(&packet).await);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn failed_log_off_send_still_clears_auth_state() {
        let (_client, handler) = client_and_handler();
        handler.auth.lock().logged_on = true;
        handler.register_ticket_auth(21, SteamID::from_id(76561198000000006));

        assert!(matches!(handler.log_off(), Err(SteamError::Connection(_))));

        let auth = handler.auth.lock();
        assert!(!auth.logged_on);
        assert!(auth.pending_tickets.is_empty());
    }
}
