//! Callbacks posted by [`SteamApps`](super::steam_apps::SteamApps).
//!
//! Maps are `BTreeMap`s so iteration order is stable. `ELicenseFlags` is a bit
//! set, but the generated enum can only hold one value, so the raw bits are
//! kept too (see [`License::license_flags_value`]).

use std::any::Any;
use std::collections::BTreeMap;
use std::io::{Cursor, Read};

use chrono::{DateTime, Utc};
use steamkit_protos::steam::{
    c_msg_client_license_list, c_msg_client_pics_product_info_response,
    CMsgClientCheckAppBetaPasswordResponse, CMsgClientGameConnectTokens,
    CMsgClientGetAppOwnershipTicketResponse, CMsgClientGetDepotDecryptionKeyResponse,
    CMsgClientLicenseList, CMsgClientPicsAccessTokenResponse, CMsgClientPicsChangesSinceResponse,
    CMsgClientPicsPrivateBetaResponse, CMsgClientPicsProductInfoResponse,
    CMsgClientPurchaseResponse, CMsgClientRedeemGuestPassResponse,
    CMsgClientRequestFreeLicenseResponse,
};

use crate::base::client_msg::{ClientMsg, ClientMsgProtobuf, IClientMsg};
use crate::base::generated::steam_language::internal::{
    MsgClientGetLegacyGameKeyResponse, MsgClientUpdateGuestPassesList, MsgClientVACBanStatus,
};
use crate::base::generated::steam_language::{
    ELicenseFlags, ELicenseType, EPaymentMethod, EPurchaseResultDetail, EResult,
};
use crate::base::msg_base::MsgBase;
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamResult;
use crate::steam::steam_client::callback_mgr::callback_msg::{CallbackMsg, CallbackMsgBase};
use crate::types::job_id::JobID;
use crate::types::key_value::KeyValue;

/// What an absent `eresult` field defaults to in the Steam protocol.
const ERESULT_DEFAULT: i32 = 2;

/// The most entries a callback copies from one peer-supplied list. Steam may
/// send a whole catalog in one response, so this matches the PICS product
/// budget (and the job manager's result cap); longer lists are truncated, and
/// the PICS callbacks flag the truncation.
pub(crate) const MAX_PICS_ENTRIES_PER_RESPONSE: usize =
    super::steam_apps::MAX_PICS_PRODUCTS_PER_REQUEST;

/// Whether a peer-supplied PICS list is longer than
/// `MAX_PICS_ENTRIES_PER_RESPONSE` and gets truncated.
fn pics_list_truncated(len: usize) -> bool {
    len > MAX_PICS_ENTRIES_PER_RESPONSE
}

/// Per-product fixed bookkeeping charged by the byte estimate, covering the
/// `BTreeMap` node and allocator slack around the inline product info.
const PICS_PRODUCT_ENTRY_OVERHEAD: usize = 64;
const MAX_LICENSE_LIST_ENTRIES: usize = 4096;
const MAX_FREE_LICENSE_ENTRIES: usize = 1024;

/// The most beta-password entries a callback copies from one response. Steam
/// returns a few branches per app, so this is far beyond any real response
/// and bounds the callback even when every field is at its cap.
const MAX_BETA_PASSWORD_ENTRIES: usize = 1024;

/// The longest beta branch name kept, in UTF-8 bytes.
const MAX_BETA_NAME_LEN: usize = 256;

/// The most decoded key material kept per beta branch, in bytes; the hex
/// text is capped at twice this before decoding.
const MAX_BETA_PASSWORD_LEN: usize = 4096;

/// The heap charge for one child slot of a decoded `KeyValue` node: the
/// inline node plus allocator size-class slack once the child `Vec` has been
/// trimmed by [`shrink_key_value_tree`]. Charging a single node slot per
/// child, as the original estimate did, under-counted real retained memory
/// roughly 2-4x because of `Vec` growth slack and allocator rounding.
const KEY_VALUE_NODE_CHARGE: usize = 2 * std::mem::size_of::<KeyValue>();

/// The least a non-empty decoded string is charged: twice its length covers
/// `String` growth slack (the text reader pushes tokens one byte at a time)
/// and the minimum allocation size class.
const KEY_VALUE_STRING_MIN_BYTES: usize = 24;

/// The most game connect tokens a callback carries, and the largest token it
/// keeps: the same bounds the auth ticket handler applies to its own cache.
const MAX_GAME_CONNECT_TOKENS: usize = 64;
const MAX_GAME_CONNECT_TOKEN_LEN: usize = 1024;

/// Protocol-sized limits for fixed binary fields: a depot decryption key is
/// 32 bytes, an app ownership ticket is a small signed blob and a PICS sha
/// hash is 20 or 40 bytes.
const MAX_DEPOT_KEY_LEN: usize = 32;
const MAX_APP_OWNERSHIP_TICKET_LEN: usize = 1024;
const MAX_PICS_SHA_LEN: usize = 64;

/// The longest bare `host[:port]` a PICS response may name.
const MAX_HTTP_HOST_LEN: usize = 256;

/// The longest country code kept on a license.
const MAX_COUNTRY_CODE_LEN: usize = 32;

/// The most estimated decoded bytes a legacy KeyValue callback retains;
/// larger trees are dropped to an empty tree and logged.
const MAX_CALLBACK_KEY_VALUE_DECODED_BYTES: usize = 4 * 1024 * 1024;

/// Conservative decoded estimate charged per wire byte of a PICS product
/// buffer before decoding. The smallest binary entry is three wire bytes (a
/// type byte, an empty NUL-terminated name and an empty value or End) and is
/// charged one [`KEY_VALUE_NODE_CHARGE`] slot; the smallest text entry is
/// four wire bytes (`k v\n`) charged one node slot plus two minimum string
/// charges (192 bytes on 64-bit). Both amplify 48x. The text reader adds up
/// to 8x more transiently (the input copy, a decoded UTF-8 string up to 3x,
/// and the `Vec<char>` at 4 bytes per character), so bounding the input by
/// the remaining budget divided by 48 + 8 keeps decode-time and retained
/// estimates within budget. The legacy KeyValue callback decoders use the
/// same guard to derive their pre-decode wire limit.
const PICS_KEY_VALUE_WIRE_GUARD: usize = 56;

/// The most raw bytes of a peer-supplied legacy KeyValue blob (purchase
/// receipt, private-beta depot section or guest-pass payload) handed to a
/// decoder. Binary KeyValue entries are only a few wire bytes but become
/// ~72-byte nodes plus heap strings, and text entries amplify similarly, so a
/// blob longer than the decoded budget divided by [`PICS_KEY_VALUE_WIRE_GUARD`]
/// could transiently allocate far past the budget before the post-decode
/// check runs. Longer blobs are skipped without decoding. Deriving the limit
/// from the budget and the guard keeps it consistent if either changes.
const MAX_CALLBACK_KEY_VALUE_WIRE_BYTES: usize =
    MAX_CALLBACK_KEY_VALUE_DECODED_BYTES / PICS_KEY_VALUE_WIRE_GUARD;

/// Copies at most `max` bytes of a peer-supplied field.
fn copy_bounded(bytes: &[u8], max: usize) -> Vec<u8> {
    bytes.get(..max).unwrap_or(bytes).to_vec()
}

/// Truncates a peer-supplied string to at most `max_bytes` bytes on a UTF-8
/// character boundary.
fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }

    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }

    &value[..end]
}

/// Bounds peer-supplied hex text to the encoded size of
/// [`MAX_BETA_PASSWORD_LEN`]. An over-long value is cut on a character
/// boundary and then to an even number of characters, so a valid long hex
/// password still decodes (truncated) instead of failing the whole response.
fn bounded_beta_password_hex(hex: Option<&str>) -> Option<&str> {
    let hex = hex?;
    let max_bytes = MAX_BETA_PASSWORD_LEN.saturating_mul(2);
    if hex.len() <= max_bytes {
        return Some(hex);
    }

    let mut end = max_bytes;
    while !hex.is_char_boundary(end) {
        end -= 1;
    }

    let mut bounded = &hex[..end];
    while bounded.len() % 2 != 0 {
        let Some(last) = bounded.chars().next_back() else {
            break;
        };
        bounded = &bounded[..bounded.len() - last.len_utf8()];
    }

    Some(bounded)
}

/// Converts an optional `eresult` into an [`EResult`].
fn eresult_from_i32(value: Option<i32>) -> EResult {
    EResult::from_value(value.unwrap_or(ERESULT_DEFAULT)).unwrap_or(EResult::Invalid)
}

/// Converts an optional `eresult` into an [`EResult`].
fn eresult_from_u32(value: Option<u32>) -> EResult {
    EResult::from_value(value.unwrap_or(ERESULT_DEFAULT as u32) as i32).unwrap_or(EResult::Invalid)
}

/// Converts a Unix timestamp to a UTC date time.
fn date_time_from_unix_time(seconds: u64) -> DateTime<Utc> {
    match crate::util::date_utils::DateUtils::date_time_from_unix_time(seconds) {
        Ok(time) => DateTime::<Utc>::from(time),
        Err(_) => DateTime::<Utc>::from(std::time::UNIX_EPOCH),
    }
}

/// A [`Read`] adapter over the payload of a client message.
///
/// It hands out one byte per call on purpose: the binary [`KeyValue`] reader
/// buffers 4 KiB at a time, which would move the payload position way past the
/// entry it parsed and break every entry after the first.
struct PayloadReader<'a> {
    payload: &'a mut MsgBase,
}

impl Read for PayloadReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let start = (self.payload.position as usize).min(self.payload.payload.len());
        if start >= self.payload.payload.len() {
            return Ok(0);
        }

        buf[0] = self.payload.payload[start];
        self.payload.position += 1;
        Ok(1)
    }
}

/// Posted during logon with the account's licenses, and again whenever the
/// license list changes (a purchase, a redeemed key, a refund, ...).
#[derive(Clone, Debug)]
pub struct LicenseListCallback {
    base: CallbackMsgBase,
    result: EResult,
    license_list: Vec<License>,
}

impl LicenseListCallback {
    /// Builds the callback from a received `ClientLicenseList` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let license_list = ClientMsgProtobuf::<CMsgClientLicenseList>::from_packet(packet_msg)?;
        let body = license_list.body();

        let licenses = body
            .licenses
            .iter()
            .take(MAX_LICENSE_LIST_ENTRIES)
            .map(License::from_proto)
            .collect();

        Ok(Self {
            base: CallbackMsgBase::new(),
            result: eresult_from_i32(body.eresult),
            license_list: licenses,
        })
    }

    /// The result of the message.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The license list.
    pub fn license_list(&self) -> &[License] {
        &self.license_list
    }
}

impl CallbackMsg for LicenseListCallback {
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

/// A granted license (steam3 subscription) for one or more games.
#[derive(Clone, Debug)]
pub struct License {
    package_id: u32,
    last_change_number: i32,
    time_created: DateTime<Utc>,
    time_next_process: DateTime<Utc>,
    minute_limit: i32,
    minutes_used: i32,
    payment_method: EPaymentMethod,
    payment_method_value: u32,
    license_flags: ELicenseFlags,
    license_flags_value: u32,
    purchase_country_code: String,
    license_type: ELicenseType,
    territory_code: i32,
    owner_account_id: u32,
    access_token: u64,
    master_package_id: u32,
}

impl License {
    /// Builds a license from its protobuf form.
    fn from_proto(license: &c_msg_client_license_list::License) -> Self {
        let payment_method_value = license.payment_method.unwrap_or_default();
        let license_flags_value = license.flags.unwrap_or_default();

        Self {
            package_id: license.package_id.unwrap_or_default(),
            last_change_number: license.change_number.unwrap_or_default(),
            time_created: date_time_from_unix_time(u64::from(
                license.time_created.unwrap_or_default(),
            )),
            time_next_process: date_time_from_unix_time(u64::from(
                license.time_next_process.unwrap_or_default(),
            )),
            minute_limit: license.minute_limit.unwrap_or_default(),
            minutes_used: license.minutes_used.unwrap_or_default(),
            payment_method: EPaymentMethod::from_value(payment_method_value as i32)
                .unwrap_or(EPaymentMethod::None),
            payment_method_value,
            license_flags: ELicenseFlags::from_value(license_flags_value as i32)
                .unwrap_or(ELicenseFlags::None),
            license_flags_value,
            purchase_country_code: license
                .purchase_country_code
                .as_deref()
                .map(|code| code.chars().take(MAX_COUNTRY_CODE_LEN).collect())
                .unwrap_or_default(),
            license_type: ELicenseType::from_value(license.license_type.unwrap_or_default() as i32)
                .unwrap_or(ELicenseType::NoLicense),
            territory_code: license.territory_code.unwrap_or_default(),
            owner_account_id: license.owner_id.unwrap_or_default(),
            access_token: license.access_token.unwrap_or_default(),
            master_package_id: license.master_package_id.unwrap_or_default(),
        }
    }

