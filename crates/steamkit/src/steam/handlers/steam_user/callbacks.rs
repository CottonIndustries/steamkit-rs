//! Callbacks posted by [`SteamUser`](super::steam_user::SteamUser).

use std::any::Any;
use std::net::{IpAddr, Ipv4Addr};

use chrono::{DateTime, NaiveDateTime, Utc};
use prost::Message;
use steamkit_protos::steam::{
    c_msg_ip_address, CMsgClientAccountInfo, CMsgClientEmailAddrInfo, CMsgClientLoggedOff,
    CMsgClientLogonResponse, CMsgClientPlayingSessionState,
    CMsgClientRequestWebApiAuthenticateUserNonceResponse, CMsgClientSessionToken,
    CMsgClientVanityUrlChangedNotification, CMsgClientWalletInfoUpdate, CMsgIpAddress,
    ParentalSettings,
};

use crate::base::client_msg::{ClientMsg, ClientMsgProtobuf};
use crate::base::generated::steam_language::internal::{
    MsgClientLogOnResponse, MsgClientLoggedOff, MsgClientMarketingMessageUpdate2,
};
use crate::base::generated::steam_language::{
    EAccountFlags, ECurrencyCode, EMarketingMessageFlags, EResult,
};
use crate::base::msg_base::Reader;
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamResult;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::types::global_id::GlobalID;
use crate::types::job_id::JobID;
use crate::types::steam_id::SteamID;

/// Peer-supplied strings are truncated to these byte lengths.
const MAX_PERSONA_NAME_LEN: usize = 256;
const MAX_COUNTRY_CODE_LEN: usize = 32;
const MAX_VANITY_URL_LEN: usize = 256;
const MAX_EMAIL_DOMAIN_LEN: usize = 256;
const MAX_EMAIL_ADDRESS_LEN: usize = 320;
const MAX_WEBAPI_NONCE_LEN: usize = 256;

/// The most bytes kept from the peer-supplied Steam2 ticket.
const MAX_STEAM2_TICKET_LEN: usize = 4096;

/// The largest encoded `ParentalSettings` blob decoded into a callback.
/// Refusing oversized blobs keeps the decoded protobuf bounded.
const MAX_PARENTAL_SETTINGS_BYTES: usize = 64 * 1024;

/// The most marketing messages a callback keeps and the longest URL kept on
/// each message.
const MAX_MARKETING_MESSAGES: usize = 64;
const MAX_MARKETING_URL_LEN: usize = 2048;

/// Copies at most `max` bytes of a peer-supplied field.
fn copy_bounded(bytes: &[u8], max: usize) -> Vec<u8> {
    bytes.get(..max).unwrap_or(bytes).to_vec()
}

/// Truncates a peer-supplied string to `max` bytes on a character boundary.
fn truncate_str(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }

    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }

    value[..end].to_string()
}

/// Converts a Unix timestamp to a UTC date time.
fn date_time_from_unix_time(seconds: u64) -> DateTime<Utc> {
    let secs = i64::try_from(seconds).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(secs, 0)
        .or_else(|| DateTime::<Utc>::from_timestamp(0, 0))
        .unwrap_or_else(|| {
            DateTime::<Utc>::from_naive_utc_and_offset(NaiveDateTime::default(), Utc)
        })
}

/// Converts the IP address in a protobuf message to an [`IpAddr`].
fn ip_address_from_msg(msg: &CMsgIpAddress) -> Option<IpAddr> {
    match &msg.ip {
        Some(c_msg_ip_address::Ip::V4(raw)) => {
            let octets = [
                ((raw & 0xFF00_0000) >> 24) as u8,
                ((raw & 0x00FF_0000) >> 8) as u8,
                ((raw & 0x0000_FF00) << 8) as u8,
                ((raw & 0x0000_00FF) << 24) as u8,
            ];
            Some(IpAddr::V4(Ipv4Addr::from(octets)))
        }
        Some(c_msg_ip_address::Ip::V6(raw)) => {
            let mut octets = [0u8; 16];
            if raw.len() != 16 {
                return None;
            }
            octets.copy_from_slice(raw);
            Some(IpAddr::from(octets))
        }
        None => None,
    }
}

