//! Callbacks posted by [`SteamFriends`](super::steam_friends::SteamFriends).

use std::any::Any;
use std::net::{IpAddr, Ipv4Addr};

use chrono::{DateTime, NaiveDateTime, Utc};
use steamkit_protos::steam::{
    c_msg_client_clan_state, c_msg_client_friends_list, c_msg_client_persona_state,
    c_msg_ip_address, CMsgClientAddFriendResponse, CMsgClientChatGetFriendMessageHistoryResponse,
    CMsgClientChatInvite, CMsgClientClanState, CMsgClientFriendMsgIncoming,
    CMsgClientFriendProfileInfoResponse, CMsgClientFriendsList, CMsgIpAddress,
    CMsgPersonaChangeResponse,
};

use crate::base::client_msg::{ClientMsg, ClientMsgProtobuf};
use crate::base::generated::steam_language::internal::{
    MsgClientChatActionResult, MsgClientChatEnter, MsgClientChatMemberInfo, MsgClientChatMsg,
    MsgClientChatRoomInfo, MsgClientSetIgnoreFriendResponse,
};
use crate::base::generated::steam_language::{
    EAccountFlags, EAccountType, EChatAction, EChatActionResult, EChatEntryType, EChatInfoType,
    EChatMemberStateChange, EChatPermission, EChatRoomEnterResponse, EChatRoomType,
    EClanPermission, EClientPersonaStateFlag, EFriendRelationship, EPersonaState,
    EPersonaStateFlag, EResult, EUniverse,
};
use crate::base::generated::steam_language_internal::{
    ExtendedClientMsgHdr, SteamSerializableDeserialize,
};
use crate::base::msg_base::{MsgBase, Reader};
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamResult;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::types::game_id::GameID;
use crate::types::global_id::GlobalID;
use crate::types::job_id::JobID;
use crate::types::key_value::KeyValue;
use crate::types::message_object::MessageObject;
use crate::types::steam_id::SteamID;

use super::steam_friends::{
    truncate_str, MAX_AVATAR_HASH_LEN, MAX_CHAT_MESSAGE_LEN, MAX_CLAN_EVENTS,
    MAX_CLAN_EVENT_HEADLINE_LEN, MAX_CLAN_NAME_LEN, MAX_FRIENDS_LIST_ENTRIES,
    MAX_FRIEND_MSG_HISTORY, MAX_GAME_DATA_BLOB_LEN, MAX_GAME_NAME_LEN, MAX_PERSONA_NAME_LEN,
    MAX_PROFILE_INFO_TEXT_LEN, MAX_PROFILE_SUMMARY_LEN,
};

/// The most chat members decoded from one `ClientChatEnter` message.
const MAX_CHAT_MEMBERS: usize = 1024;

/// The most payload bytes one `ChatMemberInfo` may consume.
const MAX_CHAT_MEMBER_INFO_BYTES: usize = 64 * 1024;

/// Longest chat room name copied from the peer.
const MAX_CHAT_ROOM_NAME_LEN: usize = 256;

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

/// Reads a `KeyValue` as an enum member. Accepts the member's name or its
/// numeric value.
fn key_value_as_enum<T: Copy>(
    value: &KeyValue,
    members: &[(&str, T)],
    value_of: impl Fn(T) -> i32,
) -> Option<T> {
    let text = value.as_string()?.trim();

    if text.is_empty() {
        return None;
    }

    if let Ok(number) = text.parse::<i32>() {
        return members
            .iter()
            .find(|(_, member)| value_of(*member) == number)
            .map(|(_, member)| *member);
    }

    members
        .iter()
        .find(|(name, _)| *name == text)
        .map(|(_, member)| *member)
}

/// The `EClanPermission` members and the names they parse from.
const CLAN_PERMISSION_MEMBERS: &[(&str, EClanPermission)] = &[
    ("Nobody", EClanPermission::Nobody),
    ("Owner", EClanPermission::Owner),
    ("Officer", EClanPermission::Officer),
    ("OwnerAndOfficer", EClanPermission::OwnerAndOfficer),
    ("Member", EClanPermission::Member),
    ("Moderator", EClanPermission::Moderator),
    (
        "OwnerOfficerModerator",
        EClanPermission::OwnerOfficerModerator,
    ),
    ("AllMembers", EClanPermission::AllMembers),
    ("OGGGameOwner", EClanPermission::OGGGameOwner),
    ("NonMember", EClanPermission::NonMember),
    ("MemberAllowed", EClanPermission::MemberAllowed),
    ("ModeratorAllowed", EClanPermission::ModeratorAllowed),
    ("OfficerAllowed", EClanPermission::OfficerAllowed),
    ("OwnerAllowed", EClanPermission::OwnerAllowed),
    ("Anybody", EClanPermission::Anybody),
];

/// The `EChatPermission` members and the names they parse from.
const CHAT_PERMISSION_MEMBERS: &[(&str, EChatPermission)] = &[
    ("Close", EChatPermission::Close),
    ("Invite", EChatPermission::Invite),
    ("Talk", EChatPermission::Talk),
    ("Kick", EChatPermission::Kick),
    ("Mute", EChatPermission::Mute),
    ("SetMetadata", EChatPermission::SetMetadata),
    ("ChangePermissions", EChatPermission::ChangePermissions),
    ("Ban", EChatPermission::Ban),
    ("ChangeAccess", EChatPermission::ChangeAccess),
    (
        "EveryoneNotInClanDefault",
        EChatPermission::EveryoneNotInClanDefault,
    ),
    ("EveryoneDefault", EChatPermission::EveryoneDefault),
    ("MemberDefault", EChatPermission::MemberDefault),
    ("OfficerDefault", EChatPermission::OfficerDefault),
    ("OwnerDefault", EChatPermission::OwnerDefault),
    ("Mask", EChatPermission::Mask),
];

/// The most specific persona state flag in a raw bit set (the generated enum
/// can't hold a combination).
fn persona_state_flag_from_bits(bits: u32) -> EPersonaStateFlag {
    EPersonaStateFlag::from_value(bits as i32).unwrap_or_else(|| {
        EPersonaStateFlag::ALL
            .iter()
            .copied()
            .find(|flag| bits & (flag.value() as u32) != 0)
            .unwrap_or(EPersonaStateFlag::HasRichPresence)
    })
}

/// The most specific client persona state flag in a raw bit set.
fn client_persona_state_flag_from_bits(bits: u32) -> EClientPersonaStateFlag {
    EClientPersonaStateFlag::from_value(bits as i32).unwrap_or_else(|| {
        EClientPersonaStateFlag::ALL
            .iter()
            .copied()
            .find(|flag| bits & (flag.value() as u32) != 0)
            .unwrap_or(EClientPersonaStateFlag::Status)
    })
}

/// The most specific account flag in a raw bit set (the generated enum can't
/// hold a combination).
fn account_flags_from_bits(bits: u32) -> EAccountFlags {
    EAccountFlags::from_value(bits as i32).unwrap_or_else(|| {
        EAccountFlags::ALL
            .iter()
            .copied()
            .find(|flag| bits & (flag.value() as u32) != 0)
            .unwrap_or(EAccountFlags::NormalUser)
    })
}

/// A reader that hands out one byte at a time, so the binary decoder cannot
/// read ahead past the end of the message object it is parsing.
struct OneByteReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl std::io::Read for OneByteReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.position >= self.bytes.len() {
            return Ok(0);
        }

        buf[0] = self.bytes[self.position];
        self.position += 1;
        Ok(1)
    }
}

/// A member of a chat room.
#[derive(Clone, Debug)]
pub struct ChatMemberInfo {
    message_object: MessageObject,
}

impl ChatMemberInfo {
    /// Creates an empty chat member info.
    pub fn new() -> Self {
        Self {
            message_object: MessageObject::new(),
        }
    }

    /// Creates a chat member info from an existing key value set.
    pub fn from_key_values(key_values: KeyValue) -> Self {
        Self {
            message_object: MessageObject::with_key_values(key_values),
        }
    }

    /// Fills this in from the payload. Returns `false` if it couldn't be read.
    pub(crate) fn read_from_stream(&mut self, payload: &mut MsgBase) -> bool {
        let start = (payload.position as usize).min(payload.payload.len());
        let end = start
            .saturating_add(MAX_CHAT_MEMBER_INFO_BYTES)
            .min(payload.payload.len());

        let mut reader = OneByteReader {
            bytes: &payload.payload[start..end],
            position: 0,
        };
        let result = self.message_object.read_from_stream(&mut reader);

        payload.position = start as u64 + reader.position as u64;

        result
    }