    /// The package ID used to identify the license.
    pub fn package_id(&self) -> u32 {
        self.package_id
    }

    /// The last change number for this license.
    pub fn last_change_number(&self) -> i32 {
        self.last_change_number
    }

    /// The time the license was created.
    pub fn time_created(&self) -> DateTime<Utc> {
        self.time_created
    }

    /// The next process time for the license.
    pub fn time_next_process(&self) -> DateTime<Utc> {
        self.time_next_process
    }

    /// The minute limit of the license.
    pub fn minute_limit(&self) -> i32 {
        self.minute_limit
    }

    /// The minutes used of the license.
    pub fn minutes_used(&self) -> i32 {
        self.minutes_used
    }

    /// The payment method used when the license was created.
    pub fn payment_method(&self) -> EPaymentMethod {
        self.payment_method
    }

    /// The raw value of the payment method.
    pub fn payment_method_value(&self) -> u32 {
        self.payment_method_value
    }

    /// The license flags.
    pub fn license_flags(&self) -> ELicenseFlags {
        self.license_flags
    }

    /// The raw bits of the license flags.
    pub fn license_flags_value(&self) -> u32 {
        self.license_flags_value
    }

    /// The two letter country code where the license was purchased.
    pub fn purchase_country_code(&self) -> &str {
        &self.purchase_country_code
    }

    /// The type of the license.
    pub fn license_type(&self) -> ELicenseType {
        self.license_type
    }

    /// The territory code of the license.
    pub fn territory_code(&self) -> i32 {
        self.territory_code
    }

    /// The owner account id of the license.
    pub fn owner_account_id(&self) -> u32 {
        self.owner_account_id
    }

    /// The PICS access token for this package.
    pub fn access_token(&self) -> u64 {
        self.access_token
    }

    /// The master package id.
    pub fn master_package_id(&self) -> u32 {
        self.master_package_id
    }
}

/// This callback is received in response to requesting a free license.
#[derive(Clone, Debug)]
pub struct FreeLicenseCallback {
    base: CallbackMsgBase,
    result: EResult,
    granted_apps: Vec<u32>,
    granted_packages: Vec<u32>,
}

impl FreeLicenseCallback {
    /// Builds the callback from a received `ClientRequestFreeLicenseResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let granted =
            ClientMsgProtobuf::<CMsgClientRequestFreeLicenseResponse>::from_packet(packet_msg)?;
        let body = granted.body();

        Ok(Self {
            base: CallbackMsgBase::with_job_id(granted.target_job_id()),
            result: eresult_from_u32(body.eresult),
            granted_apps: body
                .granted_appids
                .iter()
                .take(MAX_FREE_LICENSE_ENTRIES)
                .copied()
                .collect(),
            granted_packages: body
                .granted_packageids
                .iter()
                .take(MAX_FREE_LICENSE_ENTRIES)
                .copied()
                .collect(),
        })
    }

    /// The result of the message.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The list of granted apps.
    pub fn granted_apps(&self) -> &[u32] {
        &self.granted_apps
    }

    /// The list of granted packages.
    pub fn granted_packages(&self) -> &[u32] {
        &self.granted_packages
    }
}

impl CallbackMsg for FreeLicenseCallback {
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
/// This callback is received in response to requesting an app ownership ticket.
#[derive(Clone, Debug)]
pub struct AppOwnershipTicketCallback {
    base: CallbackMsgBase,
    result: EResult,
    app_id: u32,
    ticket: Vec<u8>,
}

impl AppOwnershipTicketCallback {
    /// Builds the callback from a received `ClientGetAppOwnershipTicketResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientGetAppOwnershipTicketResponse>::from_packet(packet_msg)?;
        let body = response.body();

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            result: eresult_from_u32(body.eresult),
            app_id: body.app_id.unwrap_or_default(),
            ticket: copy_bounded(
                body.ticket.as_deref().unwrap_or_default(),
                MAX_APP_OWNERSHIP_TICKET_LEN,
            ),
        })
    }

    /// The result of requesting the ticket.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The app id this ticket is for.
    pub fn app_id(&self) -> u32 {
        self.app_id
    }

    /// The ticket data.
    pub fn ticket(&self) -> &[u8] {
        &self.ticket
    }
}

impl CallbackMsg for AppOwnershipTicketCallback {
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

/// This callback is received in response to requesting a depot decryption key.
#[derive(Clone, Debug)]
pub struct DepotKeyCallback {
    base: CallbackMsgBase,
    result: EResult,
    depot_id: u32,
    depot_key: Vec<u8>,
}

impl DepotKeyCallback {
    /// Builds the callback from a received `ClientGetDepotDecryptionKeyResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientGetDepotDecryptionKeyResponse>::from_packet(packet_msg)?;
        let body = response.body();

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            result: eresult_from_i32(body.eresult),
            depot_id: body.depot_id.unwrap_or_default(),
            depot_key: copy_bounded(
                body.depot_encryption_key.as_deref().unwrap_or_default(),
                MAX_DEPOT_KEY_LEN,
            ),
        })
    }

    /// The result of requesting this encryption key.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The depot id this encryption key is for.
    pub fn depot_id(&self) -> u32 {
        self.depot_id
    }

    /// The encryption key for this depot.
    pub fn depot_key(&self) -> &[u8] {
        &self.depot_key
    }
}

impl CallbackMsg for DepotKeyCallback {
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

/// Decodes bytes as ASCII; anything above `0x7F` becomes `?`.
fn ascii_decode(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| if *byte < 0x80 { *byte as char } else { '?' })
        .collect()
}

/// This callback is received in response to requesting a legacy game key.
#[derive(Clone, Debug)]
pub struct LegacyGameKeyCallback {
    base: CallbackMsgBase,
    result: EResult,
    app_id: u32,
    key: Option<String>,
}

impl LegacyGameKeyCallback {
    /// Builds the callback from a received `ClientGetLegacyGameKeyResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response = ClientMsg::<MsgClientGetLegacyGameKeyResponse>::from_packet(packet_msg)?;
        let body = response.body();

        let key = if body.length > 0 {
            let payload = response.payload().to_bytes();
            let length = (body.length as usize).saturating_sub(1).min(payload.len());
            Some(ascii_decode(&payload[..length]))
        } else {
            None
        };

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            result: body.result,
            app_id: body.app_id,
            key,
        })
    }

    /// The result of requesting this game key.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The app id that this game key is for.
    pub fn app_id(&self) -> u32 {
        self.app_id
    }

    /// The game key.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }
}

impl CallbackMsg for LegacyGameKeyCallback {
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

/// This callback is fired when the client receives a list of game connect tokens.
#[derive(Clone, Debug)]
pub struct GameConnectTokensCallback {
    base: CallbackMsgBase,
    tokens_to_keep: u32,
    tokens: Vec<Vec<u8>>,
}

impl GameConnectTokensCallback {
    /// Builds the callback from a received `ClientGameConnectTokens` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let tokens = ClientMsgProtobuf::<CMsgClientGameConnectTokens>::from_packet(packet_msg)?;
        let body = tokens.body();

        Ok(Self {
            base: CallbackMsgBase::new(),
            tokens_to_keep: body.max_tokens_to_keep.unwrap_or_default(),
            tokens: bounded_game_connect_tokens(&body.tokens),
        })
    }

    /// The count of tokens to keep.
    pub fn tokens_to_keep(&self) -> u32 {
        self.tokens_to_keep
    }

    /// The list of tokens.
    pub fn tokens(&self) -> &[Vec<u8>] {
        &self.tokens
    }
}

/// Keeps the newest at most [`MAX_GAME_CONNECT_TOKENS`] tokens that are no
/// larger than [`MAX_GAME_CONNECT_TOKEN_LEN`], dropping oversized ones.
fn bounded_game_connect_tokens(tokens: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut kept: Vec<Vec<u8>> = tokens
        .iter()
        .rev()
        .filter(|token| token.len() <= MAX_GAME_CONNECT_TOKEN_LEN)
        .take(MAX_GAME_CONNECT_TOKENS)
        .cloned()
        .collect();
    kept.reverse();
    kept
}

impl CallbackMsg for GameConnectTokensCallback {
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

/// This callback is fired when the client receives its VAC banned status.
#[derive(Clone, Debug)]
pub struct VACStatusCallback {
    base: CallbackMsgBase,
    banned_apps: Vec<u32>,
}

impl VACStatusCallback {
    /// Builds the callback from a received `ClientVACBanStatus` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let vac_status = ClientMsg::<MsgClientVACBanStatus>::from_packet(packet_msg)?;

        Ok(Self {
            base: CallbackMsgBase::new(),
            banned_apps: parse_vac_bans(vac_status.body().num_bans, vac_status.payload())?,
        })
    }

    /// The list of VAC banned apps the client is banned from.
    pub fn banned_apps(&self) -> &[u32] {
        &self.banned_apps
    }
}

/// Reads the VAC-banned app ids. The count is peer-supplied, so the
/// reservation is bounded by what the payload can actually hold.
fn parse_vac_bans(num_bans: u32, payload: &MsgBase) -> SteamResult<Vec<u32>> {
    let mut reader = payload.reader();
    let mut banned_apps = Vec::with_capacity((num_bans as usize).min(reader.remaining() / 4));

    for _ in 0..num_bans {
        banned_apps.push(reader.read_u32()?);
    }

    Ok(banned_apps)
}

impl CallbackMsg for VACStatusCallback {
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

/// Posted when PICS returns access tokens for a list of app and package ids.
#[derive(Clone, Debug)]
pub struct PICSTokensCallback {
    base: CallbackMsgBase,
    package_tokens_denied: Vec<u32>,
    app_tokens_denied: Vec<u32>,
    package_tokens: BTreeMap<u32, u64>,
    app_tokens: BTreeMap<u32, u64>,
    truncated: bool,
}

impl PICSTokensCallback {
    /// Builds the callback from a received `ClientPICSAccessTokenResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientPicsAccessTokenResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let truncated = pics_list_truncated(body.package_access_tokens.len())
            || pics_list_truncated(body.app_access_tokens.len())
            || pics_list_truncated(body.package_denied_tokens.len())
            || pics_list_truncated(body.app_denied_tokens.len());

        let mut package_tokens = BTreeMap::new();
        for token in body
            .package_access_tokens
            .iter()
            .take(MAX_PICS_ENTRIES_PER_RESPONSE)
        {
            package_tokens.insert(
                token.packageid.unwrap_or_default(),
                token.access_token.unwrap_or_default(),
            );
        }

        let mut app_tokens = BTreeMap::new();
        for token in body
            .app_access_tokens
            .iter()
            .take(MAX_PICS_ENTRIES_PER_RESPONSE)
        {
            app_tokens.insert(
                token.appid.unwrap_or_default(),
                token.access_token.unwrap_or_default(),
            );
        }

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            package_tokens_denied: body
                .package_denied_tokens
                .iter()
                .take(MAX_PICS_ENTRIES_PER_RESPONSE)
                .copied()
                .collect(),
            app_tokens_denied: body
                .app_denied_tokens
                .iter()
                .take(MAX_PICS_ENTRIES_PER_RESPONSE)
                .copied()
                .collect(),
            package_tokens,
            app_tokens,
            truncated,
        })
    }

    /// Whether the peer sent more entries than the callback retains; each
    /// list and map keeps at most `MAX_PICS_ENTRIES_PER_RESPONSE` entries.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// The list of denied package tokens.
    pub fn package_tokens_denied(&self) -> &[u32] {
        &self.package_tokens_denied
    }

    /// The list of denied app tokens.
    pub fn app_tokens_denied(&self) -> &[u32] {
        &self.app_tokens_denied
    }

    /// The requested package tokens.
    pub fn package_tokens(&self) -> &BTreeMap<u32, u64> {
        &self.package_tokens
    }

    /// The requested app tokens.
    pub fn app_tokens(&self) -> &BTreeMap<u32, u64> {
        &self.app_tokens
    }
}