/// The response to logging on through
/// [`SteamUser`](crate::steam::handlers::steam_user::steam_user::SteamUser).
#[derive(Clone, Debug)]
pub struct LoggedOnCallback {
    job_id: JobID,
    result: EResult,
    extended_result: EResult,
    out_of_game_secs_per_heartbeat: i32,
    in_game_secs_per_heartbeat: i32,
    public_ip: Option<IpAddr>,
    server_time: DateTime<Utc>,
    account_flags: EAccountFlags,
    account_flags_raw: u32,
    client_steam_id: Option<SteamID>,
    email_domain: Option<String>,
    cell_id: u32,
    cell_id_ping_threshold: u32,
    steam2_ticket: Option<Vec<u8>>,
    ip_country_code: Option<String>,
    user_country_code: Option<String>,
    vanity_url: Option<String>,
    num_login_failures_to_migrate: i32,
    num_disconnects_to_migrate: i32,
    parental_settings: Option<ParentalSettings>,
}

impl LoggedOnCallback {
    /// Builds the callback from a `ClientLogOnResponse`.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        if packet_msg.is_proto() {
            let logon_resp = ClientMsgProtobuf::<CMsgClientLogonResponse>::from_packet(packet_msg)?;
            let resp = &logon_resp.body;

            let parental_settings = resp
                .parental_settings
                .as_deref()
                .filter(|data| data.len() <= MAX_PARENTAL_SETTINGS_BYTES)
                .and_then(|data| ParentalSettings::decode(data).ok());