    /// The key values backing this member info.
    pub fn key_values(&self) -> &KeyValue {
        self.message_object.key_values()
    }

    /// The clan permission details of this chat member.
    pub fn details(&self) -> EClanPermission {
        key_value_as_enum(
            self.key_values().get("Details"),
            CLAN_PERMISSION_MEMBERS,
            |member| member.value(),
        )
        .unwrap_or(EClanPermission::Nobody)
    }

    /// The permissions this user has with the chatroom.
    pub fn permissions(&self) -> EChatPermission {
        key_value_as_enum(
            self.key_values().get("Permissions"),
            CHAT_PERMISSION_MEMBERS,
            |member| member.value(),
        )
        .unwrap_or(EChatPermission::Close)
    }

    /// The [`SteamID`] of this user.
    pub fn steam_id(&self) -> SteamID {
        SteamID::from_id(self.key_values().get("SteamID").as_unsigned_long(0))
    }
}

/// Posted when someone's friend details (name, status, game, ...) change.
#[derive(Clone, Debug)]
pub struct PersonaStateCallback {
    job_id: JobID,
    status_flags: EClientPersonaStateFlag,
    status_flags_raw: u32,
    friend_id: SteamID,
    state: EPersonaState,
    state_flags: EPersonaStateFlag,
    state_flags_raw: u32,
    game_app_id: u32,
    game_id: GameID,
    game_name: String,
    game_server_ip: IpAddr,
    game_server_port: u32,
    query_port: u32,
    source_steam_id: SteamID,
    game_data_blob: Option<Vec<u8>>,
    name: String,
    avatar_hash: Option<Vec<u8>>,
    last_log_off: DateTime<Utc>,
    last_log_on: DateTime<Utc>,
    clan_rank: u32,
    clan_tag: String,
    online_session_instances: u32,
}

impl PersonaStateCallback {
    /// Builds the callback from a persona state entry sent by the server.
    pub(crate) fn new(friend: &c_msg_client_persona_state::Friend, status_flags: u32) -> Self {
        // The peer controls these strings; the cache copy is truncated in
        // handle_persona_state, so the announced copy must be bounded too.
        let bounded = |value: &Option<Vec<u8>>, max: usize| {
            value
                .as_ref()
                .map(|bytes| bytes.iter().take(max).copied().collect::<Vec<u8>>())
        };
        let bounded_str = |value: &Option<String>, max: usize| {
            value
                .as_deref()
                .map(|text| truncate_str(text, max))
                .unwrap_or_default()
        };

        Self {
            job_id: JobID::new(),
            status_flags: client_persona_state_flag_from_bits(status_flags),
            status_flags_raw: status_flags,
            friend_id: SteamID::from_id(friend.friendid.unwrap_or_default()),
            state: EPersonaState::from_value(friend.persona_state.unwrap_or_default() as i32)
                .unwrap_or(EPersonaState::Offline),
            state_flags: persona_state_flag_from_bits(
                friend.persona_state_flags.unwrap_or_default(),
            ),
            state_flags_raw: friend.persona_state_flags.unwrap_or_default(),
            game_app_id: friend.game_played_app_id.unwrap_or_default(),
            game_id: GameID::from_value(friend.gameid.unwrap_or_default()),
            game_name: bounded_str(&friend.game_name, MAX_GAME_NAME_LEN),
            game_server_ip: ip_address_from_msg(&CMsgIpAddress {
                ip: Some(c_msg_ip_address::Ip::V4(
                    friend.game_server_ip.unwrap_or_default(),
                )),
            })
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            game_server_port: friend.game_server_port.unwrap_or_default(),
            query_port: friend.query_port.unwrap_or_default(),
            source_steam_id: SteamID::from_id(friend.steamid_source.unwrap_or_default()),
            game_data_blob: bounded(&friend.game_data_blob, MAX_GAME_DATA_BLOB_LEN),
            name: bounded_str(&friend.player_name, MAX_PERSONA_NAME_LEN),
            avatar_hash: bounded(&friend.avatar_hash, MAX_AVATAR_HASH_LEN),
            last_log_off: date_time_from_unix_time(u64::from(
                friend.last_logoff.unwrap_or_default(),
            )),
            last_log_on: date_time_from_unix_time(u64::from(friend.last_logon.unwrap_or_default())),
            clan_rank: friend.clan_rank.unwrap_or_default(),
            clan_tag: bounded_str(&friend.clan_tag, MAX_PERSONA_NAME_LEN),
            online_session_instances: friend.online_session_instances.unwrap_or_default(),
        }
    }

    /// What changed.
    pub fn status_flags(&self) -> EClientPersonaStateFlag {
        self.status_flags
    }

    /// The raw status flag bits, which can hold a combination.
    pub fn status_flags_raw(&self) -> u32 {
        self.status_flags_raw
    }

    /// The friend ID.
    pub fn friend_id(&self) -> SteamID {
        self.friend_id
    }

    /// The state.
    pub fn state(&self) -> EPersonaState {
        self.state
    }

    /// The state flags.
    pub fn state_flags(&self) -> EPersonaStateFlag {
        self.state_flags
    }

    /// The raw state flag bits, which can hold a combination.
    pub fn state_flags_raw(&self) -> u32 {
        self.state_flags_raw
    }

    /// The game app ID.
    pub fn game_app_id(&self) -> u32 {
        self.game_app_id
    }

    /// The game ID.
    pub fn game_id(&self) -> GameID {
        self.game_id
    }

    /// The name of the game.
    pub fn game_name(&self) -> &str {
        &self.game_name
    }

    /// The game server IP.
    pub fn game_server_ip(&self) -> IpAddr {
        self.game_server_ip
    }

    /// The game server port.
    pub fn game_server_port(&self) -> u32 {
        self.game_server_port
    }

    /// The query port.
    pub fn query_port(&self) -> u32 {
        self.query_port
    }

    /// The source steam ID.
    pub fn source_steam_id(&self) -> SteamID {
        self.source_steam_id
    }

    /// The game data blob.
    pub fn game_data_blob(&self) -> Option<&[u8]> {
        self.game_data_blob.as_deref()
    }

    /// The name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The avatar hash.
    pub fn avatar_hash(&self) -> Option<&[u8]> {
        self.avatar_hash.as_deref()
    }

    /// The last log off.
    pub fn last_log_off(&self) -> DateTime<Utc> {
        self.last_log_off
    }

    /// The last log on.
    pub fn last_log_on(&self) -> DateTime<Utc> {
        self.last_log_on
    }

    /// The clan rank.
    pub fn clan_rank(&self) -> u32 {
        self.clan_rank
    }

    /// The clan tag.
    pub fn clan_tag(&self) -> &str {
        &self.clan_tag
    }

    /// The online session instances.
    pub fn online_session_instances(&self) -> u32 {
        self.online_session_instances
    }
}

impl CallbackMsg for PersonaStateCallback {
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

/// Posted when a clan's state changes.
#[derive(Clone, Debug)]
pub struct ClanStateCallback {
    job_id: JobID,
    clan_id: SteamID,
    account_flags: EAccountFlags,
    account_flags_raw: u32,
    chat_room_private: bool,
    clan_name: Option<String>,
    avatar_hash: Option<Vec<u8>>,
    member_total_count: u32,
    member_online_count: u32,
    member_chatting_count: u32,
    member_in_game_count: u32,
    events: Vec<ClanEvent>,
    announcements: Vec<ClanEvent>,
}

/// An event or announcement posted by a clan.
#[derive(Clone, Debug)]
pub struct ClanEvent {
    id: GlobalID,
    event_time: DateTime<Utc>,
    headline: String,
    game_id: GameID,
    just_posted: bool,
}

impl ClanEvent {
    /// Builds the event from its protobuf form.
    fn new(clan_event: &c_msg_client_clan_state::Event) -> Self {
        Self {
            id: GlobalID::from_value(clan_event.gid.unwrap_or_default()),
            event_time: date_time_from_unix_time(u64::from(
                clan_event.event_time.unwrap_or_default(),
            )),
            headline: truncate_str(
                clan_event.headline.as_deref().unwrap_or_default(),
                MAX_CLAN_EVENT_HEADLINE_LEN,
            ),
            game_id: GameID::from_value(clan_event.game_id.unwrap_or_default()),
            just_posted: clan_event.just_posted.unwrap_or_default(),
        }
    }

    /// The globally unique ID for this specific event.
    pub fn id(&self) -> GlobalID {
        self.id
    }