impl CallbackMsg for PICSTokensCallback {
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
/// Posted when PICS returns the changes since a given change number.
#[derive(Clone, Debug)]
pub struct PICSChangesCallback {
    base: CallbackMsgBase,
    last_change_number: u32,
    current_change_number: u32,
    requires_full_update: bool,
    requires_full_app_update: bool,
    requires_full_package_update: bool,
    package_changes: BTreeMap<u32, PICSChangeData>,
    app_changes: BTreeMap<u32, PICSChangeData>,
    truncated: bool,
}

impl PICSChangesCallback {
    /// Builds the callback from a received `ClientPICSChangesSinceResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientPicsChangesSinceResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let truncated = pics_list_truncated(body.package_changes.len())
            || pics_list_truncated(body.app_changes.len());

        let mut package_changes = BTreeMap::new();
        for change in body
            .package_changes
            .iter()
            .take(MAX_PICS_ENTRIES_PER_RESPONSE)
        {
            package_changes.insert(
                change.packageid.unwrap_or_default(),
                PICSChangeData::new(
                    change.packageid.unwrap_or_default(),
                    change.change_number.unwrap_or_default(),
                    change.needs_token.unwrap_or_default(),
                ),
            );
        }

        let mut app_changes = BTreeMap::new();
        for change in body.app_changes.iter().take(MAX_PICS_ENTRIES_PER_RESPONSE) {
            app_changes.insert(
                change.appid.unwrap_or_default(),
                PICSChangeData::new(
                    change.appid.unwrap_or_default(),
                    change.change_number.unwrap_or_default(),
                    change.needs_token.unwrap_or_default(),
                ),
            );
        }

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            last_change_number: body.since_change_number.unwrap_or_default(),
            current_change_number: body.current_change_number.unwrap_or_default(),
            requires_full_update: body.force_full_update.unwrap_or_default(),
            requires_full_app_update: body.force_full_app_update.unwrap_or_default(),
            requires_full_package_update: body.force_full_package_update.unwrap_or_default(),
            package_changes,
            app_changes,
            truncated,
        })
    }

    /// Whether the peer sent more entries than the callback retains; each map
    /// keeps at most `MAX_PICS_ENTRIES_PER_RESPONSE` entries.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// The change number that was supplied with the request.
    pub fn last_change_number(&self) -> u32 {
        self.last_change_number
    }

    /// The current change number.
    pub fn current_change_number(&self) -> u32 {
        self.current_change_number
    }

    /// Whether this update requires a full update of the information.
    pub fn requires_full_update(&self) -> bool {
        self.requires_full_update
    }

    /// Whether this update requires a full update of the app information.
    pub fn requires_full_app_update(&self) -> bool {
        self.requires_full_app_update
    }

    /// Whether this update requires a full update of the package information.
    pub fn requires_full_package_update(&self) -> bool {
        self.requires_full_package_update
    }

    /// The package changes.
    pub fn package_changes(&self) -> &BTreeMap<u32, PICSChangeData> {
        &self.package_changes
    }

    /// The app changes.
    pub fn app_changes(&self) -> &BTreeMap<u32, PICSChangeData> {
        &self.app_changes
    }
}

impl CallbackMsg for PICSChangesCallback {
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

/// The change data of a single app or package.
#[derive(Clone, Copy, Debug)]
pub struct PICSChangeData {
    id: u32,
    change_number: u32,
    needs_token: bool,
}

impl PICSChangeData {
    /// Creates a change data entry.
    fn new(id: u32, change_number: u32, needs_token: bool) -> Self {
        Self {
            id,
            change_number,
            needs_token,
        }
    }

    /// The app or package id this change data represents.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The current change number of this app or package.
    pub fn change_number(&self) -> u32 {
        self.change_number
    }

    /// Whether an access token is needed for this request.
    pub fn needs_token(&self) -> bool {
        self.needs_token
    }
}

/// Posted when PICS returns requested product information.
#[derive(Clone, Debug)]
pub struct PICSProductInfoCallback {
    base: CallbackMsgBase,
    meta_data_only: bool,
    response_pending: bool,
    unknown_packages: Vec<u32>,
    unknown_apps: Vec<u32>,
    apps: BTreeMap<u32, PICSProductInfo>,
    packages: BTreeMap<u32, PICSProductInfo>,
    retained_bytes: usize,
    truncated: bool,
}

impl PICSProductInfoCallback {
    /// Builds the callback from a received `ClientPICSProductInfoResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        Self::from_packet_with_budget(packet_msg, super::steam_apps::MAX_PICS_BYTES_PER_REQUEST)
    }

    /// Builds the callback, decoding no more product data than fits in
    /// `remaining_budget` bytes (the in-flight request's remaining PICS byte
    /// budget). Buffers that cannot fit are not handed to the decoder, and
    /// once an entry would exceed the budget the remaining entries are
    /// skipped; both cut the response short and set `is_truncated()`, which
    /// fails the request with `SteamError::Malformed`.
    pub(crate) fn from_packet_with_budget(
        packet_msg: &dyn IPacketMsg,
        remaining_budget: usize,
    ) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientPicsProductInfoResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let mut truncated = pics_list_truncated(body.packages.len())
            || pics_list_truncated(body.apps.len())
            || pics_list_truncated(body.unknown_packageids.len())
            || pics_list_truncated(body.unknown_appids.len());

        let http_host = body
            .http_host
            .as_deref()
            .filter(|host| host.len() <= MAX_HTTP_HOST_LEN)
            .unwrap_or_default()
            .to_string();
        let http_min_size = body.http_min_size.unwrap_or_default();
        let meta_data_only = body.meta_data_only.unwrap_or_default();

        let unknown_packages: Vec<u32> = body
            .unknown_packageids
            .iter()
            .take(MAX_PICS_ENTRIES_PER_RESPONSE)
            .copied()
            .collect();
        let unknown_apps: Vec<u32> = body
            .unknown_appids
            .iter()
            .take(MAX_PICS_ENTRIES_PER_RESPONSE)
            .copied()
            .collect();

        // Charge the callback itself and the full capacity of the unknown-id
        // lists before decoding any product: a response with no products and
        // full unknown-id lists must not be nearly free against the budget.
        let fixed_bytes = std::mem::size_of::<Self>().saturating_add(
            unknown_packages
                .capacity()
                .saturating_add(unknown_apps.capacity())
                .saturating_mul(std::mem::size_of::<u32>()),
        );
        let mut charged = fixed_bytes;
        let mut over_budget = charged > remaining_budget;

        let mut packages = BTreeMap::new();
        for package in body.packages.iter().take(MAX_PICS_ENTRIES_PER_RESPONSE) {
            if over_budget {
                truncated = true;
                break;
            }

            let available = remaining_budget.saturating_sub(charged);
            let Some(info) =
                PICSProductInfo::from_package_within_budget(package, meta_data_only, available)
            else {
                truncated = true;
                over_budget = true;
                break;
            };

            charged = charged.saturating_add(info.retained_bytes());
            packages.insert(package.packageid.unwrap_or_default(), info);
        }

        let mut apps = BTreeMap::new();
        for app in body.apps.iter().take(MAX_PICS_ENTRIES_PER_RESPONSE) {
            if over_budget {
                truncated = true;
                break;
            }

            let available = remaining_budget.saturating_sub(charged);
            let Some(info) = PICSProductInfo::from_app_within_budget(
                app,
                &http_host,
                http_min_size,
                meta_data_only,
                available,
            ) else {
                truncated = true;
                break;
            };

            charged = charged.saturating_add(info.retained_bytes());
            apps.insert(app.appid.unwrap_or_default(), info);
        }

        let retained_bytes = packages
            .values()
            .chain(apps.values())
            .map(PICSProductInfo::retained_bytes)
            .fold(fixed_bytes, |total, bytes| total.saturating_add(bytes));

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            meta_data_only,
            response_pending: body.response_pending.unwrap_or_default(),
            unknown_packages,
            unknown_apps,
            apps,
            packages,
            retained_bytes,
            truncated,
        })
    }

    /// Whether the peer sent more entries than the callback retains, or the
    /// response was cut short to stay within the request's byte budget; each
    /// list and map keeps at most `MAX_PICS_ENTRIES_PER_RESPONSE` entries. A
    /// truncated product info response fails the request with
    /// `SteamError::Malformed`.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// The estimated bytes of decoded product data this callback retains
    /// (including its own fixed size and the unknown-id list capacities), used
    /// by the PICS handler to bound what a request accumulates across all of
    /// its responses.
    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Whether this response contains only product metadata.
    pub fn meta_data_only(&self) -> bool {
        self.meta_data_only
    }

    /// Whether there are more product information responses pending.
    pub fn response_pending(&self) -> bool {
        self.response_pending
    }

    /// The list of unknown package ids.
    pub fn unknown_packages(&self) -> &[u32] {
        &self.unknown_packages
    }

    /// The list of unknown app ids.
    pub fn unknown_apps(&self) -> &[u32] {
        &self.unknown_apps
    }

    /// The requested app info.
    pub fn apps(&self) -> &BTreeMap<u32, PICSProductInfo> {
        &self.apps
    }

    /// The requested package info.
    pub fn packages(&self) -> &BTreeMap<u32, PICSProductInfo> {
        &self.packages
    }
}

impl CallbackMsg for PICSProductInfoCallback {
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

/// The information of a single app or package.
#[derive(Clone, Debug)]
pub struct PICSProductInfo {
    id: u32,
    change_number: u32,
    missing_token: bool,
    sha_hash: Option<Vec<u8>>,
    key_values: KeyValue,
    only_public: bool,
    use_http: bool,
    http_host: String,
}

impl PICSProductInfo {
    /// The fixed bytes this product info retains before its `KeyValue` tree:
    /// its inline size, `BTreeMap`/allocator overhead, sha hash and HTTP host.
    fn fixed_retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(PICS_PRODUCT_ENTRY_OVERHEAD)
            .saturating_add(self.sha_hash.as_ref().map_or(0, Vec::len))
            .saturating_add(self.http_host.len())
    }

    /// Like [`Self::from_app`], but returns `None` without decoding when the
    /// entry's buffer could exceed `remaining` bytes of decoded estimate.
    fn from_app_within_budget(
        app_info: &c_msg_client_pics_product_info_response::AppInfo,
        http_host: &str,
        http_min_size: u32,
        meta_data_only: bool,
        remaining: usize,
    ) -> Option<Self> {
        let fixed = std::mem::size_of::<Self>()
            .saturating_add(PICS_PRODUCT_ENTRY_OVERHEAD)
            .saturating_add(
                app_info
                    .sha
                    .as_deref()
                    .map_or(0, |sha| sha.len().min(MAX_PICS_SHA_LEN)),
            )
            .saturating_add(http_host.len().min(MAX_HTTP_HOST_LEN));
        let wire_len = app_info.buffer.as_deref().map_or(0, <[u8]>::len);
        if fixed > remaining || !pics_key_value_wire_fits(wire_len, remaining - fixed) {
            return None;
        }

        let info = Self::from_app(app_info, http_host, http_min_size, meta_data_only);
        if info.retained_bytes() > remaining {
            return None;
        }
        Some(info)
    }

    /// Like [`Self::from_package`], but returns `None` without decoding when
    /// the entry's buffer could exceed `remaining` bytes of decoded estimate.
    fn from_package_within_budget(
        package_info: &c_msg_client_pics_product_info_response::PackageInfo,
        meta_data_only: bool,
        remaining: usize,
    ) -> Option<Self> {
        let fixed = std::mem::size_of::<Self>()
            .saturating_add(PICS_PRODUCT_ENTRY_OVERHEAD)
            .saturating_add(
                package_info
                    .sha
                    .as_deref()
                    .map_or(0, |sha| sha.len().min(MAX_PICS_SHA_LEN)),
            );
        // The first four bytes are the binary format field, not key values.
        let wire_len = package_info
            .buffer
            .as_deref()
            .map_or(0, |buffer| buffer.len().saturating_sub(4));
        if fixed > remaining || !pics_key_value_wire_fits(wire_len, remaining - fixed) {
            return None;
        }

        let info = Self::from_package(package_info, meta_data_only);
        if info.retained_bytes() > remaining {
            return None;
        }
        Some(info)
    }