            Ok(Self {
                job_id: JobID::new(),
                result: EResult::from_value(resp.eresult.unwrap_or_default())
                    .unwrap_or(EResult::Invalid),
                extended_result: EResult::from_value(resp.eresult_extended.unwrap_or_default())
                    .unwrap_or(EResult::Invalid),
                out_of_game_secs_per_heartbeat: resp
                    .legacy_out_of_game_heartbeat_seconds
                    .unwrap_or_default(),
                in_game_secs_per_heartbeat: resp.heartbeat_seconds.unwrap_or_default(),
                public_ip: resp.public_ip.as_ref().and_then(ip_address_from_msg),
                server_time: date_time_from_unix_time(u64::from(
                    resp.rtime32_server_time.unwrap_or_default(),
                )),
                account_flags: EAccountFlags::from_value(
                    resp.account_flags.unwrap_or_default() as i32
                )
                .unwrap_or(EAccountFlags::NormalUser),
                account_flags_raw: resp.account_flags.unwrap_or_default(),
                client_steam_id: Some(SteamID::from_id(
                    resp.client_supplied_steamid.unwrap_or_default(),
                )),
                email_domain: resp
                    .email_domain
                    .as_deref()
                    .map(|domain| truncate_str(domain, MAX_EMAIL_DOMAIN_LEN)),
                cell_id: resp.cell_id.unwrap_or_default(),
                cell_id_ping_threshold: resp.cell_id_ping_threshold.unwrap_or_default(),
                steam2_ticket: resp
                    .steam2_ticket
                    .as_deref()
                    .map(|ticket| copy_bounded(ticket, MAX_STEAM2_TICKET_LEN)),
                ip_country_code: resp
                    .ip_country_code
                    .as_deref()
                    .map(|code| truncate_str(code, MAX_COUNTRY_CODE_LEN)),
                user_country_code: resp
                    .user_country
                    .as_deref()
                    .map(|code| truncate_str(code, MAX_COUNTRY_CODE_LEN)),
                vanity_url: resp
                    .vanity_url
                    .as_deref()
                    .map(|url| truncate_str(url, MAX_VANITY_URL_LEN)),
                num_login_failures_to_migrate: resp
                    .count_loginfailures_to_migrate
                    .unwrap_or_default(),
                num_disconnects_to_migrate: resp.count_disconnects_to_migrate.unwrap_or_default(),
                parental_settings,
            })
        } else {
            let logon_resp = ClientMsg::<MsgClientLogOnResponse>::from_packet(packet_msg)?;
            let resp = &logon_resp.body;

            Ok(Self {
                job_id: JobID::new(),
                result: resp.result,
                extended_result: EResult::Invalid,
                out_of_game_secs_per_heartbeat: resp.out_of_game_heartbeat_rate_sec,
                in_game_secs_per_heartbeat: resp.in_game_heartbeat_rate_sec,
                public_ip: Some(IpAddr::V4(Ipv4Addr::from(resp.ip_public.to_be_bytes()))),
                server_time: date_time_from_unix_time(u64::from(resp.server_real_time)),
                account_flags: EAccountFlags::NormalUser,
                account_flags_raw: 0,
                client_steam_id: Some(SteamID::from_id(resp.client_supplied_steam_id)),
                email_domain: None,
                cell_id: 0,
                cell_id_ping_threshold: 0,
                steam2_ticket: None,
                ip_country_code: None,
                user_country_code: None,
                vanity_url: None,
                num_login_failures_to_migrate: 0,
                num_disconnects_to_migrate: 0,
                parental_settings: None,
            })
        }
    }

    /// Builds the callback for a logon that never reached the server.
    pub(crate) fn from_result(result: EResult) -> Self {
        Self {
            job_id: JobID::new(),
            result,
            extended_result: EResult::Invalid,
            out_of_game_secs_per_heartbeat: 0,
            in_game_secs_per_heartbeat: 0,
            public_ip: None,
            server_time: date_time_from_unix_time(0),
            account_flags: EAccountFlags::NormalUser,
            account_flags_raw: 0,
            client_steam_id: None,
            email_domain: None,
            cell_id: 0,
            cell_id_ping_threshold: 0,
            steam2_ticket: None,
            ip_country_code: None,
            user_country_code: None,
            vanity_url: None,
            num_login_failures_to_migrate: 0,
            num_disconnects_to_migrate: 0,
            parental_settings: None,
        }
    }

    /// The result of the logon.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The extended result of the logon.
    pub fn extended_result(&self) -> EResult {
        self.extended_result
    }

    /// Seconds between heartbeats while not in a game.
    pub fn out_of_game_secs_per_heartbeat(&self) -> i32 {
        self.out_of_game_secs_per_heartbeat
    }

    /// Seconds between heartbeats while in a game.
    pub fn in_game_secs_per_heartbeat(&self) -> i32 {
        self.in_game_secs_per_heartbeat
    }

    /// The public IP of the client.
    pub fn public_ip(&self) -> Option<IpAddr> {
        self.public_ip
    }

    /// The server time.
    pub fn server_time(&self) -> DateTime<Utc> {
        self.server_time
    }

    /// The account flags assigned by the server.
    pub fn account_flags(&self) -> EAccountFlags {
        self.account_flags
    }

    /// The raw account flag bits, which can hold a combination.
    pub fn account_flags_raw(&self) -> u32 {
        self.account_flags_raw
    }

    /// The client steam ID.
    pub fn client_steam_id(&self) -> Option<SteamID> {
        self.client_steam_id
    }

    /// The email domain.
    pub fn email_domain(&self) -> Option<&str> {
        self.email_domain.as_deref()
    }

    /// The Steam2 CellID.
    pub fn cell_id(&self) -> u32 {
        self.cell_id
    }

    /// The Steam2 CellID ping threshold.
    pub fn cell_id_ping_threshold(&self) -> u32 {
        self.cell_id_ping_threshold
    }

    /// The Steam2 ticket.
    pub fn steam2_ticket(&self) -> Option<&[u8]> {
        self.steam2_ticket.as_deref()
    }

    /// The IP country code.
    pub fn ip_country_code(&self) -> Option<&str> {
        self.ip_country_code.as_deref()
    }

    /// The account country code.
    pub fn user_country_code(&self) -> Option<&str> {
        self.user_country_code.as_deref()
    }

    /// The vanity URL.
    pub fn vanity_url(&self) -> Option<&str> {
        self.vanity_url.as_deref()
    }

    /// How many login failures before Steam wants the client to move to
    /// another CM.
    pub fn num_login_failures_to_migrate(&self) -> i32 {
        self.num_login_failures_to_migrate
    }

    /// How many disconnects before Steam wants the client to move to another CM.
    pub fn num_disconnects_to_migrate(&self) -> i32 {
        self.num_disconnects_to_migrate
    }

    /// The Steam parental settings.
    pub fn parental_settings(&self) -> Option<&ParentalSettings> {
        self.parental_settings.as_ref()
    }
}

impl CallbackMsg for LoggedOnCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted when the server tells the client to log off.
#[derive(Clone, Debug)]
pub struct LoggedOffCallback {
    job_id: JobID,
    result: EResult,
}