    /// The event time.
    pub fn event_time(&self) -> DateTime<Utc> {
        self.event_time
    }

    /// The headline of the event.
    pub fn headline(&self) -> &str {
        &self.headline
    }

    /// The [`GameID`] associated with this event, if any.
    pub fn game_id(&self) -> GameID {
        self.game_id
    }

    /// Whether this event was just posted.
    pub fn just_posted(&self) -> bool {
        self.just_posted
    }
}

impl ClanStateCallback {
    /// Builds the callback from a received `ClientClanState` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let clan_state = ClientMsgProtobuf::<CMsgClientClanState>::from_packet(packet_msg)?;
        let msg = &clan_state.body;

        let (clan_name, avatar_hash) = match &msg.name_info {
            Some(name_info) => (
                name_info
                    .clan_name
                    .as_deref()
                    .map(|name| truncate_str(name, MAX_CLAN_NAME_LEN)),
                name_info
                    .sha_avatar
                    .as_ref()
                    .map(|hash| hash.iter().take(MAX_AVATAR_HASH_LEN).copied().collect()),
            ),
            None => (None, None),
        };

        let (member_total_count, member_online_count, member_chatting_count, member_in_game_count) =
            match &msg.user_counts {
                Some(counts) => (
                    counts.members.unwrap_or_default(),
                    counts.online.unwrap_or_default(),
                    counts.chatting.unwrap_or_default(),
                    counts.in_game.unwrap_or_default(),
                ),
                None => (0, 0, 0, 0),
            };

        Ok(Self {
            job_id: JobID::new(),
            clan_id: SteamID::from_id(msg.steamid_clan.unwrap_or_default()),
            account_flags: account_flags_from_bits(msg.clan_account_flags.unwrap_or_default()),
            account_flags_raw: msg.clan_account_flags.unwrap_or_default(),
            chat_room_private: msg.chat_room_private.unwrap_or_default(),
            clan_name,
            avatar_hash,
            member_total_count,
            member_online_count,
            member_chatting_count,
            member_in_game_count,
            events: msg
                .events
                .iter()
                .take(MAX_CLAN_EVENTS)
                .map(ClanEvent::new)
                .collect(),
            announcements: msg
                .announcements
                .iter()
                .take(MAX_CLAN_EVENTS)
                .map(ClanEvent::new)
                .collect(),
        })
    }

    /// The [`SteamID`] of the clan that posted this state update.
    pub fn clan_id(&self) -> SteamID {
        self.clan_id
    }

    /// The account flags.
    pub fn account_flags(&self) -> EAccountFlags {
        self.account_flags
    }

    /// The raw account flag bits, which can hold a combination.
    pub fn account_flags_raw(&self) -> u32 {
        self.account_flags_raw
    }

    /// The privacy of the chat room.
    pub fn chat_room_private(&self) -> bool {
        self.chat_room_private
    }

    /// The name of the clan.
    pub fn clan_name(&self) -> Option<&str> {
        self.clan_name.as_deref()
    }

    /// The SHA-1 avatar hash.
    pub fn avatar_hash(&self) -> Option<&[u8]> {
        self.avatar_hash.as_deref()
    }

    /// The total number of members in this clan.
    pub fn member_total_count(&self) -> u32 {
        self.member_total_count
    }

    /// The number of members in this clan that are currently online.
    pub fn member_online_count(&self) -> u32 {
        self.member_online_count
    }

    /// The number of members in this clan that are currently chatting.
    pub fn member_chatting_count(&self) -> u32 {
        self.member_chatting_count
    }

    /// The number of members in this clan that are currently in-game.
    pub fn member_in_game_count(&self) -> u32 {
        self.member_in_game_count
    }

    /// Any events associated with this clan state update.
    pub fn events(&self) -> &[ClanEvent] {
        &self.events
    }

    /// Any announcements associated with this clan state update.
    pub fn announcements(&self) -> &[ClanEvent] {
        &self.announcements
    }
}

impl CallbackMsg for ClanStateCallback {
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

/// Posted when the client receives its friends list.
#[derive(Clone, Debug)]
pub struct FriendsListCallback {
    job_id: JobID,
    incremental: bool,
    friend_list: Vec<Friend>,
}

/// A single entry in the friends list.
#[derive(Clone, Debug)]
pub struct Friend {
    steam_id: SteamID,
    relationship: EFriendRelationship,
}

impl Friend {
    /// Builds the entry from its protobuf form.
    fn new(friend: &c_msg_client_friends_list::Friend) -> Self {
        Self {
            steam_id: SteamID::from_id(friend.ulfriendid.unwrap_or_default()),
            relationship: EFriendRelationship::from_value(
                friend.efriendrelationship.unwrap_or_default() as i32,
            )
            .unwrap_or(EFriendRelationship::None),
        }
    }

    /// The SteamID of the friend.
    pub fn steam_id(&self) -> SteamID {
        self.steam_id
    }

    /// The relationship to this friend.
    pub fn relationship(&self) -> EFriendRelationship {
        self.relationship
    }
}

impl FriendsListCallback {
    /// Builds the callback from a received `ClientFriendsList` message.
    pub(crate) fn from_body(msg: &CMsgClientFriendsList) -> Self {
        Self {
            job_id: JobID::new(),
            incremental: msg.bincremental.unwrap_or_default(),
            friend_list: msg
                .friends
                .iter()
                .take(MAX_FRIENDS_LIST_ENTRIES)
                .map(Friend::new)
                .collect(),
        }
    }

    /// Whether this is an incremental update (only the changes) rather than
    /// the full list.
    pub fn incremental(&self) -> bool {
        self.incremental
    }

    /// The friend list.
    pub fn friend_list(&self) -> &[Friend] {
        &self.friend_list
    }
}

impl CallbackMsg for FriendsListCallback {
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

/// Posted when a message from a friend arrives.
#[derive(Clone, Debug)]
pub struct FriendMsgCallback {
    job_id: JobID,
    sender: SteamID,
    entry_type: EChatEntryType,
    from_limited_account: bool,
    message: Option<String>,
}

impl FriendMsgCallback {
    /// Builds the callback from a received `ClientFriendMsgIncoming` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let friend_msg = ClientMsgProtobuf::<CMsgClientFriendMsgIncoming>::from_packet(packet_msg)?;
        let msg = &friend_msg.body;

        Ok(Self {
            job_id: JobID::new(),
            sender: SteamID::from_id(msg.steamid_from.unwrap_or_default()),
            entry_type: EChatEntryType::from_value(msg.chat_entry_type.unwrap_or_default())
                .unwrap_or(EChatEntryType::Invalid),
            from_limited_account: msg.from_limited_account.unwrap_or_default(),
            message: msg.message.as_ref().map(|data| {
                truncate_str(
                    String::from_utf8_lossy(data).trim_end_matches('\0'),
                    MAX_CHAT_MESSAGE_LEN,
                )
            }),
        })
    }

    /// The sender.
    pub fn sender(&self) -> SteamID {
        self.sender
    }

    /// The chat entry type.
    pub fn entry_type(&self) -> EChatEntryType {
        self.entry_type
    }

    /// Whether the message is from a limited account.
    pub fn from_limited_account(&self) -> bool {
        self.from_limited_account
    }

    /// The message.
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

impl CallbackMsg for FriendMsgCallback {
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

/// Posted when a message we sent from another session is echoed back to us.
#[derive(Clone, Debug)]
pub struct FriendMsgEchoCallback {
    job_id: JobID,
    recipient: SteamID,
    entry_type: EChatEntryType,
    from_limited_account: bool,
    message: Option<String>,
}

impl FriendMsgEchoCallback {
    /// Builds the callback from a received `ClientFriendMsgIncoming` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let friend_echo_msg =
            ClientMsgProtobuf::<CMsgClientFriendMsgIncoming>::from_packet(packet_msg)?;
        let msg = &friend_echo_msg.body;

        Ok(Self {
            job_id: JobID::new(),
            recipient: SteamID::from_id(msg.steamid_from.unwrap_or_default()),
            entry_type: EChatEntryType::from_value(msg.chat_entry_type.unwrap_or_default())
                .unwrap_or(EChatEntryType::Invalid),
            from_limited_account: msg.from_limited_account.unwrap_or_default(),
            message: msg.message.as_ref().map(|data| {
                truncate_str(
                    String::from_utf8_lossy(data).trim_end_matches('\0'),
                    MAX_CHAT_MESSAGE_LEN,
                )
            }),
        })
    }

    /// The recipient.
    pub fn recipient(&self) -> SteamID {
        self.recipient
    }