    /// Builds the product info of an app.
    fn from_app(
        app_info: &c_msg_client_pics_product_info_response::AppInfo,
        http_host: &str,
        http_min_size: u32,
        meta_data_only: bool,
    ) -> Self {
        let http_host = if http_host.len() <= MAX_HTTP_HOST_LEN {
            http_host
        } else {
            ""
        };
        let sha_hash = app_info
            .sha
            .as_deref()
            .map(|sha| copy_bounded(sha, MAX_PICS_SHA_LEN));
        let buffer = app_info.buffer.as_deref();

        if buffer.map_or(true, |bytes| bytes.is_empty())
            && !meta_data_only
            && !app_info.missing_token.unwrap_or_default()
        {
            tracing::debug!(
                "Empty PICS app buffer for app {}",
                app_info.appid.unwrap_or_default()
            );
        }

        let key_values = decode_text_key_values(buffer);
        let has_valid_http_uri =
            sha_hash.as_ref().is_some_and(|sha| !sha.is_empty()) && is_valid_http_host(http_host);

        Self {
            id: app_info.appid.unwrap_or_default(),
            change_number: app_info.change_number.unwrap_or_default(),
            missing_token: app_info.missing_token.unwrap_or_default(),
            sha_hash,
            key_values,
            only_public: app_info.only_public.unwrap_or_default(),
            use_http: meta_data_only
                && http_min_size > 0
                && has_valid_http_uri
                && app_info.size.unwrap_or_default() >= http_min_size,
            http_host: http_host.to_string(),
        }
    }

    /// Builds the product info of a package.
    fn from_package(
        package_info: &c_msg_client_pics_product_info_response::PackageInfo,
        meta_data_only: bool,
    ) -> Self {
        let buffer = package_info.buffer.as_deref();

        if buffer.map_or(true, |bytes| bytes.len() < 4)
            && !meta_data_only
            && !package_info.missing_token.unwrap_or_default()
        {
            tracing::debug!(
                "Empty or truncated PICS package buffer for package {}",
                package_info.packageid.unwrap_or_default()
            );
        }

        let key_values = decode_binary_key_values(buffer);

        Self {
            id: package_info.packageid.unwrap_or_default(),
            change_number: package_info.change_number.unwrap_or_default(),
            missing_token: package_info.missing_token.unwrap_or_default(),
            sha_hash: package_info
                .sha
                .as_deref()
                .map(|sha| copy_bounded(sha, MAX_PICS_SHA_LEN)),
            key_values,
            only_public: false,
            use_http: false,
            http_host: String::new(),
        }
    }

    /// Estimates the bytes this product info retains: its inline size, the
    /// `BTreeMap`/allocator overhead, its heap strings and the decoded
    /// key-value tree. Counting decoded nodes (not just the wire buffer) keeps
    /// many tiny entries from undercounting what they actually retain.
    fn retained_bytes(&self) -> usize {
        self.fixed_retained_bytes()
            .saturating_add(key_value_retained_bytes(&self.key_values))
    }

    /// The id of the app or package.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The current change number for the app or package.
    pub fn change_number(&self) -> u32 {
        self.change_number
    }

    /// Whether an access token was required for the request.
    pub fn missing_token(&self) -> bool {
        self.missing_token
    }

    /// The hash of the content.
    pub fn sha_hash(&self) -> Option<&[u8]> {
        self.sha_hash.as_deref()
    }

    /// The key value info.
    pub fn key_values(&self) -> &KeyValue {
        &self.key_values
    }

    /// For an app request, gets whether only the public information was requested.
    pub fn only_public(&self) -> bool {
        self.only_public
    }

    /// Whether HTTP should be used to load the key values data.
    pub fn use_http(&self) -> bool {
        self.use_http
    }

    /// For an app metadata-only request, gets the URI for the HTTP appinfo request.
    pub fn http_uri(&self) -> Option<String> {
        if !self.use_http {
            return None;
        }

        let sha_hash = self.sha_hash.as_ref()?;
        if sha_hash.is_empty() {
            return None;
        }

        Some(format!(
            "http://{}/appinfo/{}/sha/{}.txt.gz",
            self.http_host,
            self.id,
            hex::encode(sha_hash)
        ))
    }
}

/// Trims a decoded `KeyValue` tree to its exact size: `Vec` growth can leave
/// child lists up to twice their length and the text reader leaves token
/// `String`s with similar spare capacity. Reallocating both before measuring
/// keeps the retained tree at or below [`key_value_retained_bytes`].
fn shrink_key_value_tree(node: &mut KeyValue) {
    let name = node.name().map(str::to_owned);
    let value = node.value().map(str::to_owned);
    node.set_name(name);
    node.set_value(value);

    let children = node.children_mut();
    for child in children.iter_mut() {
        shrink_key_value_tree(child);
    }
    children.shrink_to_fit();
}

/// The heap bytes one decoded `KeyValue` string is charged: double its
/// length to cover allocation slack, and at least
/// [`KEY_VALUE_STRING_MIN_BYTES`] for the smallest non-empty strings.
fn key_value_string_retained_bytes(value: Option<&str>) -> usize {
    match value {
        Some(text) if !text.is_empty() => {
            text.len().saturating_mul(2).max(KEY_VALUE_STRING_MIN_BYTES)
        }
        _ => 0,
    }
}

/// Estimates the heap bytes the decoded children of `node` retain: each child
/// slot in a parent's `Vec` at [`KEY_VALUE_NODE_CHARGE`] (including the
/// inline node header and allocator slack) plus every node's name and value
/// strings. The root node lives inline in the product info and is covered by
/// `size_of::<PICSProductInfo>()`. The key-value readers bound nesting depth,
/// so this recursion is bounded too.
fn key_value_retained_bytes(node: &KeyValue) -> usize {
    let mut total = key_value_string_retained_bytes(node.name())
        .saturating_add(key_value_string_retained_bytes(node.value()))
        .saturating_add(node.children().len().saturating_mul(KEY_VALUE_NODE_CHARGE));

    for child in node.children() {
        total = total.saturating_add(key_value_retained_bytes(child));
    }

    total
}

/// Whether `host` is a bare `host[:port]` (IPv6 literals included): no scheme,
/// path, user info, query, fragment, whitespace or control characters.
fn is_valid_http_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_HTTP_HOST_LEN
        && host.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']')
        })
        && host.bytes().any(|byte| byte.is_ascii_alphanumeric())
}

/// Whether a key-value buffer of `wire_len` bytes can be handed to a decoder
/// with `remaining` bytes of decoded budget without the decoder's worst-case
/// node amplification overrunning it.
fn pics_key_value_wire_fits(wire_len: usize, remaining: usize) -> bool {
    wire_len == 0 || wire_len <= remaining / PICS_KEY_VALUE_WIRE_GUARD
}

/// Decodes one peer-supplied legacy binary KeyValue blob within the callback
/// budgets. Oversized input is never handed to the decoder, and a tree over
/// the decoded-byte budget is dropped; both return an empty tree.
fn decode_callback_binary_key_values(buffer: &[u8], field: &str) -> KeyValue {
    if buffer.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES {
        tracing::debug!(
            "Dropping oversized {} key values ({} bytes, wire limit {})",
            field,
            buffer.len(),
            MAX_CALLBACK_KEY_VALUE_WIRE_BYTES
        );
        return KeyValue::new();
    }

    let mut key_value = KeyValue::new();
    let mut cursor = Cursor::new(buffer);
    if !key_value.try_read_as_binary(&mut cursor) {
        tracing::debug!("Failed to parse {} binary key values", field);
        return KeyValue::new();
    }
    shrink_key_value_tree(&mut key_value);

    if key_value_retained_bytes(&key_value) > MAX_CALLBACK_KEY_VALUE_DECODED_BYTES {
        tracing::debug!("Dropping {} key values over the decoded byte budget", field);
        return KeyValue::new();
    }

    key_value
}

/// Decodes one peer-supplied legacy text KeyValue blob within the callback
/// budgets; see [`decode_callback_binary_key_values`].
fn decode_callback_text_key_values(text: &[u8], field: &str) -> KeyValue {
    if text.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES {
        tracing::debug!(
            "Dropping oversized {} key values ({} bytes, wire limit {})",
            field,
            text.len(),
            MAX_CALLBACK_KEY_VALUE_WIRE_BYTES
        );
        return KeyValue::new();
    }

    let mut key_value = KeyValue::new();
    let mut cursor = Cursor::new(text);
    if let Err(error) = key_value.read_as_text(&mut cursor) {
        tracing::debug!("Failed to parse {} key values: {error}", field);
        return KeyValue::new();
    }
    shrink_key_value_tree(&mut key_value);

    if key_value_retained_bytes(&key_value) > MAX_CALLBACK_KEY_VALUE_DECODED_BYTES {
        tracing::debug!("Dropping {} key values over the decoded byte budget", field);
        return KeyValue::new();
    }

    key_value
}

/// Decodes the text key values of an app info buffer.
fn decode_text_key_values(buffer: Option<&[u8]>) -> KeyValue {
    let mut key_value = KeyValue::new();

    let Some(buffer) = buffer else {
        return key_value;
    };

    if buffer.is_empty() {
        return key_value;
    }

    let text_length = if buffer[buffer.len() - 1] == 0 {
        buffer.len() - 1
    } else {
        buffer.len()
    };
    let mut cursor = Cursor::new(&buffer[..text_length]);

    if let Err(error) = key_value.read_as_text(&mut cursor) {
        tracing::debug!("Failed to parse PICS text key values: {error}");
        key_value = KeyValue::new();
    } else {
        shrink_key_value_tree(&mut key_value);
    }

    key_value
}

/// Decodes the binary key values of a package info buffer.
fn decode_binary_key_values(buffer: Option<&[u8]>) -> KeyValue {
    let mut key_value = KeyValue::new();

    let Some(buffer) = buffer else {
        return key_value;
    };

    if buffer.len() < 4 {
        tracing::debug!("PICS package buffer is shorter than the 4-byte format field");
        return key_value;
    }

    let format = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);

    if format != 1 {
        tracing::debug!("Unknown PICS package buffer format {format}");
        return key_value;
    }

    let mut cursor = Cursor::new(&buffer[4..]);

    if !key_value.try_read_as_binary(&mut cursor) {
        tracing::debug!("Failed to parse PICS binary key values");
        key_value = KeyValue::new();
    } else {
        shrink_key_value_tree(&mut key_value);
    }

    key_value
}

/// The most guest-pass entries a callback parses and reserves; the counts are
/// peer-supplied and each entry is variable sized.
const MAX_GUEST_PASS_RESERVATION: usize = 1024;

/// Reads the guest-pass entries. The counts are peer-supplied, so they are
/// added with saturation, only a small reservation is made, and at most
/// `MAX_GUEST_PASS_RESERVATION` entries are parsed. A payload longer than the
/// pre-decode wire limit is skipped without decoding and logged at debug; the
/// payload bytes handed to the decoder and the decoded estimate are bounded
/// too.
fn parse_guest_passes(
    payload: &mut MsgBase,
    count_guest_passes_to_give: i32,
    count_guest_passes_to_redeem: i32,
) -> Vec<KeyValue> {
    let wire_len = payload
        .payload
        .len()
        .saturating_sub(payload.position as usize);
    if wire_len > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES {
        tracing::debug!(
            "Dropping oversized guest passes payload ({} bytes, wire limit {})",
            wire_len,
            MAX_CALLBACK_KEY_VALUE_WIRE_BYTES
        );
        return Vec::new();
    }

    let total = count_guest_passes_to_give
        .saturating_add(count_guest_passes_to_redeem)
        .max(0) as usize;
    let limit = total.min(MAX_GUEST_PASS_RESERVATION);

    let mut passes = Vec::with_capacity(limit);
    let mut reader = PayloadReader { payload }.take(MAX_CALLBACK_KEY_VALUE_WIRE_BYTES as u64);
    let mut decoded_bytes = 0usize;

    for _ in 0..limit {
        let mut key_value = KeyValue::new();
        if !key_value.try_read_as_binary(&mut reader) {
            break;
        }
        shrink_key_value_tree(&mut key_value);

        decoded_bytes = decoded_bytes
            .saturating_add(std::mem::size_of::<KeyValue>())
            .saturating_add(key_value_retained_bytes(&key_value));
        if decoded_bytes > MAX_CALLBACK_KEY_VALUE_DECODED_BYTES {
            tracing::debug!("Dropping guest passes over the decoded byte budget");
            return Vec::new();
        }

        passes.push(key_value);
    }

    passes
}