impl LoggedOffCallback {
    /// Builds the callback from a received `ClientLoggedOff` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let result = if packet_msg.is_proto() {
            let logged_off = ClientMsgProtobuf::<CMsgClientLoggedOff>::from_packet(packet_msg)?;
            EResult::from_value(logged_off.body.eresult.unwrap_or_default())
                .unwrap_or(EResult::Invalid)
        } else {
            let logged_off = ClientMsg::<MsgClientLoggedOff>::from_packet(packet_msg)?;
            logged_off.body.result
        };

        Ok(Self {
            job_id: JobID::new(),
            result,
        })
    }

    /// The result of the log off.
    pub fn result(&self) -> EResult {
        self.result
    }
}

impl CallbackMsg for LoggedOffCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted when the client gets its Steam3 session token.
#[derive(Clone, Debug)]
pub struct SessionTokenCallback {
    job_id: JobID,
    session_token: u64,
}

impl SessionTokenCallback {
    /// Builds the callback from a received `ClientSessionToken` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let sess_token = ClientMsgProtobuf::<CMsgClientSessionToken>::from_packet(packet_msg)?;

        Ok(Self {
            job_id: JobID::new(),
            session_token: sess_token.body.token.unwrap_or_default(),
        })
    }

    /// The session token, used to authenticate with other services.
    pub fn session_token(&self) -> u64 {
        self.session_token
    }
}

impl CallbackMsg for SessionTokenCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted with the account info, usually right after logon.
#[derive(Clone, Debug)]
pub struct AccountInfoCallback {
    job_id: JobID,
    persona_name: Option<String>,
    country: String,
    count_authed_computers: i32,
    account_flags: EAccountFlags,
    account_flags_raw: u32,
}

impl AccountInfoCallback {
    /// Builds the callback from a received `ClientAccountInfo` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let acc_info = ClientMsgProtobuf::<CMsgClientAccountInfo>::from_packet(packet_msg)?;
        let msg = &acc_info.body;

        Ok(Self {
            job_id: JobID::new(),
            persona_name: msg
                .persona_name
                .as_deref()
                .map(|name| truncate_str(name, MAX_PERSONA_NAME_LEN)),
            country: truncate_str(
                msg.ip_country.as_deref().unwrap_or_default(),
                MAX_COUNTRY_CODE_LEN,
            ),
            count_authed_computers: msg.count_authed_computers.unwrap_or_default(),
            account_flags: EAccountFlags::from_value(msg.account_flags.unwrap_or_default() as i32)
                .unwrap_or(EAccountFlags::NormalUser),
            account_flags_raw: msg.account_flags.unwrap_or_default(),
        })
    }

    /// The last persona name used by this account, if the server sent one.
    pub fn persona_name(&self) -> Option<&str> {
        self.persona_name.as_deref()
    }

    /// The country this account is connected from.
    pub fn country(&self) -> &str {
        &self.country
    }

    /// The number of Steam Guard authorized computers.
    pub fn count_authed_computers(&self) -> i32 {
        self.count_authed_computers
    }

    /// The account flags for this account.
    pub fn account_flags(&self) -> EAccountFlags {
        self.account_flags
    }

    /// The raw account flag bits, which can hold a combination.
    pub fn account_flags_raw(&self) -> u32 {
        self.account_flags_raw
    }
}

impl CallbackMsg for AccountInfoCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted with the account's email info.
#[derive(Clone, Debug)]
pub struct EmailAddrInfoCallback {
    job_id: JobID,
    email_address: String,
    is_validated: bool,
}

impl EmailAddrInfoCallback {
    /// Builds the callback from a received `ClientEmailAddrInfo` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let email_addr_info =
            ClientMsgProtobuf::<CMsgClientEmailAddrInfo>::from_packet(packet_msg)?;
        let msg = &email_addr_info.body;

        Ok(Self {
            job_id: JobID::new(),
            email_address: truncate_str(
                msg.email_address.as_deref().unwrap_or_default(),
                MAX_EMAIL_ADDRESS_LEN,
            ),
            is_validated: msg.email_is_validated.unwrap_or_default(),
        })
    }

    /// The email address of this account.
    pub fn email_address(&self) -> &str {
        &self.email_address
    }

    /// Whether the email address is validated.
    pub fn is_validated(&self) -> bool {
        self.is_validated
    }
}