    /// The chat entry type.
    pub fn entry_type(&self) -> EChatEntryType {
        self.entry_type
    }

    /// Whether the message is from a limited account.
    pub fn from_limited_account(&self) -> bool {
        self.from_limited_account
    }

    /// The message.
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

impl CallbackMsg for FriendMsgEchoCallback {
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

/// Posted with the message history of a friend.
#[derive(Clone, Debug)]
pub struct FriendMsgHistoryCallback {
    job_id: JobID,
    result: EResult,
    steam_id: SteamID,
    messages: Vec<FriendMessage>,
}

/// A single message sent to or received from a friend.
#[derive(Clone, Debug)]
pub struct FriendMessage {
    steam_id: SteamID,
    unread: bool,
    message: String,
    timestamp: DateTime<Utc>,
}

impl FriendMessage {
    /// The SteamID of the user that wrote the message.
    pub fn steam_id(&self) -> SteamID {
        self.steam_id
    }

    /// Whether the message hasn't been read yet, i.e. it's an offline message.
    pub fn unread(&self) -> bool {
        self.unread
    }

    /// The actual message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The time (in UTC) when the message was sent.
    pub fn timestamp(&self) -> DateTime<Utc> {
        self.timestamp
    }
}

impl FriendMsgHistoryCallback {
    /// Builds the callback from a `ClientChatGetFriendMessageHistoryResponse`.
    pub(crate) fn new(
        msg: &CMsgClientChatGetFriendMessageHistoryResponse,
        universe: EUniverse,
    ) -> Self {
        let messages = msg
            .messages
            .iter()
            .take(MAX_FRIEND_MSG_HISTORY)
            .map(|m| {
                let sender_id = SteamID::from_parts(
                    EAccountType::Individual,
                    universe,
                    m.accountid.unwrap_or_default(),
                );
                let timestamp =
                    date_time_from_unix_time(u64::from(m.timestamp.unwrap_or_default()));

                FriendMessage {
                    steam_id: sender_id,
                    unread: m.unread.unwrap_or_default(),
                    message: truncate_str(
                        m.message.as_deref().unwrap_or_default(),
                        MAX_CHAT_MESSAGE_LEN,
                    ),
                    timestamp,
                }
            })
            .collect();

        Self {
            job_id: JobID::new(),
            result: EResult::from_value(msg.success.unwrap_or_default() as i32)
                .unwrap_or(EResult::Invalid),
            steam_id: SteamID::from_id(msg.steamid.unwrap_or_default()),
            messages,
        }
    }

    /// The result of the request.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The SteamID of the user with whom these messages were exchanged.
    pub fn steam_id(&self) -> SteamID {
        self.steam_id
    }

    /// The messages exchanged with the user. Offline messages have
    /// [`FriendMessage::unread`] set.
    pub fn messages(&self) -> &[FriendMessage] {
        &self.messages
    }
}

impl CallbackMsg for FriendMsgHistoryCallback {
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

/// Posted in response to adding a user to the friends list.
#[derive(Clone, Debug)]
pub struct FriendAddedCallback {
    job_id: JobID,
    result: EResult,
    steam_id: SteamID,
    persona_name: String,
}

impl FriendAddedCallback {
    /// Builds the callback from a received `ClientAddFriendResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let friend_response =
            ClientMsgProtobuf::<CMsgClientAddFriendResponse>::from_packet(packet_msg)?;
        let msg = &friend_response.body;

        Ok(Self {
            job_id: JobID::new(),
            result: EResult::from_value(msg.eresult.unwrap_or_default())
                .unwrap_or(EResult::Invalid),
            steam_id: SteamID::from_id(msg.steam_id_added.unwrap_or_default()),
            persona_name: truncate_str(
                msg.persona_name_added.as_deref().unwrap_or_default(),
                MAX_PERSONA_NAME_LEN,
            ),
        })
    }

    /// The result of the request.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The SteamID of the friend that was added.
    pub fn steam_id(&self) -> SteamID {
        self.steam_id
    }

    /// The persona name of the friend.
    pub fn persona_name(&self) -> &str {
        &self.persona_name
    }
}

impl CallbackMsg for FriendAddedCallback {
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

/// Posted in response to trying to join a chat.
#[derive(Clone, Debug)]
pub struct ChatEnterCallback {
    job_id: JobID,
    chat_id: SteamID,
    friend_id: SteamID,
    chat_room_type: EChatRoomType,
    owner_id: SteamID,
    clan_id: SteamID,
    chat_flags: u8,
    enter_response: EChatRoomEnterResponse,
    num_chat_members: i32,
    chat_room_name: String,
    chat_members: Option<Vec<ChatMemberInfo>>,
}

impl ChatEnterCallback {
    /// The chat room id of a received `ClientChatEnter` message, read from the
    /// header without copying the payload or decoding the member list.
    pub(crate) fn chat_id_from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<SteamID> {
        let data = packet_msg.get_data();
        let mut reader = Reader::new(data);
        let _header = ExtendedClientMsgHdr::read(&mut reader)?;
        let body = MsgClientChatEnter::read(&mut reader)?;
        Ok(SteamID::from_id(body.steam_id_chat))
    }

    /// Builds the callback from a received `ClientChatEnter` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let chat_enter = ClientMsg::<MsgClientChatEnter>::from_packet(packet_msg)?;
        let (
            steam_id_chat,
            steam_id_friend,
            chat_room_type,
            steam_id_owner,
            steam_id_clan,
            chat_flags,
            enter_response,
            num_members,
        ) = {
            let msg = &chat_enter.body;
            (
                msg.steam_id_chat,
                msg.steam_id_friend,
                msg.chat_room_type,
                msg.steam_id_owner,
                msg.steam_id_clan,
                msg.chat_flags,
                msg.enter_response,
                msg.num_members,
            )
        };

        let mut payload = chat_enter.payload;

        // The Steam client always reads the chat room name, whatever the
        // enter response is.
        let chat_room_name =
            truncate_str(&payload.read_null_term_string()?, MAX_CHAT_ROOM_NAME_LEN);

        let mut chat_members = None;
        if enter_response == EChatRoomEnterResponse::Success {
            // The rest of the payload is only there if entering succeeded.
            // `num_members` is peer-controlled, so the loop is capped and
            // bounded by the payload: it stops when the payload is exhausted,
            // when a member fails to parse, or when an iteration consumes
            // nothing.
            let mut members = Vec::new();
            let max_members = num_members.max(0).min(MAX_CHAT_MEMBERS as i32);
            for _ in 0..max_members {
                if payload.position >= payload.payload.len() as u64 {
                    break;
                }

                let mut member_info = ChatMemberInfo::new();
                let before = payload.position;
                if !member_info.read_from_stream(&mut payload) || payload.position == before {
                    break;
                }

                members.push(member_info);
            }
            chat_members = Some(members);
        }

        Ok(Self {
            job_id: JobID::new(),
            chat_id: SteamID::from_id(steam_id_chat),
            friend_id: SteamID::from_id(steam_id_friend),
            chat_room_type,
            owner_id: SteamID::from_id(steam_id_owner),
            clan_id: SteamID::from_id(steam_id_clan),
            chat_flags,
            enter_response,
            num_chat_members: num_members,
            chat_room_name,
            chat_members,
        })
    }

    /// The SteamID of the chat room.
    pub fn chat_id(&self) -> SteamID {
        self.chat_id
    }

    /// The friend ID.
    pub fn friend_id(&self) -> SteamID {
        self.friend_id
    }

    /// The type of the chat room.
    pub fn chat_room_type(&self) -> EChatRoomType {
        self.chat_room_type
    }

    /// The SteamID of the chat room owner.
    pub fn owner_id(&self) -> SteamID {
        self.owner_id
    }

    /// The SteamID of the clan that owns this chat room.
    pub fn clan_id(&self) -> SteamID {
        self.clan_id
    }

    /// The chat flags.
    pub fn chat_flags(&self) -> u8 {
        self.chat_flags
    }

    /// The chat enter response.
    pub fn enter_response(&self) -> EChatRoomEnterResponse {
        self.enter_response
    }

    /// The number of users currently in this chat room.
    pub fn num_chat_members(&self) -> i32 {
        self.num_chat_members
    }

    /// The name of the chat room.
    pub fn chat_room_name(&self) -> &str {
        &self.chat_room_name
    }