/// This callback is received when the list of guest passes is updated.
#[derive(Clone, Debug)]
pub struct GuestPassListCallback {
    base: CallbackMsgBase,
    result: EResult,
    count_guest_passes_to_give: i32,
    count_guest_passes_to_redeem: i32,
    guest_passes: Vec<KeyValue>,
}

impl GuestPassListCallback {
    /// Builds the callback from a received `ClientUpdateGuestPassesList` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let mut guest_passes =
            ClientMsg::<MsgClientUpdateGuestPassesList>::from_packet(packet_msg)?;

        let result = guest_passes.body().result;
        let count_guest_passes_to_give = guest_passes.body().count_guest_passes_to_give;
        let count_guest_passes_to_redeem = guest_passes.body().count_guest_passes_to_redeem;

        let passes = parse_guest_passes(
            &mut guest_passes.payload,
            count_guest_passes_to_give,
            count_guest_passes_to_redeem,
        );

        Ok(Self {
            base: CallbackMsgBase::new(),
            result,
            count_guest_passes_to_give,
            count_guest_passes_to_redeem,
            guest_passes: passes,
        })
    }

    /// The result of the operation.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// Sets the result of the operation.
    pub fn set_result(&mut self, result: EResult) {
        self.result = result;
    }

    /// The number of guest passes to be given out.
    pub fn count_guest_passes_to_give(&self) -> i32 {
        self.count_guest_passes_to_give
    }

    /// Sets the number of guest passes to be given out.
    pub fn set_count_guest_passes_to_give(&mut self, count_guest_passes_to_give: i32) {
        self.count_guest_passes_to_give = count_guest_passes_to_give;
    }

    /// The number of guest passes to be redeemed.
    pub fn count_guest_passes_to_redeem(&self) -> i32 {
        self.count_guest_passes_to_redeem
    }

    /// Sets the number of guest passes to be redeemed.
    pub fn set_count_guest_passes_to_redeem(&mut self, count_guest_passes_to_redeem: i32) {
        self.count_guest_passes_to_redeem = count_guest_passes_to_redeem;
    }

    /// The guest pass list.
    pub fn guest_passes(&self) -> &[KeyValue] {
        &self.guest_passes
    }

    /// Sets the guest pass list.
    pub fn set_guest_passes(&mut self, guest_passes: Vec<KeyValue>) {
        self.guest_passes = guest_passes;
    }
}

impl CallbackMsg for GuestPassListCallback {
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

/// This callback is received in response to activating a guest pass or a gift.
#[derive(Clone, Debug)]
pub struct RedeemGuestPassResponseCallback {
    base: CallbackMsgBase,
    result: EResult,
    package_id: u32,
    must_own_app_id: u32,
}

impl RedeemGuestPassResponseCallback {
    /// Builds the callback from a received `ClientRedeemGuestPassResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientRedeemGuestPassResponse>::from_packet(packet_msg)?;
        let body = response.body();

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            result: eresult_from_u32(body.eresult),
            package_id: body.package_id.unwrap_or_default(),
            must_own_app_id: body.must_own_appid.unwrap_or_default(),
        })
    }

    /// The result of the operation.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// Sets the result of the operation.
    pub fn set_result(&mut self, result: EResult) {
        self.result = result;
    }

    /// The package id which was activated.
    pub fn package_id(&self) -> u32 {
        self.package_id
    }

    /// Sets the package id which was activated.
    pub fn set_package_id(&mut self, package_id: u32) {
        self.package_id = package_id;
    }

    /// The app id which must be owned to activate this guest pass.
    pub fn must_own_app_id(&self) -> u32 {
        self.must_own_app_id
    }

    /// Sets the app id which must be owned to activate this guest pass.
    pub fn set_must_own_app_id(&mut self, must_own_app_id: u32) {
        self.must_own_app_id = must_own_app_id;
    }
}

impl CallbackMsg for RedeemGuestPassResponseCallback {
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

/// This callback is received in a response to activating a Steam key.
#[derive(Clone, Debug)]
pub struct PurchaseResponseCallback {
    base: CallbackMsgBase,
    result: EResult,
    purchase_result_detail: EPurchaseResultDetail,
    purchase_receipt_info: KeyValue,
}

impl PurchaseResponseCallback {
    /// Builds the callback from a received `ClientPurchaseResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response = ClientMsgProtobuf::<CMsgClientPurchaseResponse>::from_packet(packet_msg)?;
        let body = response.body();

        let purchase_result_detail =
            EPurchaseResultDetail::from_value(body.purchase_result_details.unwrap_or_default())
                .unwrap_or(EPurchaseResultDetail::NoDetail);

        let purchase_receipt_info = body
            .purchase_receipt_info
            .as_deref()
            .map_or_else(KeyValue::new, |receipt| {
                decode_callback_binary_key_values(receipt, "purchase receipt")
            });

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            result: eresult_from_i32(body.eresult),
            purchase_result_detail,
            purchase_receipt_info,
        })
    }

    /// The result of the operation.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// Sets the result of the operation.
    pub fn set_result(&mut self, result: EResult) {
        self.result = result;
    }

    /// The purchase result of the operation.
    pub fn purchase_result_detail(&self) -> EPurchaseResultDetail {
        self.purchase_result_detail
    }

    /// Sets the purchase result of the operation.
    pub fn set_purchase_result_detail(&mut self, purchase_result_detail: EPurchaseResultDetail) {
        self.purchase_result_detail = purchase_result_detail;
    }

    /// The purchase receipt of the operation.
    pub fn purchase_receipt_info(&self) -> &KeyValue {
        &self.purchase_receipt_info
    }

    /// Sets the purchase receipt of the operation.
    pub fn set_purchase_receipt_info(&mut self, purchase_receipt_info: KeyValue) {
        self.purchase_receipt_info = purchase_receipt_info;
    }
}

impl CallbackMsg for PurchaseResponseCallback {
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

/// This callback is received when a beta password check has been completed.
#[derive(Clone, Debug)]
pub struct CheckAppBetaPasswordCallback {
    base: CallbackMsgBase,
    result: EResult,
    beta_passwords: BTreeMap<String, Vec<u8>>,
}

impl CheckAppBetaPasswordCallback {
    /// Builds the callback from a received `ClientCheckAppBetaPasswordResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientCheckAppBetaPasswordResponse>::from_packet(packet_msg)?;
        let body = response.body();

        let mut beta_passwords = BTreeMap::new();
        for password in body.betapasswords.iter().take(MAX_BETA_PASSWORD_ENTRIES) {
            let Some(name) = password.betaname.as_deref() else {
                continue;
            };

            if let Some(decoded) = crate::util::utils::decode_hex_string(
                bounded_beta_password_hex(password.betapassword.as_deref()),
            )? {
                beta_passwords.insert(truncate_utf8(name, MAX_BETA_NAME_LEN).to_string(), decoded);
            }
        }

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            result: eresult_from_i32(body.eresult),
            beta_passwords,
        })
    }

    /// The result of the operation.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// Sets the result of the operation.
    pub fn set_result(&mut self, result: EResult) {
        self.result = result;
    }

    /// The map of beta names to their encryption keys.
    pub fn beta_passwords(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.beta_passwords
    }
}

impl CallbackMsg for CheckAppBetaPasswordCallback {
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

/// This callback is received when a private beta request has been completed.
#[derive(Clone, Debug)]
pub struct PrivateBetaCallback {
    base: CallbackMsgBase,
    result: EResult,
    depot_section: KeyValue,
}

impl PrivateBetaCallback {
    /// Builds the callback from a received `ClientPICSPrivateBetaResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientPicsPrivateBetaResponse>::from_packet(packet_msg)?;
        let body = response.body();

        let depot_section = match body.depot_section.as_deref() {
            // The trailing null byte isn't part of the text.
            Some(section) if !section.is_empty() => decode_callback_text_key_values(
                &section[..section.len() - 1],
                "private beta depot section",
            ),
            _ => KeyValue::new(),
        };

        Ok(Self {
            base: CallbackMsgBase::with_job_id(response.target_job_id()),
            result: eresult_from_i32(body.eresult),
            depot_section,
        })
    }

    /// The result of the operation.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// Sets the result of the operation.
    pub fn set_result(&mut self, result: EResult) {
        self.result = result;
    }

    /// The key value info to be merged into the main appinfo.
    pub fn depot_section(&self) -> &KeyValue {
        &self.depot_section
    }
}

impl CallbackMsg for PrivateBetaCallback {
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

#[cfg(test)]
mod tests {
    use steamkit_protos::steam::{
        c_msg_client_pics_access_token_response, c_msg_client_pics_changes_since_response,
    };

    use crate::base::generated::steam_language::EMsg;
    use crate::base::packet_base::{PacketClientMsg, PacketClientMsgProtobuf};

    use super::*;

    fn app_info(
        buffer: Option<Vec<u8>>,
        size: u32,
    ) -> c_msg_client_pics_product_info_response::AppInfo {
        c_msg_client_pics_product_info_response::AppInfo {
            appid: Some(1),
            sha: Some(vec![1]),
            buffer,
            size: Some(size),
            missing_token: Some(false),
            ..Default::default()
        }
    }