impl CallbackMsg for EmailAddrInfoCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted with the account's wallet info.
#[derive(Clone, Debug)]
pub struct WalletInfoCallback {
    job_id: JobID,
    has_wallet: bool,
    currency: ECurrencyCode,
    balance: i32,
    balance_delayed: i32,
    long_balance: i64,
    long_balance_delayed: i64,
}

impl WalletInfoCallback {
    /// Builds the callback from a received `ClientWalletInfoUpdate` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let wallet_info = ClientMsgProtobuf::<CMsgClientWalletInfoUpdate>::from_packet(packet_msg)?;
        let wallet = &wallet_info.body;

        Ok(Self {
            job_id: JobID::new(),
            has_wallet: wallet.has_wallet.unwrap_or_default(),
            currency: ECurrencyCode::from_value(wallet.currency.unwrap_or_default())
                .unwrap_or(ECurrencyCode::Invalid),
            balance: wallet.balance.unwrap_or_default(),
            balance_delayed: wallet.balance_delayed.unwrap_or_default(),
            long_balance: wallet.balance64.unwrap_or_default(),
            long_balance_delayed: wallet.balance64_delayed.unwrap_or_default(),
        })
    }

    /// Whether the account has a wallet.
    pub fn has_wallet(&self) -> bool {
        self.has_wallet
    }

    /// The currency code for this wallet.
    pub fn currency(&self) -> ECurrencyCode {
        self.currency
    }

    /// The balance of the wallet as a 32-bit integer, in cents.
    pub fn balance(&self) -> i32 {
        self.balance
    }

    /// The delayed (pending) balance of the wallet as a 32-bit integer, in cents.
    pub fn balance_delayed(&self) -> i32 {
        self.balance_delayed
    }

    /// The balance of the wallet as a 64-bit integer, in cents.
    pub fn long_balance(&self) -> i64 {
        self.long_balance
    }

    /// The delayed (pending) balance of the wallet as a 64-bit integer, in cents.
    pub fn long_balance_delayed(&self) -> i64 {
        self.long_balance_delayed
    }
}

impl CallbackMsg for WalletInfoCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The response to requesting a new Web API authentication user nonce.
#[derive(Clone, Debug)]
pub struct WebAPIUserNonceCallback {
    job_id: JobID,
    result: EResult,
    nonce: String,
}

impl WebAPIUserNonceCallback {
    /// Builds the callback from a `ClientRequestWebAPIAuthenticateUserNonceResponse`.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let user_nonce =
            ClientMsgProtobuf::<CMsgClientRequestWebApiAuthenticateUserNonceResponse>::from_packet(
                packet_msg,
            )?;
        let body = &user_nonce.body;

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            result: EResult::from_value(body.eresult.unwrap_or_default())
                .unwrap_or(EResult::Invalid),
            nonce: truncate_str(
                body.webapi_authenticate_user_nonce
                    .as_deref()
                    .unwrap_or_default(),
                MAX_WEBAPI_NONCE_LEN,
            ),
        })
    }

    /// The result of the request.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The authentication nonce.
    pub fn nonce(&self) -> &str {
        &self.nonce
    }
}

impl CallbackMsg for WebAPIUserNonceCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted when the user's vanity URL changes.
#[derive(Clone, Debug)]
pub struct VanityURLChangedCallback {
    job_id: JobID,
    vanity_url: String,
}

impl VanityURLChangedCallback {
    /// Builds the callback from a `ClientVanityURLChangedNotification`.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let vanity_url =
            ClientMsgProtobuf::<CMsgClientVanityUrlChangedNotification>::from_packet(packet_msg)?;

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            vanity_url: truncate_str(
                vanity_url.body.vanity_url.as_deref().unwrap_or_default(),
                MAX_VANITY_URL_LEN,
            ),
        })
    }

    /// The new vanity url.
    pub fn vanity_url(&self) -> &str {
        &self.vanity_url
    }
}

impl CallbackMsg for VanityURLChangedCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted when the client gets a marketing message update.
#[derive(Clone, Debug)]
pub struct MarketingMessageCallback {
    job_id: JobID,
    update_time: DateTime<Utc>,
    messages: Vec<MarketingMessage>,
}

/// A single marketing message.
#[derive(Clone, Debug)]
pub struct MarketingMessage {
    id: GlobalID,
    url: String,
    flags: EMarketingMessageFlags,
}