    /// The members of the chat room.
    pub fn chat_members(&self) -> Option<&[ChatMemberInfo]> {
        self.chat_members.as_deref()
    }
}

impl CallbackMsg for ChatEnterCallback {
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

/// Posted when a chat room message arrives.
#[derive(Clone, Debug)]
pub struct ChatMsgCallback {
    job_id: JobID,
    chatter_id: SteamID,
    chat_room_id: SteamID,
    chat_msg_type: EChatEntryType,
    message: String,
}

impl ChatMsgCallback {
    /// Builds the callback from a received `ClientChatMsg` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let chat_msg = ClientMsg::<MsgClientChatMsg>::from_packet(packet_msg)?;
        let msg = &chat_msg.body;

        let message = truncate_str(
            String::from_utf8_lossy(&chat_msg.payload.payload).trim_end_matches('\0'),
            MAX_CHAT_MESSAGE_LEN,
        );

        Ok(Self {
            job_id: JobID::new(),
            chatter_id: SteamID::from_id(msg.steam_id_chatter),
            chat_room_id: SteamID::from_id(msg.steam_id_chat_room),
            chat_msg_type: msg.chat_msg_type,
            message,
        })
    }

    /// The SteamID of the chatter.
    pub fn chatter_id(&self) -> SteamID {
        self.chatter_id
    }

    /// The SteamID of the chat room.
    pub fn chat_room_id(&self) -> SteamID {
        self.chat_room_id
    }

    /// The chat entry type.
    pub fn chat_msg_type(&self) -> EChatEntryType {
        self.chat_msg_type
    }

    /// The message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl CallbackMsg for ChatMsgCallback {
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

/// Posted when chat member info arrives.
#[derive(Clone, Debug)]
pub struct ChatMemberInfoCallback {
    job_id: JobID,
    chat_room_id: SteamID,
    info_type: EChatInfoType,
    state_change_info: Option<StateChangeDetails>,
}

/// What changed about a chat member.
#[derive(Clone, Debug)]
pub struct StateChangeDetails {
    chatter_acted_on: SteamID,
    state_change: EChatMemberStateChange,
    chatter_acted_by: SteamID,
    member_info: Option<ChatMemberInfo>,
}

impl StateChangeDetails {
    /// Reads the state change from the payload.
    fn from_payload(payload: &mut MsgBase) -> SteamResult<Self> {
        let chatter_acted_on = SteamID::from_id(payload.read_u64()?);
        let state_change = EChatMemberStateChange::from_value(payload.read_i32()?)
            .unwrap_or(EChatMemberStateChange::Entered);
        let chatter_acted_by = SteamID::from_id(payload.read_u64()?);

        let member_info = if state_change == EChatMemberStateChange::Entered {
            let mut member_info = ChatMemberInfo::new();
            if member_info.read_from_stream(payload) {
                Some(member_info)
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            chatter_acted_on,
            state_change,
            chatter_acted_by,
            member_info,
        })
    }

    /// The SteamID of the chatter that was acted on.
    pub fn chatter_acted_on(&self) -> SteamID {
        self.chatter_acted_on
    }

    /// The state change for the acted on SteamID.
    pub fn state_change(&self) -> EChatMemberStateChange {
        self.state_change
    }

    /// The SteamID of whoever acted on [`StateChangeDetails::chatter_acted_on`].
    pub fn chatter_acted_by(&self) -> SteamID {
        self.chatter_acted_by
    }

    /// The member info of a user who joined the room. Only set when
    /// [`StateChangeDetails::state_change`] is [`EChatMemberStateChange::Entered`].
    pub fn member_info(&self) -> Option<&ChatMemberInfo> {
        self.member_info.as_ref()
    }
}

impl ChatMemberInfoCallback {
    /// Builds the callback from a received `ClientChatMemberInfo` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let memb_info = ClientMsg::<MsgClientChatMemberInfo>::from_packet(packet_msg)?;
        let (steam_id_chat, info_type) = {
            let msg = &memb_info.body;
            (msg.steam_id_chat, msg.r#type)
        };

        let state_change_info = match info_type {
            EChatInfoType::StateChange => {
                let mut payload = memb_info.payload;
                Some(StateChangeDetails::from_payload(&mut payload)?)
            }
            _ => None,
        };

        Ok(Self {
            job_id: JobID::new(),
            chat_room_id: SteamID::from_id(steam_id_chat),
            info_type,
            state_change_info,
        })
    }

    /// The SteamID of the chat room.
    pub fn chat_room_id(&self) -> SteamID {
        self.chat_room_id
    }

    /// The info type.
    pub fn info_type(&self) -> EChatInfoType {
        self.info_type
    }

    /// The state change, for [`EChatInfoType::StateChange`] updates.
    pub fn state_change_info(&self) -> Option<&StateChangeDetails> {
        self.state_change_info.as_ref()
    }
}

impl CallbackMsg for ChatMemberInfoCallback {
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

/// Posted when chat room info arrives.
#[derive(Clone, Debug)]
pub struct ChatRoomInfoCallback {
    job_id: JobID,
    chat_room_id: SteamID,
    info_type: EChatInfoType,
}

impl ChatRoomInfoCallback {
    /// Builds the callback from a received `ClientChatRoomInfo` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let room_info = ClientMsg::<MsgClientChatRoomInfo>::from_packet(packet_msg)?;
        let msg = &room_info.body;

        Ok(Self {
            job_id: JobID::new(),
            chat_room_id: SteamID::from_id(msg.steam_id_chat),
            info_type: msg.r#type,
        })
    }

    /// The SteamID of the chat room.
    pub fn chat_room_id(&self) -> SteamID {
        self.chat_room_id
    }

    /// The info type.
    pub fn info_type(&self) -> EChatInfoType {
        self.info_type
    }
}

impl CallbackMsg for ChatRoomInfoCallback {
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

/// Posted when a chat action has completed.
#[derive(Clone, Debug)]
pub struct ChatActionResultCallback {
    job_id: JobID,
    chat_room_id: SteamID,
    chatter_id: SteamID,
    action: EChatAction,
    result: EChatActionResult,
}

impl ChatActionResultCallback {
    /// Builds the callback from a received `ClientChatActionResult` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let action_result = ClientMsg::<MsgClientChatActionResult>::from_packet(packet_msg)?;
        let result = &action_result.body;

        Ok(Self {
            job_id: JobID::new(),
            chat_room_id: SteamID::from_id(result.steam_id_chat),
            chatter_id: SteamID::from_id(result.steam_id_user_acted_on),
            action: result.chat_action,
            result: result.action_result,
        })
    }

    /// The SteamID of the chat room the action was performed in.
    pub fn chat_room_id(&self) -> SteamID {
        self.chat_room_id
    }

    /// The SteamID of the chat member the action was performed on.
    pub fn chatter_id(&self) -> SteamID {
        self.chatter_id
    }

    /// The chat action that was performed.
    pub fn action(&self) -> EChatAction {
        self.action
    }

    /// The result of the chat action.
    pub fn result(&self) -> EChatActionResult {
        self.result
    }
}

impl CallbackMsg for ChatActionResultCallback {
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

/// Posted when a chat invite arrives.
#[derive(Clone, Debug)]
pub struct ChatInviteCallback {
    job_id: JobID,
    invited_id: SteamID,
    chat_room_id: SteamID,
    patron_id: SteamID,
    chat_room_type: EChatRoomType,
    friend_chat_id: SteamID,
    chat_room_name: String,
    game_id: GameID,
}

impl ChatInviteCallback {
    /// Builds the callback from a received `ClientChatInvite` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let chat_invite = ClientMsgProtobuf::<CMsgClientChatInvite>::from_packet(packet_msg)?;
        let invite = &chat_invite.body;

        Ok(Self {
            job_id: JobID::new(),
            invited_id: SteamID::from_id(invite.steam_id_invited.unwrap_or_default()),
            chat_room_id: SteamID::from_id(invite.steam_id_chat.unwrap_or_default()),
            patron_id: SteamID::from_id(invite.steam_id_patron.unwrap_or_default()),
            chat_room_type: EChatRoomType::from_value(invite.chatroom_type.unwrap_or_default())
                .unwrap_or(EChatRoomType::Friend),
            friend_chat_id: SteamID::from_id(invite.steam_id_friend_chat.unwrap_or_default()),
            chat_room_name: truncate_str(
                invite.chat_name.as_deref().unwrap_or_default(),
                MAX_CHAT_ROOM_NAME_LEN,
            ),
            game_id: GameID::from_value(invite.game_id.unwrap_or_default()),
        })
    }

    /// The SteamID of the user who was invited to the chat.
    pub fn invited_id(&self) -> SteamID {
        self.invited_id
    }

    /// The chat room SteamID.
    pub fn chat_room_id(&self) -> SteamID {
        self.chat_room_id
    }