    #[test]
    fn text_buffer_without_trailing_null_keeps_the_last_byte() {
        let key_values = decode_text_key_values(Some(&br#""root" { "key" "value" }"#[..]));

        assert_eq!(Some("value"), key_values.get("key").as_string());
    }

    #[test]
    fn text_buffer_with_trailing_null_is_trimmed() {
        let mut buffer = br#""root" { "key" "value" }"#.to_vec();
        buffer.push(0);

        let key_values = decode_text_key_values(Some(&buffer));

        assert_eq!(Some("value"), key_values.get("key").as_string());
    }

    #[test]
    fn empty_text_buffer_is_empty() {
        assert!(decode_text_key_values(Some(&[])).children().is_empty());
    }

    #[test]
    fn package_buffer_requires_a_four_byte_format_field() {
        assert!(decode_binary_key_values(Some(&[1, 0, 0]))
            .children()
            .is_empty());
    }

    #[test]
    fn package_buffer_requires_format_one() {
        assert!(decode_binary_key_values(Some(&[2, 0, 0, 0]))
            .children()
            .is_empty());
    }

    #[test]
    fn package_buffer_with_format_one_is_parsed() {
        let mut buffer = vec![1, 0, 0, 0];
        buffer.extend_from_slice(
            &hex::decode("00546573744F626A65637400016B65790076616C7565000808")
                .expect("the fixture is valid hex"),
        );

        let key_values = decode_binary_key_values(Some(&buffer));

        assert_eq!(Some("value"), key_values.get("key").as_string());
    }

    #[test]
    fn use_http_requires_metadata_only_and_a_positive_minimum_size() {
        let app = app_info(Some(vec![0]), 10);

        assert!(!PICSProductInfo::from_app(&app, "host", 1, false).use_http);
        assert!(!PICSProductInfo::from_app(&app, "host", 0, true).use_http);
        assert!(PICSProductInfo::from_app(&app, "host", 1, true).use_http);
    }

    #[test]
    fn package_with_unknown_format_has_no_key_values() {
        let package = c_msg_client_pics_product_info_response::PackageInfo {
            packageid: Some(2),
            buffer: Some(vec![2, 0, 0, 0]),
            missing_token: Some(false),
            ..Default::default()
        };

        let info = PICSProductInfo::from_package(&package, false);

        assert!(info.key_values().children().is_empty());
    }

    #[test]
    fn vac_ban_status_with_a_huge_count_fails_without_a_large_reservation() {
        // Four bytes of payload: one app id can be read, the second read fails.
        let payload = MsgBase::from_bytes(&[1, 0, 0, 0]);

        assert!(parse_vac_bans(u32::MAX, &payload).is_err());
    }

    #[test]
    fn guest_pass_list_with_huge_counts_does_not_overflow_or_reserve() {
        let mut payload = MsgBase::from_bytes(&[]);

        assert!(parse_guest_passes(&mut payload, i32::MAX, i32::MAX).is_empty());
    }

    #[test]
    fn guest_pass_list_reads_entries_until_the_payload_ends() {
        let entry = hex::decode("00546573744F626A65637400016B65790076616C7565000808")
            .expect("the fixture is valid hex");
        let mut payload = MsgBase::from_bytes(&entry);

        let passes = parse_guest_passes(&mut payload, 2, 3);

        assert_eq!(1, passes.len());
        assert_eq!(Some("value"), passes[0].get("key").as_string());
    }

    #[test]
    fn use_http_rejects_hosts_that_are_not_bare_host_names() {
        let app = app_info(Some(vec![0]), 10);

        for host in [
            "evil.example@attacker.example",
            "evil.example/path",
            "evil.example?query",
            "evil.example#fragment",
            "evil example",
            "http://evil.example",
            "",
        ] {
            let info = PICSProductInfo::from_app(&app, host, 1, true);

            assert!(!info.use_http, "host {host:?} must be rejected");
            assert!(info.http_uri().is_none(), "host {host:?} must yield no uri");
        }

        for host in [
            "cdn.example.com",
            "cdn.example.com:443",
            "127.0.0.1",
            "[::1]:80",
        ] {
            let info = PICSProductInfo::from_app(&app, host, 1, true);

            assert!(info.use_http, "host {host:?} must be accepted");
            assert!(info.http_uri().is_some(), "host {host:?} must yield a uri");
        }
    }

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
    fn pics_product_info_response_truncates_oversized_lists() {
        let apps = (0..(MAX_PICS_ENTRIES_PER_RESPONSE as u32 + 5))
            .map(|id| c_msg_client_pics_product_info_response::AppInfo {
                appid: Some(id),
                sha: Some(vec![1]),
                buffer: Some(vec![0]),
                size: Some(1),
                missing_token: Some(false),
                ..Default::default()
            })
            .collect();
        let packages = (0..(MAX_PICS_ENTRIES_PER_RESPONSE as u32 + 5))
            .map(|id| c_msg_client_pics_product_info_response::PackageInfo {
                packageid: Some(id),
                buffer: Some(vec![2, 0, 0, 0]),
                missing_token: Some(false),
                ..Default::default()
            })
            .collect();
        let body = CMsgClientPicsProductInfoResponse {
            apps,
            packages,
            unknown_appids: (0..(MAX_PICS_ENTRIES_PER_RESPONSE as u32 + 5)).collect(),
            unknown_packageids: (0..(MAX_PICS_ENTRIES_PER_RESPONSE as u32 + 5)).collect(),
            response_pending: Some(true),
            meta_data_only: Some(true),
            http_min_size: Some(1),
            http_host: Some("h".repeat(MAX_HTTP_HOST_LEN + 1)),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);

        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(MAX_PICS_ENTRIES_PER_RESPONSE, callback.apps().len());
        assert_eq!(MAX_PICS_ENTRIES_PER_RESPONSE, callback.packages().len());
        assert_eq!(MAX_PICS_ENTRIES_PER_RESPONSE, callback.unknown_apps().len());
        assert_eq!(
            MAX_PICS_ENTRIES_PER_RESPONSE,
            callback.unknown_packages().len()
        );
        assert!(callback.response_pending());
        assert!(callback.is_truncated());
        assert!(callback
            .apps()
            .values()
            .all(|info| !info.use_http() && info.http_uri().is_none()));
    }

    #[test]
    fn pics_product_info_response_keeps_more_than_1024_entries() {
        let apps = (0..1025u32)
            .map(|id| c_msg_client_pics_product_info_response::AppInfo {
                appid: Some(id),
                sha: Some(vec![1]),
                buffer: Some(vec![0]),
                size: Some(1),
                missing_token: Some(false),
                ..Default::default()
            })
            .collect();
        let body = CMsgClientPicsProductInfoResponse {
            apps,
            response_pending: Some(false),
            meta_data_only: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);

        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(1025, callback.apps().len());
        assert!(!callback.is_truncated());
    }

    #[test]
    fn pics_changes_callback_flags_a_truncated_changelist() {
        let app_changes = (0..=(MAX_PICS_ENTRIES_PER_RESPONSE as u32))
            .map(
                |appid| c_msg_client_pics_changes_since_response::AppChange {
                    appid: Some(appid),
                    change_number: Some(appid),
                    needs_token: Some(false),
                },
            )
            .collect();
        let body = CMsgClientPicsChangesSinceResponse {
            app_changes,
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSChangesSinceResponse, body);

        let callback = PICSChangesCallback::from_packet(&packet).expect("the changes decode");

        assert!(callback.is_truncated());
        assert_eq!(MAX_PICS_ENTRIES_PER_RESPONSE, callback.app_changes().len());
    }

    #[test]
    fn pics_tokens_callback_flags_truncated_lists() {
        let app_tokens = (0..=(MAX_PICS_ENTRIES_PER_RESPONSE as u32))
            .map(|appid| c_msg_client_pics_access_token_response::AppToken {
                appid: Some(appid),
                access_token: Some(u64::from(appid)),
            })
            .collect();
        let body = CMsgClientPicsAccessTokenResponse {
            app_access_tokens: app_tokens,
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSAccessTokenResponse, body);

        let callback = PICSTokensCallback::from_packet(&packet).expect("the tokens decode");

        assert!(callback.is_truncated());
        assert_eq!(MAX_PICS_ENTRIES_PER_RESPONSE, callback.app_tokens().len());
    }

    #[test]
    fn game_connect_tokens_callback_caps_tokens_and_drops_oversized_ones() {
        let mut tokens: Vec<Vec<u8>> = (0..(MAX_GAME_CONNECT_TOKENS + 10))
            .map(|index| vec![index as u8; 8])
            .collect();
        tokens.insert(0, vec![0xAA; MAX_GAME_CONNECT_TOKEN_LEN + 1]);
        tokens.push(vec![0xBB; MAX_GAME_CONNECT_TOKEN_LEN + 1]);
        let body = CMsgClientGameConnectTokens {
            max_tokens_to_keep: Some(MAX_GAME_CONNECT_TOKENS as u32),
            tokens,
        };
        let packet = proto_packet(EMsg::ClientGameConnectTokens, body);

        let callback =
            GameConnectTokensCallback::from_packet(&packet).expect("the message decodes");

        assert_eq!(MAX_GAME_CONNECT_TOKENS, callback.tokens().len());
        assert!(callback
            .tokens()
            .iter()
            .all(|token| token.len() <= MAX_GAME_CONNECT_TOKEN_LEN));
        assert_eq!(10, callback.tokens()[0][0], "the newest tokens are kept");
        assert_eq!(
            (MAX_GAME_CONNECT_TOKENS + 9) as u8,
            callback.tokens()[MAX_GAME_CONNECT_TOKENS - 1][0]
        );
    }

    #[test]
    fn license_list_callback_truncates_oversized_list_and_country_codes() {
        let licenses = (0..(MAX_LICENSE_LIST_ENTRIES as u32 + 5))
            .map(|id| c_msg_client_license_list::License {
                package_id: Some(id),
                purchase_country_code: Some("x".repeat(100)),
                ..Default::default()
            })
            .collect();
        let body = CMsgClientLicenseList {
            eresult: Some(1),
            licenses,
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientLicenseList, body);

        let callback = LicenseListCallback::from_packet(&packet).expect("the license list decodes");

        assert_eq!(MAX_LICENSE_LIST_ENTRIES, callback.license_list().len());
        assert!(callback
            .license_list()
            .iter()
            .all(|license| license.purchase_country_code().len() <= MAX_COUNTRY_CODE_LEN));
    }

    #[test]
    fn depot_key_and_ownership_ticket_callbacks_truncate_oversized_blobs() {
        let depot_body = CMsgClientGetDepotDecryptionKeyResponse {
            eresult: Some(1),
            depot_id: Some(7),
            depot_encryption_key: Some(vec![0x11; 100]),
        };
        let depot_packet = proto_packet(EMsg::ClientGetDepotDecryptionKeyResponse, depot_body);
        let depot = DepotKeyCallback::from_packet(&depot_packet).expect("the depot key decodes");
        assert_eq!(MAX_DEPOT_KEY_LEN, depot.depot_key().len());

        let ticket_body = CMsgClientGetAppOwnershipTicketResponse {
            eresult: Some(1),
            app_id: Some(7),
            ticket: Some(vec![0x22; MAX_APP_OWNERSHIP_TICKET_LEN + 100]),
        };
        let ticket_packet = proto_packet(EMsg::ClientGetAppOwnershipTicketResponse, ticket_body);
        let ticket =
            AppOwnershipTicketCallback::from_packet(&ticket_packet).expect("the ticket decodes");
        assert_eq!(MAX_APP_OWNERSHIP_TICKET_LEN, ticket.ticket().len());
    }

    #[test]
    fn pics_product_info_callback_accounts_large_product_buffers() {
        let small_body = CMsgClientPicsProductInfoResponse {
            apps: vec![app_info(Some(br#""root" { "key" "value" }"#.to_vec()), 1)],
            response_pending: Some(false),
            ..Default::default()
        };
        let small_packet = proto_packet(EMsg::ClientPICSProductInfoResponse, small_body);
        let small =
            PICSProductInfoCallback::from_packet(&small_packet).expect("the response decodes");

        let large_value = "x".repeat(4096);
        let large_buffer = format!("\"root\" {{ \"changelist\" \"{large_value}\" }}").into_bytes();
        let large_body = CMsgClientPicsProductInfoResponse {
            apps: vec![app_info(Some(large_buffer), 1)],
            response_pending: Some(false),
            ..Default::default()
        };
        let large_packet = proto_packet(EMsg::ClientPICSProductInfoResponse, large_body);
        let large =
            PICSProductInfoCallback::from_packet(&large_packet).expect("the response decodes");

        assert!(small.retained_bytes() >= std::mem::size_of::<PICSProductInfo>());
        assert!(
            large.retained_bytes() >= small.retained_bytes() + large_value.len(),
            "the large changelist must be charged: small={} large={}",
            small.retained_bytes(),
            large.retained_bytes()
        );
    }

    #[test]
    fn pics_product_info_callback_accounts_binary_package_buffers() {
        let mut buffer = vec![1, 0, 0, 0];
        buffer.extend_from_slice(
            &hex::decode("00546573744F626A65637400016B65790076616C7565000808")
                .expect("the fixture is valid hex"),
        );
        let body = CMsgClientPicsProductInfoResponse {
            packages: vec![c_msg_client_pics_product_info_response::PackageInfo {
                packageid: Some(2),
                buffer: Some(buffer),
                missing_token: Some(false),
                ..Default::default()
            }],
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);
        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        let info = callback
            .packages()
            .get(&2)
            .expect("the package is retained");
        assert!(!callback.is_truncated());
        assert!(callback.retained_bytes() >= info.retained_bytes());
        assert!(info.retained_bytes() > std::mem::size_of::<PICSProductInfo>());
        assert_eq!(Some("value"), info.key_values().get("key").as_string());
    }

    #[test]
    fn pics_product_info_callback_byte_accounting_is_bounded_by_truncation() {
        let apps = (0..(MAX_PICS_ENTRIES_PER_RESPONSE as u32 + 5))
            .map(|id| c_msg_client_pics_product_info_response::AppInfo {
                appid: Some(id),
                sha: Some(vec![1]),
                buffer: Some(br#""root" { "key" "value" }"#.to_vec()),
                size: Some(1),
                missing_token: Some(false),
                ..Default::default()
            })
            .collect();
        let body = CMsgClientPicsProductInfoResponse {
            apps,
            response_pending: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);
        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        assert!(callback.is_truncated());
        let sample = callback
            .apps()
            .values()
            .next()
            .expect("an entry is retained");
        let expected = std::mem::size_of::<PICSProductInfoCallback>().saturating_add(
            sample
                .retained_bytes()
                .saturating_mul(MAX_PICS_ENTRIES_PER_RESPONSE),
        );
        assert_eq!(
            expected,
            callback.retained_bytes(),
            "the callback itself and only the entries it retains are charged"
        );
    }

    #[test]
    fn pics_product_info_callback_accounts_unknown_ids() {
        let body = CMsgClientPicsProductInfoResponse {
            unknown_appids: vec![1, 2, 3],
            unknown_packageids: vec![4, 5],
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);
        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        let unknown_bytes = callback
            .unknown_packages
            .capacity()
            .saturating_add(callback.unknown_apps.capacity())
            .saturating_mul(std::mem::size_of::<u32>());
        let expected = std::mem::size_of::<PICSProductInfoCallback>().saturating_add(unknown_bytes);
        assert_eq!(expected, callback.retained_bytes());
        assert!(callback.retained_bytes() > 5 * std::mem::size_of::<u32>());
        assert!(callback.retained_bytes() >= std::mem::size_of::<PICSProductInfoCallback>());
    }

    #[test]
    fn key_value_byte_accounting_charges_nodes_and_strings() {
        let mut large = KeyValue::new();
        large.set(
            "blob",
            KeyValue::with_name_and_value("blob", "x".repeat(10_000)),
        );

        let mut many = KeyValue::new();
        for index in 0..100 {
            let name = format!("k{index}");
            many.set(&name, KeyValue::with_name_and_value(name.clone(), "v"));
        }

        assert!(key_value_retained_bytes(&large) >= 10_000);
        assert!(
            key_value_retained_bytes(&many) >= 100 * std::mem::size_of::<KeyValue>(),
            "every tiny entry must be charged for its node"
        );
    }

    /// Builds a binary KeyValue document with `children` empty string entries:
    /// each entry is three wire bytes but a full `KeyValue` node in memory.
    fn binary_empty_entries(children: usize) -> Vec<u8> {
        let mut data = vec![0u8]; // KeyValueType::None
        data.extend_from_slice(b"root\0");
        for _ in 0..children {
            data.push(1); // KeyValueType::String
            data.push(0); // empty name
            data.push(0); // empty value
        }
        data.push(8); // KeyValueType::End, inner
        data.push(8); // KeyValueType::End, root
        data
    }

    /// Builds a text KeyValue document with `entries` tiny `"k" "v"` pairs.
    fn text_tiny_entries(entries: usize) -> Vec<u8> {
        let mut text = String::from("\"root\" {\n");
        for _ in 0..entries {
            text.push_str("\"k\" \"v\"\n");
        }
        text.push('}');
        text.into_bytes()
    }

    #[test]
    fn pics_product_info_callback_charges_fixed_cost_even_when_empty() {
        let body = CMsgClientPicsProductInfoResponse {
            response_pending: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);
        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        assert!(callback.apps().is_empty());
        assert!(callback.packages().is_empty());
        assert_eq!(
            std::mem::size_of::<PICSProductInfoCallback>(),
            callback.retained_bytes()
        );
    }

    #[test]
    fn pics_product_info_callback_charges_full_unknown_capacity() {
        let body = CMsgClientPicsProductInfoResponse {
            unknown_appids: (0..MAX_PICS_ENTRIES_PER_RESPONSE as u32).collect(),
            unknown_packageids: (0..MAX_PICS_ENTRIES_PER_RESPONSE as u32).collect(),
            response_pending: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);
        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        let expected = std::mem::size_of::<PICSProductInfoCallback>().saturating_add(
            MAX_PICS_ENTRIES_PER_RESPONSE
                .saturating_mul(2)
                .saturating_mul(std::mem::size_of::<u32>()),
        );
        assert!(callback.retained_bytes() >= expected);
        assert!(callback.retained_bytes() <= expected + 64);
    }

    #[test]
    fn pics_product_info_buffer_exceeding_remaining_budget_is_not_decoded() {
        // A modest wire buffer of minimal KV entries would decode to many
        // nodes; with little budget left it must be rejected, not decoded.
        let buffer = text_tiny_entries(20_000);
        let body = CMsgClientPicsProductInfoResponse {
            apps: vec![app_info(Some(buffer), 1)],
            response_pending: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);
        let remaining = 64 * 1024;

        let callback = PICSProductInfoCallback::from_packet_with_budget(&packet, remaining)
            .expect("the response itself still decodes");

        assert_eq!(0, callback.apps().len());
        assert!(callback.is_truncated());
        assert_eq!(
            std::mem::size_of::<PICSProductInfoCallback>(),
            callback.retained_bytes()
        );
        assert!(callback.retained_bytes() < remaining);
    }

    #[test]
    fn pics_product_info_full_budget_rejects_single_oversized_buffer() {
        let buffer = text_tiny_entries(250_000);
        assert!(buffer.len() > 1024 * 1024);
        let body = CMsgClientPicsProductInfoResponse {
            apps: vec![app_info(Some(buffer), 1)],
            response_pending: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);

        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(0, callback.apps().len());
        assert!(callback.is_truncated());
        assert_eq!(
            std::mem::size_of::<PICSProductInfoCallback>(),
            callback.retained_bytes()
        );
    }

    #[test]
    fn pics_product_info_stops_decoding_entries_when_budget_runs_out() {
        let remaining = 64 * 1024;
        let value = "x".repeat(1024);
        let buffer = format!("\"root\" {{ \"changelog\" \"{value}\" }}").into_bytes();
        let apps = (0..200u32)
            .map(|id| c_msg_client_pics_product_info_response::AppInfo {
                appid: Some(id),
                sha: Some(vec![1]),
                buffer: Some(buffer.clone()),
                size: Some(1),
                missing_token: Some(false),
                ..Default::default()
            })
            .collect();
        let body = CMsgClientPicsProductInfoResponse {
            apps,
            response_pending: Some(true),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);

        let callback = PICSProductInfoCallback::from_packet_with_budget(&packet, remaining)
            .expect("the response decodes");

        assert!(callback.is_truncated());
        assert!(!callback.apps().is_empty());
        assert!(callback.apps().len() < 200);
        assert!(callback.retained_bytes() <= remaining);
        assert!(callback.apps().values().all(|info| info
            .key_values()
            .get("changelog")
            .as_string()
            == Some(value.as_str())));
    }

    #[test]
    fn pics_product_info_normal_response_is_unaffected_by_the_decode_budget() {
        let mut package_buffer = vec![1, 0, 0, 0];
        package_buffer.extend_from_slice(
            &hex::decode("00546573744F626A65637400016B65790076616C7565000808")
                .expect("the fixture is valid hex"),
        );
        let body = CMsgClientPicsProductInfoResponse {
            apps: vec![app_info(Some(br#""root" { "appid" "7" }"#.to_vec()), 1)],
            packages: vec![c_msg_client_pics_product_info_response::PackageInfo {
                packageid: Some(2),
                buffer: Some(package_buffer),
                missing_token: Some(false),
                ..Default::default()
            }],
            response_pending: Some(false),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::ClientPICSProductInfoResponse, body);

        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");

        assert!(!callback.is_truncated());
        assert_eq!(
            Some("7"),
            callback.apps()[&1].key_values().get("appid").as_string()
        );
        assert_eq!(
            Some("value"),
            callback.packages()[&2].key_values().get("key").as_string()
        );
        assert!(callback.retained_bytes() <= super::super::steam_apps::MAX_PICS_BYTES_PER_REQUEST);
    }

    fn purchase_response_packet(receipt: Vec<u8>) -> PacketClientMsgProtobuf {
        proto_packet(
            EMsg::ClientPurchaseResponse,
            CMsgClientPurchaseResponse {
                eresult: Some(1),
                purchase_result_details: Some(0),
                purchase_receipt_info: Some(receipt),
                ..Default::default()
            },
        )
    }

    #[test]
    fn purchase_response_parses_a_normal_receipt() {
        let receipt = hex::decode("00546573744F626A65637400016B65790076616C7565000808")
            .expect("the fixture is valid hex");
        let packet = purchase_response_packet(receipt);

        let callback =
            PurchaseResponseCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert_eq!(
            Some("value"),
            callback.purchase_receipt_info().get("key").as_string()
        );
    }

    #[test]
    fn purchase_response_drops_an_oversized_receipt_without_decoding() {
        let mut receipt = binary_empty_entries(10);
        receipt.resize(MAX_CALLBACK_KEY_VALUE_WIRE_BYTES + 1, 0);
        let packet = purchase_response_packet(receipt);

        let callback =
            PurchaseResponseCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert!(callback.purchase_receipt_info().name().is_none());
        assert!(callback.purchase_receipt_info().children().is_empty());
    }

    #[test]
    fn purchase_response_drops_a_receipt_between_the_wire_gate_and_one_mib() {
        // Enough tiny entries to overrun the decoded budget if decoded; the
        // pre-decode wire gate drops the receipt before it reaches the reader.
        let children = MAX_CALLBACK_KEY_VALUE_DECODED_BYTES / std::mem::size_of::<KeyValue>() + 100;
        let receipt = binary_empty_entries(children);
        assert!(receipt.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(receipt.len() <= 1024 * 1024);
        let packet = purchase_response_packet(receipt);

        let callback =
            PurchaseResponseCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert!(callback.purchase_receipt_info().name().is_none());
        assert!(callback.purchase_receipt_info().children().is_empty());
    }

    fn private_beta_packet(depot_section: Vec<u8>) -> PacketClientMsgProtobuf {
        proto_packet(
            EMsg::ClientPICSPrivateBetaResponse,
            CMsgClientPicsPrivateBetaResponse {
                eresult: Some(1),
                depot_section: Some(depot_section),
                ..Default::default()
            },
        )
    }

    #[test]
    fn private_beta_parses_a_normal_depot_section() {
        let mut section = br#""root" { "key" "value" }"#.to_vec();
        section.push(0);
        let packet = private_beta_packet(section);

        let callback = PrivateBetaCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert_eq!(
            Some("value"),
            callback.depot_section().get("key").as_string()
        );
    }

    #[test]
    fn private_beta_drops_an_oversized_depot_section_without_decoding() {
        let mut section = text_tiny_entries(150_000);
        assert!(section.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        section.push(0);
        let packet = private_beta_packet(section);

        let callback = PrivateBetaCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert!(callback.depot_section().name().is_none());
        assert!(callback.depot_section().children().is_empty());
    }

    #[test]
    fn private_beta_drops_a_malformed_depot_section_instead_of_partial_data() {
        // The valid prefix parses a key/value pair, then the missing closing
        // brace makes read_as_text fail after mutating the tree.
        let mut section = br#""root" { "key" "value""#.to_vec();
        section.push(0);
        let packet = private_beta_packet(section);

        let callback = PrivateBetaCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert!(callback.depot_section().name().is_none());
        assert!(callback.depot_section().children().is_empty());
    }

    #[test]
    fn purchase_response_drops_a_malformed_receipt_instead_of_partial_data() {
        // One End byte short: the binary reader fails at end of input rather
        // than returning the partially parsed tree.
        let receipt = hex::decode("00546573744F626A65637400016B65790076616C75650008")
            .expect("the fixture is valid hex");
        let packet = purchase_response_packet(receipt);

        let callback =
            PurchaseResponseCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert!(callback.purchase_receipt_info().name().is_none());
        assert!(callback.purchase_receipt_info().children().is_empty());
    }

    #[test]
    fn private_beta_drops_a_depot_section_between_the_wire_gate_and_one_mib() {
        // ~560 KiB of tiny valid entries: under 1 MiB but over the pre-decode
        // wire gate, so the section must not reach the text decoder.
        let mut section = text_tiny_entries(70_000);
        assert!(section.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(section.len() <= 1024 * 1024);
        section.push(0);
        let packet = private_beta_packet(section);

        let callback = PrivateBetaCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert!(callback.depot_section().name().is_none());
        assert!(callback.depot_section().children().is_empty());
    }

    #[test]
    fn guest_pass_list_entry_count_is_capped_at_the_reservation() {
        // Each minimal pass is a None root with an empty name and two Ends.
        let payload = [0u8, 0, 8, 8].repeat(MAX_GUEST_PASS_RESERVATION + 200);
        let mut payload = MsgBase::from_bytes(&payload);

        let passes =
            parse_guest_passes(&mut payload, (MAX_GUEST_PASS_RESERVATION + 100) as i32, 100);

        assert_eq!(MAX_GUEST_PASS_RESERVATION, passes.len());
    }

    #[test]
    fn guest_pass_list_drops_a_payload_between_the_wire_gate_and_one_mib() {
        let mut one_pass = vec![0u8];
        one_pass.extend_from_slice(b"p\0");
        one_pass.push(1); // KeyValueType::String
        one_pass.extend_from_slice(b"k\0");
        one_pass.extend(std::iter::repeat(b'a').take(1020));
        one_pass.push(0);
        one_pass.push(8);
        one_pass.push(8);
        let payload = one_pass.repeat(200);
        assert!(payload.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(payload.len() <= 1024 * 1024);
        let mut payload = MsgBase::from_bytes(&payload);

        let passes = parse_guest_passes(&mut payload, 2000, 0);

        assert!(passes.is_empty());
        assert_eq!(0, payload.position);
    }

    #[test]
    fn guest_pass_list_drops_a_pass_between_the_wire_gate_and_one_mib() {
        let children = MAX_CALLBACK_KEY_VALUE_DECODED_BYTES / std::mem::size_of::<KeyValue>() + 100;
        let pass = binary_empty_entries(children);
        assert!(pass.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(pass.len() <= 1024 * 1024);
        let mut payload = MsgBase::from_bytes(&pass);

        let passes = parse_guest_passes(&mut payload, 1, 0);

        assert!(passes.is_empty());
        assert_eq!(0, payload.position);
    }

    #[test]
    fn guest_pass_list_parses_a_payload_at_the_wire_gate() {
        let children = (MAX_CALLBACK_KEY_VALUE_WIRE_BYTES - 8) / 3;
        let pass = binary_empty_entries(children);
        assert!(pass.len() <= MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(pass.len() + 3 > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        let mut payload = MsgBase::from_bytes(&pass);

        let passes = parse_guest_passes(&mut payload, 1, 0);

        assert_eq!(1, passes.len());
        assert_eq!(children, passes[0].children().len());
        assert!(key_value_retained_bytes(&passes[0]) <= MAX_CALLBACK_KEY_VALUE_DECODED_BYTES);
    }

    #[test]
    fn guest_pass_list_callback_parses_a_normal_payload() {
        let entry = hex::decode("00546573744F626A65637400016B65790076616C7565000808")
            .expect("the fixture is valid hex");
        let mut message =
            ClientMsg::<MsgClientUpdateGuestPassesList>::new(EMsg::ClientUpdateGuestPassesList);
        message.body_mut().result = EResult::OK;
        message.body_mut().count_guest_passes_to_give = 1;
        message.payload = MsgBase::from_bytes(&entry);
        let packet = PacketClientMsg::new(EMsg::ClientUpdateGuestPassesList, message.serialize())
            .expect("the guest pass message serializes to a valid packet");

        let callback = GuestPassListCallback::from_packet(&packet).expect("the callback decodes");

        assert_eq!(EResult::OK, callback.result());
        assert_eq!(1, callback.guest_passes().len());
        assert_eq!(
            Some("value"),
            callback.guest_passes()[0].get("key").as_string()
        );
    }

    fn beta_password_packet(
        betapasswords: Vec<
            steamkit_protos::steam::c_msg_client_check_app_beta_password_response::BetaPassword,
        >,
    ) -> PacketClientMsgProtobuf {
        proto_packet(
            EMsg::ClientCheckAppBetaPasswordResponse,
            CMsgClientCheckAppBetaPasswordResponse {
                eresult: Some(1),
                betapasswords,
                ..Default::default()
            },
        )
    }

    fn beta_password(
        name: impl Into<String>,
        password_hex: impl Into<String>,
    ) -> steamkit_protos::steam::c_msg_client_check_app_beta_password_response::BetaPassword {
        steamkit_protos::steam::c_msg_client_check_app_beta_password_response::BetaPassword {
            betaname: Some(name.into()),
            betapassword: Some(password_hex.into()),
            betadescription: None,
        }
    }

    #[test]
    fn beta_password_callback_parses_a_normal_response() {
        let packet = beta_password_packet(vec![beta_password("public-beta", "0102ff")]);

        let callback =
            CheckAppBetaPasswordCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(EResult::OK, callback.result());
        assert_eq!(1, callback.beta_passwords().len());
        assert_eq!(
            Some(&vec![0x01, 0x02, 0xff]),
            callback.beta_passwords().get("public-beta")
        );
    }

    #[test]
    fn beta_password_callback_truncates_oversized_fields() {
        let long_password = "ab".repeat(10_000);
        let packet = beta_password_packet(vec![beta_password("n".repeat(10_000), long_password)]);

        let callback =
            CheckAppBetaPasswordCallback::from_packet(&packet).expect("the response decodes");

        let (name, password) = callback
            .beta_passwords()
            .iter()
            .next()
            .expect("the entry is retained");
        assert_eq!(MAX_BETA_NAME_LEN, name.len());
        assert_eq!(MAX_BETA_PASSWORD_LEN, password.len());
        assert!(password.iter().all(|byte| *byte == 0xab));
    }

    #[test]
    fn beta_password_callback_truncates_an_odd_overlong_hex_password() {
        let long_password = "a".repeat(MAX_BETA_PASSWORD_LEN * 2 + 1);
        let packet = beta_password_packet(vec![beta_password("beta", long_password)]);

        let callback =
            CheckAppBetaPasswordCallback::from_packet(&packet).expect("the response decodes");

        let password = &callback.beta_passwords()["beta"];
        assert_eq!(MAX_BETA_PASSWORD_LEN, password.len());
        assert!(password.iter().all(|byte| *byte == 0xaa));
    }

    #[test]
    fn beta_password_callback_truncates_a_multibyte_name_on_a_character_boundary() {
        let long_name = "\u{e9}".repeat(MAX_BETA_NAME_LEN);
        let packet = beta_password_packet(vec![beta_password(long_name, "00")]);

        let callback =
            CheckAppBetaPasswordCallback::from_packet(&packet).expect("the response decodes");

        let name = callback
            .beta_passwords()
            .keys()
            .next()
            .expect("the entry is retained");
        assert_eq!(MAX_BETA_NAME_LEN, name.len());
        assert!(name.chars().all(|ch| ch == '\u{e9}'));
    }

    #[test]
    fn beta_password_callback_caps_the_entry_count() {
        let entries = (0..MAX_BETA_PASSWORD_ENTRIES + 10)
            .map(|index| beta_password(format!("beta-{index}"), "00"))
            .collect();
        let packet = beta_password_packet(entries);

        let callback =
            CheckAppBetaPasswordCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(MAX_BETA_PASSWORD_ENTRIES, callback.beta_passwords().len());
    }

    #[test]
    fn key_value_byte_accounting_charges_vec_and_string_slack() {
        let mut tree = KeyValue::new();
        for _ in 0..100 {
            tree.children_mut()
                .push(KeyValue::with_name_and_value("k", "v"));
        }

        let per_child = KEY_VALUE_NODE_CHARGE + 2 * KEY_VALUE_STRING_MIN_BYTES;
        assert_eq!(100 * per_child, key_value_retained_bytes(&tree));
        assert!(key_value_retained_bytes(&tree) > 100 * std::mem::size_of::<KeyValue>());
    }

    #[test]
    fn decoded_key_values_are_trimmed_and_charged_at_the_node_slot_rate() {
        let key_values = decode_text_key_values(Some(&text_tiny_entries(100)));
        assert_eq!(100, key_values.children().len());

        let root_name = key_value_string_retained_bytes(Some("root"));
        let per_child = KEY_VALUE_NODE_CHARGE
            + key_value_string_retained_bytes(Some("k"))
            + key_value_string_retained_bytes(Some("v"));
        assert_eq!(
            root_name + 100 * per_child,
            key_value_retained_bytes(&key_values)
        );

        let mut package_buffer = vec![1, 0, 0, 0];
        package_buffer.extend_from_slice(&binary_empty_entries(100));
        let binary = decode_binary_key_values(Some(&package_buffer));
        assert_eq!(100, binary.children().len());
        assert_eq!(
            key_value_string_retained_bytes(Some("root")) + 100 * KEY_VALUE_NODE_CHARGE,
            key_value_retained_bytes(&binary)
        );
    }

    #[test]
    fn minimal_text_entries_charge_within_the_wire_guard_amplification() {
        let mut text = String::from("root{\n");
        for _ in 0..100 {
            text.push_str("k v\n");
        }
        text.push('}');
        let wire_len = text.len();

        let key_values = decode_text_key_values(Some(text.as_bytes()));
        let charge = key_value_retained_bytes(&key_values);

        assert_eq!(100, key_values.children().len());
        assert_eq!(
            key_value_string_retained_bytes(Some("root"))
                + 100 * (KEY_VALUE_NODE_CHARGE + 2 * KEY_VALUE_STRING_MIN_BYTES),
            charge
        );
        assert!(charge <= wire_len * PICS_KEY_VALUE_WIRE_GUARD);
    }

    #[test]
    fn pics_key_value_wire_guard_matches_the_worst_case_amplification() {
        let remaining = PICS_KEY_VALUE_WIRE_GUARD * 1024;
        let at_limit = remaining / PICS_KEY_VALUE_WIRE_GUARD;

        assert!(pics_key_value_wire_fits(at_limit, remaining));
        assert!(!pics_key_value_wire_fits(at_limit + 1, remaining));
        assert!(pics_key_value_wire_fits(0, 0));
    }

    #[test]
    fn legacy_callback_key_value_wire_gate_derives_from_the_decoded_budget() {
        assert_eq!(
            MAX_CALLBACK_KEY_VALUE_DECODED_BYTES / PICS_KEY_VALUE_WIRE_GUARD,
            MAX_CALLBACK_KEY_VALUE_WIRE_BYTES
        );
        assert!(MAX_CALLBACK_KEY_VALUE_WIRE_BYTES < 1024 * 1024);
    }

    #[test]
    fn decode_callback_binary_key_values_parses_a_blob_at_the_wire_gate() {
        let children = (MAX_CALLBACK_KEY_VALUE_WIRE_BYTES - 8) / 3;
        let receipt = binary_empty_entries(children);
        assert!(receipt.len() <= MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(receipt.len() + 3 > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);

        let key_values = decode_callback_binary_key_values(&receipt, "test receipt");

        assert_eq!(children, key_values.children().len());
        assert!(key_value_retained_bytes(&key_values) <= MAX_CALLBACK_KEY_VALUE_DECODED_BYTES);
    }

    #[test]
    fn decode_callback_binary_key_values_drops_a_blob_between_the_wire_gate_and_one_mib() {
        let children = (1024 * 1024 - 8) / 3;
        let receipt = binary_empty_entries(children);
        assert!(receipt.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(receipt.len() <= 1024 * 1024);

        let key_values = decode_callback_binary_key_values(&receipt, "test receipt");

        assert!(key_values.name().is_none());
        assert!(key_values.children().is_empty());
    }

    #[test]
    fn decode_callback_text_key_values_parses_a_blob_at_the_wire_gate() {
        let entries = (MAX_CALLBACK_KEY_VALUE_WIRE_BYTES - 7) / 4;
        let mut text = String::from("root{\n");
        for _ in 0..entries {
            text.push_str("k v\n");
        }
        text.push('}');
        assert!(text.len() <= MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(text.len() + 4 > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);

        let key_values = decode_callback_text_key_values(text.as_bytes(), "test section");

        assert_eq!(entries, key_values.children().len());
        assert!(key_value_retained_bytes(&key_values) <= MAX_CALLBACK_KEY_VALUE_DECODED_BYTES);
    }

    #[test]
    fn decode_callback_text_key_values_drops_a_200_kib_valid_blob_without_decoding() {
        let mut text = String::from("root{\n");
        for _ in 0..50_000 {
            text.push_str("a b\n");
        }
        text.push('}');
        assert!(text.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);
        assert!(text.len() <= 1024 * 1024);

        let key_values = decode_callback_text_key_values(text.as_bytes(), "test section");

        assert!(key_values.name().is_none());
        assert!(key_values.children().is_empty());
    }

    #[test]
    fn decode_callback_text_key_values_drops_a_one_mib_worst_case_blob() {
        // 4-byte `k v\n` entries amplify about 48x when decoded; 1 MiB of them
        // would transiently retain tens of MiB before the post-decode check.
        // The pre-decode gate must reject the blob whole.
        let mut text = String::from("root{\n");
        let entries = (1024 * 1024 - 8) / 4;
        for _ in 0..entries {
            text.push_str("k v\n");
        }
        text.push(' ');
        text.push('}');
        assert_eq!(1024 * 1024, text.len());
        assert!(text.len() > MAX_CALLBACK_KEY_VALUE_WIRE_BYTES);

        let key_values = decode_callback_text_key_values(text.as_bytes(), "test section");

        assert!(key_values.name().is_none());
        assert!(key_values.children().is_empty());
    }
}