impl MarketingMessage {
    /// Parses a marketing message from its binary form.
    fn from_data(data: &[u8]) -> SteamResult<Self> {
        let mut reader = Reader::new(data);

        let id = GlobalID::from_value(reader.read_u64()?);
        let url = truncate_str(&reader.read_null_term_string()?, MAX_MARKETING_URL_LEN);
        let flags = EMarketingMessageFlags::from_value(reader.read_u32()? as i32)
            .unwrap_or(EMarketingMessageFlags::None);

        Ok(Self { id, url, flags })
    }

    /// The unique identifier for this marketing message.
    pub fn id(&self) -> GlobalID {
        self.id
    }

    /// The URL for this marketing message.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The marketing message flags.
    pub fn flags(&self) -> EMarketingMessageFlags {
        self.flags
    }
}

impl MarketingMessageCallback {
    /// Builds the callback from a received `ClientMarketingMessageUpdate2` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let marketing_message =
            ClientMsg::<MsgClientMarketingMessageUpdate2>::from_packet(packet_msg)?;
        let (marketing_message_update_time, count) = {
            let body = &marketing_message.body;
            (body.marketing_message_update_time, body.count)
        };

        let mut payload = marketing_message.payload;
        let mut messages = Vec::new();

        for _ in 0..count.min(MAX_MARKETING_MESSAGES as u32) {
            // The length includes its own 4 bytes.
            let data_len = (payload.read_i32()? as usize).saturating_sub(4);
            let data = payload.read_bytes(data_len);
            messages.push(MarketingMessage::from_data(&data)?);
        }

        Ok(Self {
            job_id: JobID::new(),
            update_time: date_time_from_unix_time(u64::from(marketing_message_update_time)),
            messages,
        })
    }

    /// The time of this marketing message update.
    pub fn update_time(&self) -> DateTime<Utc> {
        self.update_time
    }

    /// The messages.
    pub fn messages(&self) -> &[MarketingMessage] {
        &self.messages
    }
}

impl CallbackMsg for MarketingMessageCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Posted when another client starts or stops playing a game. While playing is
/// blocked, sending `ClientGamesPlayed` logs you off with `LoggedInElsewhere`.
#[derive(Clone, Debug)]
pub struct PlayingSessionStateCallback {
    job_id: JobID,
    playing_blocked: bool,
    playing_app_id: u32,
}

impl PlayingSessionStateCallback {
    /// Builds the callback from a received `ClientPlayingSessionState` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let playing_session_state =
            ClientMsgProtobuf::<CMsgClientPlayingSessionState>::from_packet(packet_msg)?;
        let msg = &playing_session_state.body;

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            playing_blocked: msg.playing_blocked.unwrap_or_default(),
            playing_app_id: msg.playing_app.unwrap_or_default(),
        })
    }

    /// Whether another client is currently blocking playing.
    pub fn playing_blocked(&self) -> bool {
        self.playing_blocked
    }

    /// The app being played elsewhere, when blocked.
    pub fn playing_app_id(&self) -> u32 {
        self.playing_app_id
    }
}

impl CallbackMsg for PlayingSessionStateCallback {
    fn job_id(&self) -> JobID {
        self.job_id
    }