    /// The SteamID of the user who performed the invitation.
    pub fn patron_id(&self) -> SteamID {
        self.patron_id
    }

    /// The chat room type.
    pub fn chat_room_type(&self) -> EChatRoomType {
        self.chat_room_type
    }

    /// The SteamID of the chat friend.
    pub fn friend_chat_id(&self) -> SteamID {
        self.friend_chat_id
    }

    /// The name of the chat room.
    pub fn chat_room_name(&self) -> &str {
        &self.chat_room_name
    }

    /// The GameID associated with this chat room, if it's a game lobby.
    pub fn game_id(&self) -> GameID {
        self.game_id
    }
}

impl CallbackMsg for ChatInviteCallback {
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

/// Posted in response to ignoring (or unignoring) a friend.
#[derive(Clone, Debug)]
pub struct IgnoreFriendCallback {
    job_id: JobID,
    result: EResult,
}

impl IgnoreFriendCallback {
    /// Builds the callback from a received `ClientSetIgnoreFriendResponse` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response = ClientMsg::<MsgClientSetIgnoreFriendResponse>::from_packet(packet_msg)?;

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            result: response.body.result,
        })
    }

    /// The result of ignoring a friend.
    pub fn result(&self) -> EResult {
        self.result
    }
}

impl CallbackMsg for IgnoreFriendCallback {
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

/// Posted in response to requesting a user's profile info.
#[derive(Clone, Debug)]
pub struct ProfileInfoCallback {
    job_id: JobID,
    result: EResult,
    steam_id: SteamID,
    time_created: DateTime<Utc>,
    real_name: String,
    city_name: String,
    state_name: String,
    country_name: String,
    headline: String,
    summary: String,
}

impl ProfileInfoCallback {
    /// Builds the callback from a `ClientFriendProfileInfoResponse`.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response_msg =
            ClientMsgProtobuf::<CMsgClientFriendProfileInfoResponse>::from_packet(packet_msg)?;
        let response = &response_msg.body;

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            result: EResult::from_value(response.eresult.unwrap_or_default())
                .unwrap_or(EResult::Invalid),
            steam_id: SteamID::from_id(response.steamid_friend.unwrap_or_default()),
            time_created: date_time_from_unix_time(u64::from(
                response.time_created.unwrap_or_default(),
            )),
            real_name: truncate_str(
                response.real_name.as_deref().unwrap_or_default(),
                MAX_PROFILE_INFO_TEXT_LEN,
            ),
            city_name: truncate_str(
                response.city_name.as_deref().unwrap_or_default(),
                MAX_PROFILE_INFO_TEXT_LEN,
            ),
            state_name: truncate_str(
                response.state_name.as_deref().unwrap_or_default(),
                MAX_PROFILE_INFO_TEXT_LEN,
            ),
            country_name: truncate_str(
                response.country_name.as_deref().unwrap_or_default(),
                MAX_PROFILE_INFO_TEXT_LEN,
            ),
            headline: truncate_str(
                response.headline.as_deref().unwrap_or_default(),
                MAX_PROFILE_INFO_TEXT_LEN,
            ),
            summary: truncate_str(
                response.summary.as_deref().unwrap_or_default(),
                MAX_PROFILE_SUMMARY_LEN,
            ),
        })
    }

    /// The result of requesting profile info.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The [`SteamID`] this info belongs to.
    pub fn steam_id(&self) -> SteamID {
        self.steam_id
    }

    /// The time this account was created.
    pub fn time_created(&self) -> DateTime<Utc> {
        self.time_created
    }

    /// The real name.
    pub fn real_name(&self) -> &str {
        &self.real_name
    }

    /// The name of the city.
    pub fn city_name(&self) -> &str {
        &self.city_name
    }

    /// The name of the state.
    pub fn state_name(&self) -> &str {
        &self.state_name
    }

    /// The name of the country.
    pub fn country_name(&self) -> &str {
        &self.country_name
    }

    /// The headline.
    pub fn headline(&self) -> &str {
        &self.headline
    }

    /// The summary.
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

impl CallbackMsg for ProfileInfoCallback {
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

/// Posted in response to
/// [`SteamFriends::set_persona_name`](crate::steam::handlers::steam_friends::steam_friends::SteamFriends::set_persona_name)
/// or [`SteamFriends::set_persona_state`](crate::steam::handlers::steam_friends::steam_friends::SteamFriends::set_persona_state).
#[derive(Clone, Debug)]
pub struct PersonaChangeCallback {
    job_id: JobID,
    result: EResult,
    name: String,
}

impl PersonaChangeCallback {
    /// Builds the callback from a received `ClientPersonaChangeResponse` message.
    pub(crate) fn new(job_id: JobID, msg: &CMsgPersonaChangeResponse) -> Self {
        Self {
            job_id,
            result: EResult::from_value(msg.result.unwrap_or_default() as i32)
                .unwrap_or(EResult::Invalid),
            name: truncate_str(
                msg.player_name.as_deref().unwrap_or_default(),
                MAX_PERSONA_NAME_LEN,
            ),
        }
    }

    /// The result of changing this client's persona information.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// Our name, according to Steam.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl CallbackMsg for PersonaChangeCallback {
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
    use steamkit_protos::steam::c_msg_client_chat_get_friend_message_history_response;

    fn proto_packet<T>(e_msg: EMsg, body: T) -> PacketClientMsgProtobuf
    where
        T: prost::Message + Default,
    {
        let mut msg = ClientMsgProtobuf::<T>::new(e_msg);
        msg.set_body(body);

        PacketClientMsgProtobuf::new(e_msg, msg.serialize())
            .expect("the crafted message must serialize into a packet")
    }

    #[test]
    fn chat_enter_with_huge_member_count_and_empty_payload_returns_no_members() {
        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = i32::MAX;
        msg.payload.write_null_term_string("room");

        let packet = PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet");

        let callback =
            ChatEnterCallback::from_packet(&packet).expect("the chat enter callback must parse");

        assert_eq!(
            callback.num_chat_members(),
            i32::MAX,
            "the header-reported member count is kept"
        );
        assert!(
            callback
                .chat_members()
                .expect("a successful enter has a member list")
                .is_empty(),
            "no members are parsed from an empty payload"
        );
    }

    #[test]
    fn chat_enter_stops_at_a_truncated_member() {
        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = 3;
        msg.payload.write_null_term_string("room");
        // Not a valid MessageObject; parsing it must fail without looping.
        msg.payload.write_bytes(&[0x01, 0x02]);

        let packet = PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet");

        let callback =
            ChatEnterCallback::from_packet(&packet).expect("the chat enter callback must parse");

        assert!(callback
            .chat_members()
            .expect("a successful enter has a member list")
            .is_empty());
    }

    #[test]
    fn chat_member_info_callback_keeps_no_member_on_a_failed_parse() {
        let mut msg = ClientMsg::<MsgClientChatMemberInfo>::new(EMsg::ClientChatMemberInfo);
        msg.body.r#type = EChatInfoType::StateChange;
        msg.payload.write_u64(1);
        msg.payload
            .write_i32(EChatMemberStateChange::Entered.value());
        msg.payload.write_u64(2);
        // The member info that follows is truncated.
        msg.payload.write_bytes(&[0x01]);

        let packet = PacketClientMsg::new(EMsg::ClientChatMemberInfo, msg.serialize())
            .expect("the crafted member info message must serialize into a packet");

        let callback = ChatMemberInfoCallback::from_packet(&packet)
            .expect("the member info callback must parse");
        let state_change = callback
            .state_change_info()
            .expect("a state change message has state change details");

        assert!(state_change.member_info().is_none());
    }

    fn chat_member_blob(steam_id: u64) -> Vec<u8> {
        let mut key_values = KeyValue::with_name("MessageObject");
        key_values
            .children_mut()
            .push(KeyValue::with_name_and_value(
                "SteamID",
                steam_id.to_string(),
            ));

        let mut blob = Vec::new();
        MessageObject::with_key_values(key_values)
            .write_to_stream(&mut blob)
            .expect("a message object writes as binary");
        blob
    }

    #[test]
    fn chat_enter_caps_parsed_members() {
        const BASE_ID: u64 = 76561197960265728;

        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = i32::MAX;
        msg.payload.write_null_term_string("room");

        for index in 0..MAX_CHAT_MEMBERS + 10 {
            msg.payload
                .write_bytes(&chat_member_blob(BASE_ID + index as u64));
        }

        let packet = PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet");

        let callback =
            ChatEnterCallback::from_packet(&packet).expect("the chat enter callback must parse");
        let members = callback
            .chat_members()
            .expect("a successful enter has a member list");

        assert_eq!(members.len(), MAX_CHAT_MEMBERS);
        assert_eq!(members[0].steam_id(), SteamID::from_id(BASE_ID));
        assert_eq!(members[1].steam_id(), SteamID::from_id(BASE_ID + 1));
        assert_eq!(
            members[MAX_CHAT_MEMBERS - 1].steam_id(),
            SteamID::from_id(BASE_ID + MAX_CHAT_MEMBERS as u64 - 1)
        );
    }

    #[test]
    fn chat_member_info_callback_parses_an_entered_member() {
        let steam_id = 76561197960265728u64;
        let blob = chat_member_blob(steam_id);

        let mut msg = ClientMsg::<MsgClientChatMemberInfo>::new(EMsg::ClientChatMemberInfo);
        msg.body.r#type = EChatInfoType::StateChange;
        msg.payload.write_u64(steam_id);
        msg.payload
            .write_i32(EChatMemberStateChange::Entered.value());
        msg.payload.write_u64(steam_id);
        msg.payload.write_bytes(&blob);

        let packet = PacketClientMsg::new(EMsg::ClientChatMemberInfo, msg.serialize())
            .expect("the crafted member info message must serialize into a packet");

        let callback = ChatMemberInfoCallback::from_packet(&packet)
            .expect("the member info callback must parse");
        let member = callback
            .state_change_info()
            .and_then(|info| info.member_info())
            .expect("the entered member is parsed");
        assert_eq!(member.steam_id(), SteamID::from_id(steam_id));
    }

    #[test]
    fn chat_member_info_is_bounded_by_its_slice() {
        let mut key_values = KeyValue::with_name("MessageObject");
        key_values
            .children_mut()
            .push(KeyValue::with_name_and_value(
                "SteamID",
                "a".repeat(MAX_CHAT_MEMBER_INFO_BYTES + 1024),
            ));

        let mut blob = Vec::new();
        MessageObject::with_key_values(key_values)
            .write_to_stream(&mut blob)
            .expect("a message object writes as binary");
        assert!(blob.len() > MAX_CHAT_MEMBER_INFO_BYTES);

        let mut msg = ClientMsg::<MsgClientChatMemberInfo>::new(EMsg::ClientChatMemberInfo);
        msg.body.r#type = EChatInfoType::StateChange;
        msg.payload.write_u64(1);
        msg.payload
            .write_i32(EChatMemberStateChange::Entered.value());
        msg.payload.write_u64(2);
        msg.payload.write_bytes(&blob);

        let packet = PacketClientMsg::new(EMsg::ClientChatMemberInfo, msg.serialize())
            .expect("the crafted member info message must serialize into a packet");

        let callback = ChatMemberInfoCallback::from_packet(&packet)
            .expect("the member info callback must parse");
        let state_change = callback
            .state_change_info()
            .expect("a state change message has state change details");

        assert!(state_change.member_info().is_none());
    }

    #[test]
    fn chat_enter_chat_id_is_read_without_decoding_members() {
        let chat_id = 76561198000000123u64;

        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.steam_id_chat = chat_id;
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = i32::MAX;
        msg.payload.write_null_term_string("room");
        // Junk in the member section must not matter to the header-only read.
        msg.payload.write_bytes(&[0x00; 32 * 1024]);

        let packet = PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet");

        assert_eq!(
            ChatEnterCallback::chat_id_from_packet(&packet)
                .expect("the chat id is read from the header"),
            SteamID::from_id(chat_id)
        );
    }