    fn set_job_id(&mut self, id: JobID) {
        self.job_id = id;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::client_msg::IClientMsg;
    use crate::base::generated::steam_language::EMsg;
    use crate::base::packet_base::{PacketClientMsg, PacketClientMsgProtobuf};

    fn proto_packet<TBody>(e_msg: EMsg, body: TBody) -> PacketClientMsgProtobuf
    where
        TBody: prost::Message + Default,
    {
        let mut message = ClientMsgProtobuf::<TBody>::new(e_msg);
        message.set_body(body);
        PacketClientMsgProtobuf::new(e_msg, message.serialize())
            .expect("the crafted message serializes to a valid packet")
    }

    #[test]
    fn logged_on_callback_truncates_oversized_strings_and_blobs() {
        let mut parental = ParentalSettings::default();
        parental.recovery_email = Some("e".repeat(MAX_PARENTAL_SETTINGS_BYTES + 1));
        let body = CMsgClientLogonResponse {
            eresult: Some(1),
            email_domain: Some("d".repeat(MAX_EMAIL_DOMAIN_LEN + 50)),
            steam2_ticket: Some(vec![0xAA; MAX_STEAM2_TICKET_LEN + 100]),
            ip_country_code: Some("i".repeat(MAX_COUNTRY_CODE_LEN + 10)),
            user_country: Some("u".repeat(MAX_COUNTRY_CODE_LEN + 10)),
            vanity_url: Some("v".repeat(MAX_VANITY_URL_LEN + 50)),
            parental_settings: Some(parental.encode_to_vec()),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientLogOnResponse, body);

        let callback = LoggedOnCallback::from_packet(&packet).expect("the logon response decodes");

        assert_eq!(MAX_EMAIL_DOMAIN_LEN, callback.email_domain().unwrap().len());
        assert_eq!(
            MAX_STEAM2_TICKET_LEN,
            callback.steam2_ticket().unwrap().len()
        );
        assert_eq!(
            MAX_COUNTRY_CODE_LEN,
            callback.ip_country_code().unwrap().len()
        );
        assert_eq!(
            MAX_COUNTRY_CODE_LEN,
            callback.user_country_code().unwrap().len()
        );
        assert_eq!(MAX_VANITY_URL_LEN, callback.vanity_url().unwrap().len());
        assert!(callback.parental_settings().is_none());
    }

    #[test]
    fn normal_logon_response_is_unchanged() {
        let mut parental = ParentalSettings::default();
        parental.steamid = Some(1234);
        parental.recovery_email = Some("parent@example.com".to_string());
        let body = CMsgClientLogonResponse {
            eresult: Some(1),
            email_domain: Some("example.com".to_string()),
            steam2_ticket: Some(vec![1, 2, 3]),
            ip_country_code: Some("US".to_string()),
            user_country: Some("GB".to_string()),
            vanity_url: Some("vanity".to_string()),
            parental_settings: Some(parental.encode_to_vec()),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientLogOnResponse, body);

        let callback = LoggedOnCallback::from_packet(&packet).expect("the logon response decodes");

        assert_eq!(Some("example.com"), callback.email_domain());
        assert_eq!(Some(&[1u8, 2, 3][..]), callback.steam2_ticket());
        assert_eq!(Some("US"), callback.ip_country_code());
        assert_eq!(Some("GB"), callback.user_country_code());
        assert_eq!(Some("vanity"), callback.vanity_url());
        assert_eq!(
            Some(1234),
            callback
                .parental_settings()
                .and_then(|settings| settings.steamid)
        );
    }

    #[test]
    fn account_callbacks_truncate_oversized_strings() {
        let body = CMsgClientAccountInfo {
            persona_name: Some("p".repeat(MAX_PERSONA_NAME_LEN + 50)),
            ip_country: Some("c".repeat(MAX_COUNTRY_CODE_LEN + 10)),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientAccountInfo, body);
        let callback = AccountInfoCallback::from_packet(&packet).expect("the account info decodes");
        assert_eq!(MAX_PERSONA_NAME_LEN, callback.persona_name().unwrap().len());
        assert_eq!(MAX_COUNTRY_CODE_LEN, callback.country().len());

        let body = CMsgClientEmailAddrInfo {
            email_address: Some("a".repeat(MAX_EMAIL_ADDRESS_LEN + 50)),
            email_is_validated: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientEmailAddrInfo, body);
        let callback = EmailAddrInfoCallback::from_packet(&packet).expect("the email info decodes");
        assert_eq!(MAX_EMAIL_ADDRESS_LEN, callback.email_address().len());
        assert!(callback.is_validated());

        let body = CMsgClientRequestWebApiAuthenticateUserNonceResponse {
            eresult: Some(1),
            webapi_authenticate_user_nonce: Some("n".repeat(MAX_WEBAPI_NONCE_LEN + 50)),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientRequestWebAPIAuthenticateUserNonceResponse, body);
        let callback =
            WebAPIUserNonceCallback::from_packet(&packet).expect("the nonce response decodes");
        assert_eq!(MAX_WEBAPI_NONCE_LEN, callback.nonce().len());

        let body = CMsgClientVanityUrlChangedNotification {
            vanity_url: Some("v".repeat(MAX_VANITY_URL_LEN + 50)),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientVanityURLChangedNotification, body);
        let callback =
            VanityURLChangedCallback::from_packet(&packet).expect("the vanity url decodes");
        assert_eq!(MAX_VANITY_URL_LEN, callback.vanity_url().len());
    }

    #[test]
    fn normal_account_callbacks_are_unchanged() {
        let body = CMsgClientAccountInfo {
            persona_name: Some("Alice".to_string()),
            ip_country: Some("US".to_string()),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientAccountInfo, body);
        let callback = AccountInfoCallback::from_packet(&packet).expect("the account info decodes");
        assert_eq!(Some("Alice"), callback.persona_name());
        assert_eq!("US", callback.country());

        let body = CMsgClientEmailAddrInfo {
            email_address: Some("alice@example.com".to_string()),
            email_is_validated: Some(false),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientEmailAddrInfo, body);
        let callback = EmailAddrInfoCallback::from_packet(&packet).expect("the email info decodes");
        assert_eq!("alice@example.com", callback.email_address());
        assert!(!callback.is_validated());

        let body = CMsgClientRequestWebApiAuthenticateUserNonceResponse {
            eresult: Some(1),
            webapi_authenticate_user_nonce: Some("nonce".to_string()),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientRequestWebAPIAuthenticateUserNonceResponse, body);
        let callback =
            WebAPIUserNonceCallback::from_packet(&packet).expect("the nonce response decodes");
        assert_eq!("nonce", callback.nonce());

        let body = CMsgClientVanityUrlChangedNotification {
            vanity_url: Some("vanity".to_string()),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientVanityURLChangedNotification, body);
        let callback =
            VanityURLChangedCallback::from_packet(&packet).expect("the vanity url decodes");
        assert_eq!("vanity", callback.vanity_url());
    }

    #[test]
    fn marketing_messages_are_capped_with_bounded_urls() {
        let mut msg =
            ClientMsg::<MsgClientMarketingMessageUpdate2>::new(EMsg::ClientMarketingMessageUpdate2);
        msg.body.marketing_message_update_time = 123;
        msg.body.count = MAX_MARKETING_MESSAGES as u32 + 10;
        for index in 0..(MAX_MARKETING_MESSAGES as u32 + 10) {
            let url = "u".repeat(MAX_MARKETING_URL_LEN + 50);
            let mut data = Vec::new();
            data.extend_from_slice(&u64::from(index).to_le_bytes());
            data.extend_from_slice(url.as_bytes());
            data.push(0);
            data.extend_from_slice(&0u32.to_le_bytes());
            msg.payload.write_i32((data.len() + 4) as i32);
            msg.payload.write_bytes(&data);
        }
        let packet = PacketClientMsg::new(EMsg::ClientMarketingMessageUpdate2, msg.serialize())
            .expect("the crafted message serializes to a valid packet");

        let callback = MarketingMessageCallback::from_packet(&packet).expect("the message decodes");

        assert_eq!(MAX_MARKETING_MESSAGES, callback.messages().len());
        assert!(callback
            .messages()
            .iter()
            .all(|message| message.url().len() <= MAX_MARKETING_URL_LEN));
        assert_eq!(MAX_MARKETING_URL_LEN, callback.messages()[0].url().len());
        assert_eq!(0, callback.messages()[0].id().value());
    }

    #[test]
    fn normal_marketing_message_is_unchanged() {
        let mut msg =
            ClientMsg::<MsgClientMarketingMessageUpdate2>::new(EMsg::ClientMarketingMessageUpdate2);
        msg.body.marketing_message_update_time = 456;
        msg.body.count = 1;
        let mut data = Vec::new();
        data.extend_from_slice(&42u64.to_le_bytes());
        data.extend_from_slice(b"https://store.steampowered.com/");
        data.push(0);
        data.extend_from_slice(&0u32.to_le_bytes());
        msg.payload.write_i32((data.len() + 4) as i32);
        msg.payload.write_bytes(&data);
        let packet = PacketClientMsg::new(EMsg::ClientMarketingMessageUpdate2, msg.serialize())
            .expect("the crafted message serializes to a valid packet");

        let callback = MarketingMessageCallback::from_packet(&packet).expect("the message decodes");

        assert_eq!(1, callback.messages().len());
        assert_eq!(42, callback.messages()[0].id().value());
        assert_eq!(
            "https://store.steampowered.com/",
            callback.messages()[0].url()
        );
    }

    #[test]
    fn truncate_str_keeps_character_boundaries() {
        let value = "ä".repeat(MAX_VANITY_URL_LEN);
        let truncated = truncate_str(&value, 5);
        assert!(truncated.len() <= 5);
        assert!(value.starts_with(&truncated));
    }
}