    fn clan_event(headline: &str) -> c_msg_client_clan_state::Event {
        c_msg_client_clan_state::Event {
            headline: Some(headline.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn profile_info_callback_fields_are_bounded() {
        let long_text = "t".repeat(MAX_PROFILE_INFO_TEXT_LEN * 2);
        let packet = proto_packet(
            EMsg::ClientFriendProfileInfoResponse,
            CMsgClientFriendProfileInfoResponse {
                eresult: Some(1),
                steamid_friend: Some(1),
                time_created: Some(0),
                real_name: Some("r".repeat(MAX_PROFILE_INFO_TEXT_LEN * 2)),
                city_name: Some(long_text.clone()),
                state_name: Some(long_text.clone()),
                country_name: Some(long_text),
                headline: Some("€".repeat(MAX_PROFILE_INFO_TEXT_LEN)),
                summary: Some("s".repeat(MAX_PROFILE_SUMMARY_LEN * 2)),
            },
        );

        let callback =
            ProfileInfoCallback::from_packet(&packet).expect("the profile callback must parse");

        assert_eq!(callback.real_name().len(), MAX_PROFILE_INFO_TEXT_LEN);
        assert_eq!(callback.city_name().len(), MAX_PROFILE_INFO_TEXT_LEN);
        assert_eq!(callback.state_name().len(), MAX_PROFILE_INFO_TEXT_LEN);
        assert_eq!(callback.country_name().len(), MAX_PROFILE_INFO_TEXT_LEN);
        assert!(callback.headline().len() <= MAX_PROFILE_INFO_TEXT_LEN);
        assert_eq!(callback.headline().len(), MAX_PROFILE_INFO_TEXT_LEN - 1);
        assert!("€"
            .repeat(MAX_PROFILE_INFO_TEXT_LEN)
            .starts_with(callback.headline()));
        assert_eq!(callback.summary().len(), MAX_PROFILE_SUMMARY_LEN);
    }

    #[test]
    fn clan_state_callback_fields_are_bounded() {
        let long_headline = "h".repeat(MAX_CLAN_EVENT_HEADLINE_LEN * 2);
        let events = (0..MAX_CLAN_EVENTS + 10)
            .map(|_| clan_event(&long_headline))
            .collect();
        let announcements = (0..MAX_CLAN_EVENTS + 10)
            .map(|_| clan_event(&long_headline))
            .collect();
        let packet = proto_packet(
            EMsg::ClientClanState,
            CMsgClientClanState {
                steamid_clan: Some(1),
                name_info: Some(c_msg_client_clan_state::NameInfo {
                    clan_name: Some("c".repeat(MAX_CLAN_NAME_LEN * 2)),
                    sha_avatar: Some(vec![0xAB; MAX_AVATAR_HASH_LEN * 2]),
                }),
                events,
                announcements,
                ..Default::default()
            },
        );

        let callback =
            ClanStateCallback::from_packet(&packet).expect("the clan state callback must parse");

        assert_eq!(
            callback
                .clan_name()
                .expect("the clan name is present")
                .len(),
            MAX_CLAN_NAME_LEN
        );
        assert_eq!(
            callback
                .avatar_hash()
                .expect("the avatar hash is present")
                .len(),
            MAX_AVATAR_HASH_LEN
        );
        assert_eq!(callback.events().len(), MAX_CLAN_EVENTS);
        assert_eq!(callback.announcements().len(), MAX_CLAN_EVENTS);
        assert_eq!(
            callback.events()[0].headline().len(),
            MAX_CLAN_EVENT_HEADLINE_LEN
        );
        assert_eq!(
            callback.announcements()[MAX_CLAN_EVENTS - 1]
                .headline()
                .len(),
            MAX_CLAN_EVENT_HEADLINE_LEN
        );
    }

    #[test]
    fn friend_msg_and_history_callbacks_are_bounded() {
        let long_message = "€".repeat(MAX_CHAT_MESSAGE_LEN);
        let mut bytes = long_message.clone().into_bytes();
        bytes.push(0);
        let packet = proto_packet(
            EMsg::ClientFriendMsgIncoming,
            CMsgClientFriendMsgIncoming {
                message: Some(bytes),
                ..Default::default()
            },
        );

        let callback = FriendMsgCallback::from_packet(&packet)
            .expect("the friend message callback must parse");
        let message = callback.message().expect("the message is present");
        assert!(message.len() <= MAX_CHAT_MESSAGE_LEN);
        assert_eq!(message.len(), MAX_CHAT_MESSAGE_LEN - 1);
        assert!(long_message.starts_with(message));

        let messages = (0..MAX_FRIEND_MSG_HISTORY + 5)
            .map(
                |index| c_msg_client_chat_get_friend_message_history_response::FriendMessage {
                    accountid: Some(index as u32),
                    timestamp: Some(0),
                    message: Some("h".repeat(MAX_CHAT_MESSAGE_LEN * 2)),
                    unread: Some(false),
                },
            )
            .collect();
        let response = CMsgClientChatGetFriendMessageHistoryResponse {
            steamid: Some(1),
            success: Some(1),
            messages,
        };

        let callback = FriendMsgHistoryCallback::new(&response, EUniverse::Public);

        assert_eq!(callback.messages().len(), MAX_FRIEND_MSG_HISTORY);
        assert_eq!(callback.messages()[0].message().len(), MAX_CHAT_MESSAGE_LEN);
        assert_eq!(
            callback.messages()[MAX_FRIEND_MSG_HISTORY - 1]
                .message()
                .len(),
            MAX_CHAT_MESSAGE_LEN
        );
    }

    #[test]
    fn short_profile_and_clan_fields_are_kept() {
        let packet = proto_packet(
            EMsg::ClientFriendProfileInfoResponse,
            CMsgClientFriendProfileInfoResponse {
                eresult: Some(1),
                real_name: Some("Real Name".to_string()),
                city_name: Some("City".to_string()),
                state_name: Some("State".to_string()),
                country_name: Some("Country".to_string()),
                headline: Some("Headline".to_string()),
                summary: Some("Summary".to_string()),
                ..Default::default()
            },
        );
        let callback =
            ProfileInfoCallback::from_packet(&packet).expect("the profile callback must parse");
        assert_eq!(callback.real_name(), "Real Name");
        assert_eq!(callback.city_name(), "City");
        assert_eq!(callback.state_name(), "State");
        assert_eq!(callback.country_name(), "Country");
        assert_eq!(callback.headline(), "Headline");
        assert_eq!(callback.summary(), "Summary");

        let packet = proto_packet(
            EMsg::ClientClanState,
            CMsgClientClanState {
                name_info: Some(c_msg_client_clan_state::NameInfo {
                    clan_name: Some("Clan".to_string()),
                    sha_avatar: Some(vec![1, 2, 3]),
                }),
                events: vec![clan_event("Event")],
                announcements: vec![clan_event("Announcement")],
                ..Default::default()
            },
        );
        let callback =
            ClanStateCallback::from_packet(&packet).expect("the clan state callback must parse");
        assert_eq!(callback.clan_name(), Some("Clan"));
        assert_eq!(callback.avatar_hash(), Some(&[1u8, 2, 3][..]));
        assert_eq!(callback.events().len(), 1);
        assert_eq!(callback.events()[0].headline(), "Event");
        assert_eq!(callback.announcements().len(), 1);
        assert_eq!(callback.announcements()[0].headline(), "Announcement");

        let packet = proto_packet(
            EMsg::ClientFriendMsgIncoming,
            CMsgClientFriendMsgIncoming {
                message: Some(b"hello\0".to_vec()),
                ..Default::default()
            },
        );
        let callback = FriendMsgCallback::from_packet(&packet)
            .expect("the friend message callback must parse");
        assert_eq!(callback.message(), Some("hello"));

        let response = CMsgClientChatGetFriendMessageHistoryResponse {
            steamid: Some(1),
            success: Some(1),
            messages: vec![
                c_msg_client_chat_get_friend_message_history_response::FriendMessage {
                    accountid: Some(1),
                    timestamp: Some(0),
                    message: Some("hi".to_string()),
                    unread: Some(true),
                },
            ],
        };
        let callback = FriendMsgHistoryCallback::new(&response, EUniverse::Public);
        assert_eq!(callback.messages().len(), 1);
        assert_eq!(callback.messages()[0].message(), "hi");
        assert!(callback.messages()[0].unread());
    }

    #[test]
    fn friend_added_persona_name_is_bounded() {
        let packet = proto_packet(
            EMsg::ClientAddFriendResponse,
            CMsgClientAddFriendResponse {
                eresult: Some(1),
                steam_id_added: Some(1),
                persona_name_added: Some("p".repeat(MAX_PERSONA_NAME_LEN * 2)),
            },
        );

        let callback = FriendAddedCallback::from_packet(&packet)
            .expect("the friend added callback must parse");
        assert_eq!(callback.persona_name().len(), MAX_PERSONA_NAME_LEN);

        let packet = proto_packet(
            EMsg::ClientAddFriendResponse,
            CMsgClientAddFriendResponse {
                eresult: Some(1),
                steam_id_added: Some(1),
                persona_name_added: Some("Alice".to_string()),
            },
        );
        let callback = FriendAddedCallback::from_packet(&packet)
            .expect("the friend added callback must parse");
        assert_eq!(callback.persona_name(), "Alice");
    }

    #[test]
    fn friend_msg_echo_and_chat_msg_are_bounded() {
        let long_message = "m".repeat(MAX_CHAT_MESSAGE_LEN * 2);

        let packet = proto_packet(
            EMsg::ClientFriendMsgEchoToSender,
            CMsgClientFriendMsgIncoming {
                message: Some(long_message.as_bytes().to_vec()),
                ..Default::default()
            },
        );
        let callback =
            FriendMsgEchoCallback::from_packet(&packet).expect("the friend echo must parse");
        assert_eq!(
            callback.message().expect("the message is present").len(),
            MAX_CHAT_MESSAGE_LEN
        );

        let packet = proto_packet(
            EMsg::ClientFriendMsgEchoToSender,
            CMsgClientFriendMsgIncoming {
                message: Some(b"hello\0".to_vec()),
                ..Default::default()
            },
        );
        let callback =
            FriendMsgEchoCallback::from_packet(&packet).expect("the friend echo must parse");
        assert_eq!(callback.message(), Some("hello"));

        let mut msg = ClientMsg::<MsgClientChatMsg>::new(EMsg::ClientChatMsg);
        msg.payload.write_null_term_string(&long_message);
        let packet = PacketClientMsg::new(EMsg::ClientChatMsg, msg.serialize())
            .expect("the crafted chat message must serialize into a packet");
        let callback = ChatMsgCallback::from_packet(&packet).expect("the chat message must parse");
        assert_eq!(callback.message().len(), MAX_CHAT_MESSAGE_LEN);

        let mut msg = ClientMsg::<MsgClientChatMsg>::new(EMsg::ClientChatMsg);
        msg.payload.write_null_term_string("hello");
        let packet = PacketClientMsg::new(EMsg::ClientChatMsg, msg.serialize())
            .expect("the crafted chat message must serialize into a packet");
        let callback = ChatMsgCallback::from_packet(&packet).expect("the chat message must parse");
        assert_eq!(callback.message(), "hello");
    }

    #[test]
    fn chat_enter_room_name_is_bounded_on_char_boundaries() {
        let long_name = "€".repeat(MAX_CHAT_ROOM_NAME_LEN);
        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = 0;
        msg.payload.write_null_term_string(&long_name);
        let packet = PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet");

        let callback =
            ChatEnterCallback::from_packet(&packet).expect("the chat enter callback must parse");
        assert!(callback.chat_room_name().len() <= MAX_CHAT_ROOM_NAME_LEN);
        assert_eq!(callback.chat_room_name().len(), MAX_CHAT_ROOM_NAME_LEN - 1);
        assert!(long_name.starts_with(callback.chat_room_name()));

        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = 0;
        msg.payload.write_null_term_string("room");
        let packet = PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet");
        let callback =
            ChatEnterCallback::from_packet(&packet).expect("the chat enter callback must parse");
        assert_eq!(callback.chat_room_name(), "room");
    }

    #[test]
    fn chat_invite_room_name_is_bounded_on_char_boundaries() {
        let long_name = "€".repeat(MAX_CHAT_ROOM_NAME_LEN);
        let packet = proto_packet(
            EMsg::ClientChatInvite,
            CMsgClientChatInvite {
                steam_id_invited: Some(1),
                steam_id_chat: Some(2),
                steam_id_patron: Some(3),
                chatroom_type: Some(0),
                steam_id_friend_chat: Some(4),
                chat_name: Some(long_name.clone()),
                game_id: Some(0),
            },
        );

        let callback =
            ChatInviteCallback::from_packet(&packet).expect("the chat invite must parse");
        assert!(callback.chat_room_name().len() <= MAX_CHAT_ROOM_NAME_LEN);
        assert_eq!(callback.chat_room_name().len(), MAX_CHAT_ROOM_NAME_LEN - 1);
        assert!(long_name.starts_with(callback.chat_room_name()));

        let packet = proto_packet(
            EMsg::ClientChatInvite,
            CMsgClientChatInvite {
                chat_name: Some("Lobby".to_string()),
                ..Default::default()
            },
        );
        let callback =
            ChatInviteCallback::from_packet(&packet).expect("the chat invite must parse");
        assert_eq!(callback.chat_room_name(), "Lobby");
    }
}
