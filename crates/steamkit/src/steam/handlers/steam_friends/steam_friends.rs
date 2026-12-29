//! Friends, clans, chat rooms and persona state.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use steamkit_protos::steam::{
    CMsgClientAccountInfo, CMsgClientAddFriend, CMsgClientChangeStatus,
    CMsgClientChatGetFriendMessageHistory, CMsgClientChatGetFriendMessageHistoryForOfflineMessages,
    CMsgClientChatGetFriendMessageHistoryResponse, CMsgClientChatInvite, CMsgClientFriendMsg,
    CMsgClientFriendProfileInfo, CMsgClientFriendsList, CMsgClientPersonaState,
    CMsgClientRemoveFriend, CMsgClientRequestFriendData, CMsgPersonaChangeResponse,
};

use crate::base::client_msg::{ClientMsg, ClientMsgProtobuf, IClientMsg};
use crate::base::generated::steam_language::internal::{
    MsgClientChatAction, MsgClientChatMemberInfo, MsgClientChatMsg, MsgClientJoinChat,
    MsgClientSetIgnoreFriend,
};
use crate::base::generated::steam_language::{
    EAccountType, EChatAction, EChatEntryType, EChatInfoType, EChatMemberStateChange,
    EClanRelationship, EClientPersonaStateFlag, EFriendRelationship, EMsg, EPersonaState,
};
use crate::base::packet_base::IPacketMsg;
use crate::error::{SteamError, SteamResult};
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::steam::steam_client::steam_client::SteamClient;
use crate::types::game_id::GameID;
use crate::types::job_id::JobID;
use crate::types::steam_id::SteamID;

use super::callbacks::{
    ChatActionResultCallback, ChatEnterCallback, ChatInviteCallback, ChatMemberInfoCallback,
    ChatMsgCallback, ChatRoomInfoCallback, ClanStateCallback, FriendAddedCallback,
    FriendMsgCallback, FriendMsgEchoCallback, FriendMsgHistoryCallback, FriendsListCallback,
    IgnoreFriendCallback, PersonaChangeCallback, PersonaStateCallback, ProfileInfoCallback,
};
use super::friend_cache::AccountCache;

/// The account instance flag that marks a clan chat.
const CHAT_INSTANCE_FLAG_CLAN: u64 = 0x0008_0000;

/// The most entries processed from one friends-list message. Steam's real
/// friend limit is far lower; this only bounds a hostile peer's per-message
/// work and the size of the retained lists.
pub(super) const MAX_FRIENDS_LIST_ENTRIES: usize = 50_000;

/// The most entries accepted from one persona-state message.
const MAX_PERSONA_STATE_ENTRIES: usize = 10_000;

/// The most accounts tracked from `request_friend_info` before the set is
/// dropped. Tracking is best-effort: anything already cached still updates.
const MAX_REQUESTED_ACCOUNTS: usize = 4096;

/// Peer-supplied strings are truncated to these lengths.
pub(super) const MAX_PERSONA_NAME_LEN: usize = 256;
pub(super) const MAX_AVATAR_HASH_LEN: usize = 512;
pub(super) const MAX_GAME_NAME_LEN: usize = 256;

/// The most bytes of the peer-supplied game-data blob kept in a callback.
pub(super) const MAX_GAME_DATA_BLOB_LEN: usize = 4096;

/// The most bytes of a peer-supplied profile text field kept in a callback.
pub(super) const MAX_PROFILE_INFO_TEXT_LEN: usize = 4096;

/// The most bytes of a peer-supplied profile summary kept in a callback.
pub(super) const MAX_PROFILE_SUMMARY_LEN: usize = 64 * 1024;

/// The most bytes of a peer-supplied chat message kept in a callback.
pub(super) const MAX_CHAT_MESSAGE_LEN: usize = 4096;

/// The most bytes of a peer-supplied clan name kept in a callback.
pub(super) const MAX_CLAN_NAME_LEN: usize = 256;

/// The most bytes of a peer-supplied clan event headline kept in a callback.
pub(super) const MAX_CLAN_EVENT_HEADLINE_LEN: usize = 256;

/// The most clan events or announcements kept from one clan-state message.
pub(super) const MAX_CLAN_EVENTS: usize = 1024;

/// The most friend message history entries kept from one response.
pub(super) const MAX_FRIEND_MSG_HISTORY: usize = 1024;

/// The friend and clan lists of the local user.
#[derive(Default)]
struct FriendLists {
    friend_list: Vec<SteamID>,
    clan_list: Vec<SteamID>,
    /// Membership mirrors of the lists, so updates stay linear.
    friend_set: HashSet<SteamID>,
    clan_set: HashSet<SteamID>,
}

/// Whether the given raw SteamID belongs to a clan account.
fn is_clan_account(raw: u64) -> bool {
    ((raw >> 52) & 0x0F) == EAccountType::Clan.value() as u64
}

/// Truncates a peer-supplied string to `max` bytes on a character boundary.
pub(super) fn truncate_str(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }

    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }

    value[..end].to_string()
}

/// Converts a clan SteamID to the SteamID of its group chat (fixes up the
/// account instance and account type).
fn to_chat_steam_id(raw: u64) -> u64 {
    if !is_clan_account(raw) {
        return raw;
    }

    let cleared = raw & !(0x000F_FFFF_u64 << 32) & !(0x0F_u64 << 52);
    cleared | (CHAT_INSTANCE_FLAG_CLAN << 32) | ((EAccountType::Chat.value() as u64) << 52)
}

/// Everything to do with other users: friends, clans, chat and persona state.
pub struct SteamFriends {
    client: Weak<SteamClient>,
    lists: RwLock<FriendLists>,
    cache: AccountCache,
    /// Accounts the application asked about, so their persona updates are
    /// accepted even when they are not friends. Bounded and best-effort.
    requested_accounts: Mutex<HashSet<SteamID>>,
    /// Chat rooms the local user has joined; unsolicited chat-enter messages
    /// for other rooms are ignored.
    joined_chats: Mutex<HashSet<SteamID>>,
}

impl SteamFriends {
    /// Creates the handler and stores a weak back-reference to the client.
    pub fn new(client: &Arc<SteamClient>) -> Self {
        Self {
            client: Arc::downgrade(client),
            lists: RwLock::new(FriendLists::default()),
            cache: AccountCache::new(),
            requested_accounts: Mutex::new(HashSet::new()),
            joined_chats: Mutex::new(HashSet::new()),
        }
    }

    /// Upgrades the weak client reference.
    fn client(&self) -> SteamResult<Arc<SteamClient>> {
        self.client
            .upgrade()
            .ok_or_else(|| SteamError::Connection("SteamClient has been dropped".to_string()))
    }

    /// The local user's persona name. `None` until the account info has
    /// arrived (just before `AccountInfoCallback`).
    pub fn get_persona_name(&self) -> Option<String> {
        self.cache.local_user().name
    }

    /// Resets the cached local user and joined chats, so peer-supplied state
    /// does not carry over to a later session.
    pub fn clear_local_user(&self) {
        self.cache.clear_local_user();
        self.joined_chats.lock().clear();
    }

    /// Sets the local user's persona name and broadcasts it over the network.
    pub fn set_persona_name(&self, name: &str) -> SteamResult<()> {
        let client = self.client()?;

        // cache the local name right away, so that early calls to
        // set_persona_state don't reset the set name
        self.cache.set_local_user_name(name.to_string());

        let mut state_msg =
            ClientMsgProtobuf::<CMsgClientChangeStatus>::new(EMsg::ClientChangeStatus);

        state_msg.body.persona_state = Some(self.cache.local_user_persona_state() as u32);
        state_msg.body.player_name = Some(name.to_string());

        client.send(&state_msg)?;

        Ok(())
    }

    /// The local user's persona state.
    pub fn get_persona_state(&self) -> EPersonaState {
        self.cache.local_user_persona_state()
    }

    /// Sets the local user's persona state and broadcasts it over the network.
    pub fn set_persona_state(&self, state: EPersonaState) -> SteamResult<()> {
        let client = self.client()?;

        self.cache.set_local_user_persona_state(state);

        let mut state_msg =
            ClientMsgProtobuf::<CMsgClientChangeStatus>::new(EMsg::ClientChangeStatus);

        state_msg.body.persona_state = Some(state as u32);

        client.send(&state_msg)?;

        Ok(())
    }

    /// The friend count of the local user.
    pub fn get_friend_count(&self) -> usize {
        self.lists.read().friend_list.len()
    }

    /// A friend by index, or an all-zero SteamID if the index is out of range.
    pub fn get_friend_by_index(&self, index: usize) -> SteamID {
        self.lists
            .read()
            .friend_list
            .get(index)
            .copied()
            .unwrap_or_else(SteamID::new)
    }

    /// Gets the persona name of a friend.
    pub fn get_friend_persona_name(&self, steam_id: SteamID) -> Option<String> {
        self.cache.user(steam_id).name
    }

    /// Gets the persona state of a friend.
    pub fn get_friend_persona_state(&self, steam_id: SteamID) -> EPersonaState {
        self.cache.user(steam_id).persona_state
    }

    /// How a user relates to the local user.
    pub fn get_friend_relationship(&self, steam_id: SteamID) -> EFriendRelationship {
        self.cache.user(steam_id).relationship
    }

    /// The name of the game a friend is playing; `None` if the friend isn't
    /// cached yet.
    pub fn get_friend_game_played_name(&self, steam_id: SteamID) -> Option<String> {
        self.cache.user(steam_id).game_name
    }

    /// The game a friend is playing; 0 if the friend isn't cached yet.
    pub fn get_friend_game_played(&self, steam_id: SteamID) -> GameID {
        GameID::from_value(self.cache.user(steam_id).game_id)
    }

    /// The SHA-1 hash of a friend's avatar.
    pub fn get_friend_avatar(&self, steam_id: SteamID) -> Option<Vec<u8>> {
        self.cache.user(steam_id).avatar_hash
    }

    /// The number of clans the local user is in.
    pub fn get_clan_count(&self) -> usize {
        self.lists.read().clan_list.len()
    }

    /// A clan by index, or an all-zero SteamID if the index is out of range.
    pub fn get_clan_by_index(&self, index: usize) -> SteamID {
        self.lists
            .read()
            .clan_list
            .get(index)
            .copied()
            .unwrap_or_else(SteamID::new)
    }

    /// Gets the name of a clan.
    pub fn get_clan_name(&self, steam_id: SteamID) -> Option<String> {
        self.cache.clan(steam_id).name
    }

    /// How a clan relates to the local user.
    pub fn get_clan_relationship(&self, steam_id: SteamID) -> EClanRelationship {
        self.cache.clan(steam_id).relationship
    }

    /// The SHA-1 hash of a clan's avatar.
    pub fn get_clan_avatar(&self, steam_id: SteamID) -> Option<Vec<u8>> {
        self.cache.clan(steam_id).avatar_hash
    }

    /// Sends a chat message to a friend.
    pub fn send_chat_message(
        &self,
        target: SteamID,
        msg_type: EChatEntryType,
        message: &str,
    ) -> SteamResult<()> {
        let client = self.client()?;

        let mut chat_msg = ClientMsgProtobuf::<CMsgClientFriendMsg>::new(EMsg::ClientFriendMsg);

        chat_msg.body.steamid = Some(target.convert_to_u64());
        chat_msg.body.chat_entry_type = Some(msg_type as i32);
        chat_msg.body.message = Some(message.as_bytes().to_vec());

        client.send(&chat_msg)?;

        Ok(())
    }

    /// Sends a friend request to a user.
    pub fn add_friend(&self, account_name_or_email: &str) -> SteamResult<()> {
        let client = self.client()?;

        let mut add_friend = ClientMsgProtobuf::<CMsgClientAddFriend>::new(EMsg::ClientAddFriend);

        add_friend.body.accountname_or_email_to_add = Some(account_name_or_email.to_string());

        client.send(&add_friend)?;

        Ok(())
    }

    /// Sends a friend request to a user.
    pub fn add_friend_by_steam_id(&self, steam_id: SteamID) -> SteamResult<()> {
        let client = self.client()?;

        let mut add_friend = ClientMsgProtobuf::<CMsgClientAddFriend>::new(EMsg::ClientAddFriend);

        add_friend.body.steamid_to_add = Some(steam_id.convert_to_u64());

        client.send(&add_friend)?;

        Ok(())
    }

    /// Removes a friend from your friends list.
    pub fn remove_friend(&self, steam_id: SteamID) -> SteamResult<()> {
        let client = self.client()?;

        let mut remove_friend =
            ClientMsgProtobuf::<CMsgClientRemoveFriend>::new(EMsg::ClientRemoveFriend);

        remove_friend.body.friendid = Some(steam_id.convert_to_u64());

        client.send(&remove_friend)?;

        Ok(())
    }

    /// Attempts to join a chat room.
    pub fn join_chat(&self, steam_id: SteamID) -> SteamResult<()> {
        let client = self.client()?;

        let raw = steam_id.convert_to_u64();
        let chat_id = if is_clan_account(raw) {
            steam_id.to_chat_id()
        } else {
            raw
        };

        let mut join_chat = ClientMsg::<MsgClientJoinChat>::new(EMsg::ClientJoinChat);
        join_chat.body.steam_id_chat = chat_id;

        client.send(&join_chat)?;
        self.joined_chats.lock().insert(SteamID::from_id(chat_id));

        Ok(())
    }

    /// Attempts to leave a chat room.
    pub fn leave_chat(&self, steam_id: SteamID) -> SteamResult<()> {
        let client = self.client()?;

        let chat_id = to_chat_steam_id(steam_id.convert_to_u64());

        let mut leave_chat = ClientMsg::<MsgClientChatMemberInfo>::new(EMsg::ClientChatMemberInfo);
        leave_chat.body.steam_id_chat = chat_id;
        leave_chat.body.r#type = EChatInfoType::StateChange;

        // Our SteamID can be missing if we're not connected; the server
        // ignores it anyway.
        let local_steam_id = client
            .steam_id()
            .map(|id| id.convert_to_u64())
            .unwrap_or_default();

        leave_chat.payload.write_u64(local_steam_id); // ChatterActedOn
        leave_chat
            .payload
            .write_u32(EChatMemberStateChange::Left.value() as u32); // StateChange
        leave_chat.payload.write_u64(local_steam_id); // ChatterActedBy

        client.send(&leave_chat)?;
        self.joined_chats.lock().remove(&SteamID::from_id(chat_id));

        Ok(())
    }

    /// Sends a message to a chat room.
    pub fn send_chat_room_message(
        &self,
        steam_id_chat: SteamID,
        msg_type: EChatEntryType,
        message: &str,
    ) -> SteamResult<()> {
        let client = self.client()?;

        let chat_id = to_chat_steam_id(steam_id_chat.convert_to_u64());

        let mut chat_msg = ClientMsg::<MsgClientChatMsg>::new(EMsg::ClientChatMsg);

        chat_msg.body.chat_msg_type = msg_type;
        chat_msg.body.steam_id_chat_room = chat_id;
        // Can be missing if we're not connected; the server ignores it anyway.
        chat_msg.body.steam_id_chatter = client
            .steam_id()
            .map(|id| id.convert_to_u64())
            .unwrap_or_default();

        chat_msg.payload.write_null_term_string(message);

        client.send(&chat_msg)?;

        Ok(())
    }

    /// Invites a user to a chat room. The result comes in a
    /// [`ChatActionResultCallback`].
    pub fn invite_user_to_chat(
        &self,
        steam_id_user: SteamID,
        steam_id_chat: SteamID,
    ) -> SteamResult<()> {
        let client = self.client()?;

        let chat_id = to_chat_steam_id(steam_id_chat.convert_to_u64());

        let mut invite_msg = ClientMsgProtobuf::<CMsgClientChatInvite>::new(EMsg::ClientChatInvite);

        invite_msg.body.steam_id_chat = Some(chat_id);
        invite_msg.body.steam_id_invited = Some(steam_id_user.convert_to_u64());
        // The Steam client also sends who did the inviting, so we do too.
        invite_msg.body.steam_id_patron = Some(
            client
                .steam_id()
                .map(|id| id.convert_to_u64())
                .unwrap_or_default(),
        );

        client.send(&invite_msg)?;

        Ok(())
    }

    /// Kicks the specified chat member from the given chat room.
    pub fn kick_chat_member(
        &self,
        steam_id_chat: SteamID,
        steam_id_member: SteamID,
    ) -> SteamResult<()> {
        self.chat_action(steam_id_chat, steam_id_member, EChatAction::Kick)
    }

    /// Bans the specified chat member from the given chat room.
    pub fn ban_chat_member(
        &self,
        steam_id_chat: SteamID,
        steam_id_member: SteamID,
    ) -> SteamResult<()> {
        self.chat_action(steam_id_chat, steam_id_member, EChatAction::Ban)
    }

    /// Unbans the specified SteamID from the given chat room.
    pub fn unban_chat_member(
        &self,
        steam_id_chat: SteamID,
        steam_id_member: SteamID,
    ) -> SteamResult<()> {
        self.chat_action(steam_id_chat, steam_id_member, EChatAction::UnBan)
    }

    /// Sends a chat action to the given chat room.
    fn chat_action(
        &self,
        steam_id_chat: SteamID,
        steam_id_member: SteamID,
        action: EChatAction,
    ) -> SteamResult<()> {
        let client = self.client()?;

        let chat_id = to_chat_steam_id(steam_id_chat.convert_to_u64());

        let mut action_msg = ClientMsg::<MsgClientChatAction>::new(EMsg::ClientChatAction);

        action_msg.body.steam_id_chat = chat_id;
        action_msg.body.steam_id_user_to_act_on = steam_id_member.convert_to_u64();
        action_msg.body.chat_action = action;

        client.send(&action_msg)?;

        Ok(())
    }

    /// Requests the persona state of a list of users. Results come in
    /// [`PersonaStateCallback`]s. Without info flags, the configured default
    /// flags are used.
    pub fn request_friend_info(
        &self,
        steam_id_list: &[SteamID],
        requested_info: Option<u32>,
    ) -> SteamResult<()> {
        let client = self.client()?;

        let requested_info = requested_info.unwrap_or_else(|| {
            client
                .configuration()
                .default_persona_state_flags_mask()
                .bits() as u32
        });

        let mut request =
            ClientMsgProtobuf::<CMsgClientRequestFriendData>::new(EMsg::ClientRequestFriendData);

        request.body.friends = steam_id_list.iter().map(|id| id.convert_to_u64()).collect();
        request.body.persona_state_requested = Some(requested_info);

        client.send(&request)?;

        self.track_requested_accounts(steam_id_list);

        Ok(())
    }

    /// Remembers accounts the application asked about, so their persona
    /// updates are accepted. When the set is full it is dropped: entries that
    /// matter are already in the cache by then.
    fn track_requested_accounts(&self, steam_ids: &[SteamID]) {
        let mut requested = self.requested_accounts.lock();

        for steam_id in steam_ids {
            if requested.len() >= MAX_REQUESTED_ACCOUNTS {
                requested.clear();
            }
            requested.insert(*steam_id);
        }
    }

    /// Whether a persona update for this account should be accepted. Cached
    /// accounts and friend/clan members are accepted; any other account only
    /// once, after the application requested it.
    fn accept_persona_update(&self, steam_id: SteamID) -> bool {
        let account_type = steam_id.account_type();

        if account_type == EAccountType::Individual {
            if self.cache.has_user(steam_id) {
                return true;
            }
            if self.lists.read().friend_set.contains(&steam_id) {
                return true;
            }
        } else if account_type == EAccountType::Clan {
            if self.cache.has_clan(steam_id) {
                return true;
            }
            if self.lists.read().clan_set.contains(&steam_id) {
                return true;
            }
        } else {
            return false;
        }

        self.requested_accounts.lock().remove(&steam_id)
    }

    /// Requests the persona state of a user. Results come in a
    /// [`PersonaStateCallback`]. Without info flags, the configured default
    /// flags are used.
    pub fn request_friend_info_for_steam_id(
        &self,
        steam_id: SteamID,
        requested_info: Option<u32>,
    ) -> SteamResult<()> {
        self.request_friend_info(&[steam_id], requested_info)
    }

    /// Ignores or unignores a friend. The result comes in an
    /// [`IgnoreFriendCallback`] with the returned job id.
    pub fn ignore_friend(&self, steam_id: SteamID, set_ignore: bool) -> SteamResult<JobID> {
        let client = self.client()?;

        let mut ignore = ClientMsg::<MsgClientSetIgnoreFriend>::new(EMsg::ClientSetIgnoreFriend);
        let job_id = client.get_next_job_id();
        ignore.set_source_job_id(job_id);

        // Our SteamID can be missing if we're not connected; the server
        // ignores it anyway.
        ignore.body.my_steam_id = client
            .steam_id()
            .map(|id| id.convert_to_u64())
            .unwrap_or_default();
        ignore.body.ignore = u8::from(set_ignore);
        ignore.body.steam_id_friend = steam_id.convert_to_u64();

        client.send(&ignore)?;

        Ok(job_id)
    }

    /// Requests a user's profile info. The result comes in a
    /// [`ProfileInfoCallback`] with the returned job id.
    pub fn request_profile_info(&self, steam_id: SteamID) -> SteamResult<JobID> {
        let client = self.client()?;

        let mut request =
            ClientMsgProtobuf::<CMsgClientFriendProfileInfo>::new(EMsg::ClientFriendProfileInfo);
        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        request.body.steamid_friend = Some(steam_id.convert_to_u64());

        client.send(&request)?;

        Ok(job_id)
    }

    /// Requests the last few messages with a friend. The result comes in a
    /// [`FriendMsgHistoryCallback`].
    pub fn request_message_history(&self, steam_id: SteamID) -> SteamResult<()> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientChatGetFriendMessageHistory>::new(
            EMsg::ClientChatGetFriendMessageHistory,
        );

        request.body.steamid = Some(steam_id.convert_to_u64());

        client.send(&request)?;

        Ok(())
    }

    /// Requests all offline messages, which also marks them as read. The
    /// result comes in a [`FriendMsgHistoryCallback`].
    pub fn request_offline_messages(&self) -> SteamResult<()> {
        let client = self.client()?;

        let request =
            ClientMsgProtobuf::<CMsgClientChatGetFriendMessageHistoryForOfflineMessages>::new(
                EMsg::ClientChatGetFriendMessageHistoryForOfflineMessages,
            );

        client.send(&request)?;

        Ok(())
    }

    /// Caches the local persona name.
    fn handle_account_info(&self, packet_msg: &dyn IPacketMsg) -> SteamResult<()> {
        let acc_info = ClientMsgProtobuf::<CMsgClientAccountInfo>::from_packet(packet_msg)?;

        self.cache
            .set_local_user_name(acc_info.body.persona_name.clone().unwrap_or_default());

        Ok(())
    }

    /// Handles the response of a message history request.
    fn handle_friend_message_history_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let history_response =
            ClientMsgProtobuf::<CMsgClientChatGetFriendMessageHistoryResponse>::from_packet(
                packet_msg,
            )?;

        let callback = FriendMsgHistoryCallback::new(
            &history_response.body,
            client.configuration().universe(),
        );

        client.post_callback(Box::new(callback));

        Ok(())
    }

    /// Handles the friend list the server sends us.
    fn handle_friends_list(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let list = ClientMsgProtobuf::<CMsgClientFriendsList>::from_packet(packet_msg)?;
        let body = &list.body;

        if let Some(steam_id) = client.steam_id() {
            self.cache.set_local_user_steam_id(steam_id);
        }

        let incremental = body.bincremental.unwrap_or_default();

        if !incremental {
            // if we're not an incremental update, the message contains all
            // friends, so we should clear our current list
            let mut lists = self.lists.write();
            lists.friend_list.clear();
            lists.clan_list.clear();
            lists.friend_set.clear();
            lists.clan_set.clear();
        }

        // we have to request information for all of our friends because steam
        // only sends persona information for online friends
        let mut req_info =
            ClientMsgProtobuf::<CMsgClientRequestFriendData>::new(EMsg::ClientRequestFriendData);

        req_info.body.persona_state_requested = Some(
            client
                .configuration()
                .default_persona_state_flags_mask()
                .bits() as u32,
        );

        {
            let mut lists = self.lists.write();
            let mut friends_to_remove = Vec::new();
            let mut clans_to_remove = Vec::new();

            for friend_obj in body.friends.iter().take(MAX_FRIENDS_LIST_ENTRIES) {
                let friend_id = SteamID::from_id(friend_obj.ulfriendid.unwrap_or_default());

                if friend_id.account_type() == EAccountType::Individual {
                    let relationship = EFriendRelationship::from_value(
                        friend_obj.efriendrelationship.unwrap_or_default() as i32,
                    )
                    .unwrap_or(EFriendRelationship::None);

                    if lists.friend_set.contains(&friend_id) {
                        // if this is a friend on our list, and they removed us,
                        // mark them for removal
                        if relationship == EFriendRelationship::None {
                            friends_to_remove.push(friend_id);
                        }
                    } else if lists.friend_list.len() < MAX_FRIENDS_LIST_ENTRIES {
                        // we don't know about this friend yet, lets add them
                        lists.friend_list.push(friend_id);
                        lists.friend_set.insert(friend_id);
                    } else {
                        // the list is full; a peer cannot grow it further
                        continue;
                    }

                    self.cache
                        .with_user(friend_id, |user| user.relationship = relationship);
                } else if friend_id.account_type() == EAccountType::Clan {
                    let relationship = EClanRelationship::from_value(
                        friend_obj.efriendrelationship.unwrap_or_default() as i32,
                    )
                    .unwrap_or(EClanRelationship::None);

                    if lists.clan_set.contains(&friend_id) {
                        // mark clans we were removed/kicked from
                        if relationship == EClanRelationship::None
                            || relationship == EClanRelationship::Kicked
                        {
                            clans_to_remove.push(friend_id);
                        }
                    } else if lists.clan_list.len() < MAX_FRIENDS_LIST_ENTRIES {
                        // don't know about this clan, add it
                        lists.clan_list.push(friend_id);
                        lists.clan_set.insert(friend_id);
                    } else {
                        continue;
                    }

                    self.cache
                        .with_clan(friend_id, |clan| clan.relationship = relationship);
                }

                if !incremental {
                    // request persona state for our friend & clan list when it's
                    // a non-incremental update
                    req_info.body.friends.push(friend_id.convert_to_u64());
                }
            }

            // remove anything we marked for removal
            let friends_to_remove: HashSet<SteamID> = friends_to_remove.into_iter().collect();
            let clans_to_remove: HashSet<SteamID> = clans_to_remove.into_iter().collect();

            for id in &friends_to_remove {
                lists.friend_set.remove(id);
            }
            for id in &clans_to_remove {
                lists.clan_set.remove(id);
            }

            lists
                .friend_list
                .retain(|id| !friends_to_remove.contains(id));
            lists.clan_list.retain(|id| !clans_to_remove.contains(id));
        }

        if !req_info.body.friends.is_empty() {
            client.send(&req_info)?;
        }

        let callback = FriendsListCallback::from_body(body);
        client.post_callback(Box::new(callback));

        Ok(())
    }

    /// Handles the persona state the server sends us.
    fn handle_persona_state(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let per_state = ClientMsgProtobuf::<CMsgClientPersonaState>::from_packet(packet_msg)?;
        let body = &per_state.body;

        let flags = body.status_flags.unwrap_or_default();

        // The peer controls both the entries and the strings in them, so only
        // known or requested accounts are cached and announced, and the
        // retained strings are truncated.
        for friend in body.friends.iter().take(MAX_PERSONA_STATE_ENTRIES) {
            let friend_id = SteamID::from_id(friend.friendid.unwrap_or_default());

            if !self.accept_persona_update(friend_id) {
                continue;
            }

            if friend_id.account_type() == EAccountType::Individual {
                self.cache.with_user(friend_id, |user| {
                    if flags & (EClientPersonaStateFlag::PlayerName as u32) != 0 {
                        user.name = friend
                            .player_name
                            .as_deref()
                            .map(|name| truncate_str(name, MAX_PERSONA_NAME_LEN));
                    }

                    if flags & (EClientPersonaStateFlag::Presence as u32) != 0 {
                        user.avatar_hash = friend
                            .avatar_hash
                            .as_ref()
                            .map(|hash| hash.iter().take(MAX_AVATAR_HASH_LEN).copied().collect());
                        user.persona_state = EPersonaState::from_value(
                            friend.persona_state.unwrap_or_default() as i32,
                        )
                        .unwrap_or(EPersonaState::Offline);
                        user.persona_state_flags = friend.persona_state_flags.unwrap_or_default();
                    }

                    if flags & (EClientPersonaStateFlag::GameDataBlob as u32) != 0 {
                        user.game_name = friend
                            .game_name
                            .as_deref()
                            .map(|name| truncate_str(name, MAX_GAME_NAME_LEN));
                        user.game_id = friend.gameid.unwrap_or_default();
                        user.game_app_id = friend.game_played_app_id.unwrap_or_default();
                    }
                });
            } else if friend_id.account_type() == EAccountType::Clan {
                self.cache.with_clan(friend_id, |clan| {
                    if flags & (EClientPersonaStateFlag::PlayerName as u32) != 0 {
                        clan.name = friend
                            .player_name
                            .as_deref()
                            .map(|name| truncate_str(name, MAX_PERSONA_NAME_LEN));
                    }

                    if flags & (EClientPersonaStateFlag::Presence as u32) != 0 {
                        clan.avatar_hash = friend
                            .avatar_hash
                            .as_ref()
                            .map(|hash| hash.iter().take(MAX_AVATAR_HASH_LEN).copied().collect());
                    }
                });
            }

            let callback = PersonaStateCallback::new(friend, flags);
            client.post_callback(Box::new(callback));
        }

        Ok(())
    }

    /// Handles the response to a persona name or state change.
    fn handle_persona_change_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response = ClientMsgProtobuf::<CMsgPersonaChangeResponse>::from_packet(packet_msg)?;

        // update our cache to what steam says our name is
        self.cache
            .set_local_user_name(response.body.player_name.clone().unwrap_or_default());

        let callback = PersonaChangeCallback::new(packet_msg.target_job_id(), &response.body);
        client.post_callback(Box::new(callback));

        Ok(())
    }
}

#[async_trait]
impl ClientMsgHandler for SteamFriends {
    async fn handle_msg(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let callback: Option<Box<dyn CallbackMsg>> = match packet_msg.msg_type() {
            EMsg::ClientClanState => Some(Box::new(ClanStateCallback::from_packet(packet_msg)?)),
            EMsg::ClientFriendMsgIncoming => {
                Some(Box::new(FriendMsgCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientFriendMsgEchoToSender => {
                Some(Box::new(FriendMsgEchoCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientAddFriendResponse => {
                Some(Box::new(FriendAddedCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientChatEnter => {
                // Check the chat id before building the callback, so an
                // unsolicited message is dropped without decoding its members.
                let chat_id = ChatEnterCallback::chat_id_from_packet(packet_msg)?;
                if self.joined_chats.lock().contains(&chat_id) {
                    Some(Box::new(ChatEnterCallback::from_packet(packet_msg)?))
                } else {
                    None
                }
            }
            EMsg::ClientChatMsg => Some(Box::new(ChatMsgCallback::from_packet(packet_msg)?)),
            EMsg::ClientChatMemberInfo => {
                Some(Box::new(ChatMemberInfoCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientChatRoomInfo => {
                Some(Box::new(ChatRoomInfoCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientChatActionResult => {
                Some(Box::new(ChatActionResultCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientChatInvite => Some(Box::new(ChatInviteCallback::from_packet(packet_msg)?)),
            EMsg::ClientSetIgnoreFriendResponse => {
                Some(Box::new(IgnoreFriendCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientFriendProfileInfoResponse => {
                Some(Box::new(ProfileInfoCallback::from_packet(packet_msg)?))
            }
            _ => None,
        };

        if let Some(callback) = callback {
            client.post_callback(callback);
            return Ok(());
        }

        // Some messages need access to the client or post their callbacks
        // differently.
        match packet_msg.msg_type() {
            EMsg::ClientPersonaState => self.handle_persona_state(client, packet_msg)?,
            EMsg::ClientFriendsList => self.handle_friends_list(client, packet_msg)?,
            EMsg::ClientChatGetFriendMessageHistoryResponse => {
                self.handle_friend_message_history_response(client, packet_msg)?
            }
            EMsg::ClientAccountInfo => self.handle_account_info(packet_msg)?,
            EMsg::ClientPersonaChangeResponse => {
                self.handle_persona_change_response(client, packet_msg)?
            }
            EMsg::ClientLogOff | EMsg::ClientLoggedOff => {
                self.joined_chats.lock().clear();
            }
            _ => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamkit_protos::steam::{c_msg_client_friends_list, c_msg_client_persona_state};

    use crate::base::client_msg::IClientMsg;
    use crate::base::generated::steam_language::internal::MsgClientChatEnter;
    use crate::base::generated::steam_language::EChatRoomEnterResponse;
    use crate::base::packet_base::{PacketClientMsg, PacketClientMsgProtobuf};

    /// The base of an Individual account id.
    const INDIVIDUAL_BASE: u64 = 76561197960265728;

    fn proto_packet<T>(e_msg: EMsg, body: T) -> PacketClientMsgProtobuf
    where
        T: prost::Message + Default,
    {
        let mut msg = ClientMsgProtobuf::<T>::new(e_msg);
        msg.set_body(body);

        PacketClientMsgProtobuf::new(e_msg, msg.serialize())
            .expect("the crafted message must serialize into a packet")
    }

    fn friend_entry(
        id: SteamID,
        relationship: EFriendRelationship,
    ) -> c_msg_client_friends_list::Friend {
        c_msg_client_friends_list::Friend {
            ulfriendid: Some(id.convert_to_u64()),
            efriendrelationship: Some(relationship.value() as u32),
            ..Default::default()
        }
    }

    fn friends_list(
        friends: Vec<c_msg_client_friends_list::Friend>,
        incremental: bool,
    ) -> CMsgClientFriendsList {
        CMsgClientFriendsList {
            bincremental: Some(incremental),
            friends,
            ..Default::default()
        }
    }

    /// A persona state message with oversized strings for every given id.
    fn persona_state(ids: &[SteamID]) -> CMsgClientPersonaState {
        CMsgClientPersonaState {
            status_flags: Some(
                (EClientPersonaStateFlag::PlayerName as u32)
                    | (EClientPersonaStateFlag::Presence as u32)
                    | (EClientPersonaStateFlag::GameDataBlob as u32),
            ),
            friends: ids
                .iter()
                .map(|id| c_msg_client_persona_state::Friend {
                    friendid: Some(id.convert_to_u64()),
                    player_name: Some("n".repeat(MAX_PERSONA_NAME_LEN * 2)),
                    avatar_hash: Some(vec![0; MAX_AVATAR_HASH_LEN * 2]),
                    game_name: Some("g".repeat(MAX_GAME_NAME_LEN * 2)),
                    game_data_blob: Some(vec![0xAB; MAX_GAME_DATA_BLOB_LEN * 2]),
                    clan_tag: Some("c".repeat(MAX_PERSONA_NAME_LEN * 2)),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn handler_and_client() -> (Arc<SteamClient>, Arc<SteamFriends>) {
        let client = SteamClient::new();
        let handler = client
            .get_handler::<SteamFriends>()
            .expect("SteamFriends is registered by default");
        (client, handler)
    }

    #[tokio::test]
    async fn large_friends_list_is_handled_in_linear_time() {
        let (client, handler) = handler_and_client();

        let friends = (0..MAX_FRIENDS_LIST_ENTRIES)
            .map(|index| {
                friend_entry(
                    SteamID::from_id(INDIVIDUAL_BASE + index as u64),
                    EFriendRelationship::Friend,
                )
            })
            .collect();

        let start = std::time::Instant::now();
        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientFriendsList, friends_list(friends, true)),
            )
            .await
            .expect("handling an incremental friends list must succeed");
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "a friends list must be handled in linear time, took {elapsed:?}"
        );
        assert_eq!(handler.get_friend_count(), MAX_FRIENDS_LIST_ENTRIES);
    }

    #[tokio::test]
    async fn incremental_removal_keeps_list_and_set_in_sync() {
        let (client, handler) = handler_and_client();
        let alice = SteamID::from_id(INDIVIDUAL_BASE + 1);
        let bob = SteamID::from_id(INDIVIDUAL_BASE + 2);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientFriendsList,
                    friends_list(vec![friend_entry(alice, EFriendRelationship::Friend)], true),
                ),
            )
            .await
            .expect("adding a friend must succeed");

        assert_eq!(handler.get_friend_count(), 1);
        assert_eq!(handler.get_friend_by_index(0), alice);
        assert!(handler.lists.read().friend_set.contains(&alice));

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientFriendsList,
                    friends_list(vec![friend_entry(alice, EFriendRelationship::None)], true),
                ),
            )
            .await
            .expect("removing a friend must succeed");

        assert_eq!(handler.get_friend_count(), 0);
        assert!(!handler.lists.read().friend_set.contains(&alice));

        // A non-incremental list replaces the previous one. (The persona
        // request that follows cannot be sent without a connection.)
        let _ = handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientFriendsList,
                    friends_list(vec![friend_entry(bob, EFriendRelationship::Friend)], false),
                ),
            )
            .await;

        assert_eq!(handler.get_friend_count(), 1);
        assert_eq!(handler.get_friend_by_index(0), bob);
        assert!(handler.lists.read().friend_set.contains(&bob));
        assert!(!handler.lists.read().friend_set.contains(&alice));
    }

    #[tokio::test]
    async fn unsolicited_persona_state_is_not_cached_or_posted() {
        let (client, handler) = handler_and_client();
        let stranger = SteamID::from_id(INDIVIDUAL_BASE + 7);

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientPersonaState, persona_state(&[stranger])),
            )
            .await
            .expect("persona state must be handled");

        assert!(
            client.get_callback().is_none(),
            "no callback is posted for an unknown account"
        );
        assert!(
            !handler.cache.has_user(stranger),
            "no cache entry is created for an unknown account"
        );
    }

    #[tokio::test]
    async fn requested_persona_state_is_cached_and_posted() {
        let (client, handler) = handler_and_client();
        let requested = SteamID::from_id(INDIVIDUAL_BASE + 8);

        handler.requested_accounts.lock().insert(requested);

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientPersonaState, persona_state(&[requested])),
            )
            .await
            .expect("persona state must be handled");

        let callback = client
            .get_callback()
            .expect("a PersonaStateCallback is posted for a requested account");
        assert!(callback
            .as_any()
            .downcast_ref::<PersonaStateCallback>()
            .is_some());

        let user = handler.cache.user(requested);
        assert!(user
            .name
            .as_ref()
            .is_some_and(|name| name.len() <= MAX_PERSONA_NAME_LEN));
        assert!(user
            .avatar_hash
            .as_ref()
            .is_some_and(|hash| hash.len() <= MAX_AVATAR_HASH_LEN));
        assert!(user
            .game_name
            .as_ref()
            .is_some_and(|name| name.len() <= MAX_GAME_NAME_LEN));

        assert!(
            handler.requested_accounts.lock().is_empty(),
            "the request is consumed once its persona state arrives"
        );
    }

    #[tokio::test]
    async fn friend_persona_state_is_cached_and_posted() {
        let (client, handler) = handler_and_client();
        let friend = SteamID::from_id(INDIVIDUAL_BASE + 9);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientFriendsList,
                    friends_list(
                        vec![friend_entry(friend, EFriendRelationship::Friend)],
                        true,
                    ),
                ),
            )
            .await
            .expect("adding a friend must succeed");
        assert!(client.get_callback().is_some(), "the friends list callback");

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientPersonaState, persona_state(&[friend])),
            )
            .await
            .expect("persona state must be handled");

        let callback = client
            .get_callback()
            .expect("a PersonaStateCallback is posted for a friend");
        assert!(callback
            .as_any()
            .downcast_ref::<PersonaStateCallback>()
            .is_some());
        assert!(handler.cache.has_user(friend));
    }

    #[test]
    fn truncate_str_keeps_utf8_boundaries() {
        assert_eq!(truncate_str("short", 10), "short");

        let value = "ä".repeat(10);
        let truncated = truncate_str(&value, 5);
        assert!(truncated.len() <= 5);
        assert!(value.starts_with(&truncated));
        assert_eq!(truncated.chars().count(), 2);
    }

    #[tokio::test]
    async fn persona_state_callback_fields_are_bounded() {
        let (client, handler) = handler_and_client();
        let requested = SteamID::from_id(INDIVIDUAL_BASE + 10);

        handler.requested_accounts.lock().insert(requested);

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientPersonaState, persona_state(&[requested])),
            )
            .await
            .expect("persona state must be handled");

        let callback = client
            .get_callback()
            .expect("a PersonaStateCallback is posted for a requested account");
        let callback = callback
            .as_any()
            .downcast_ref::<PersonaStateCallback>()
            .expect("the callback is a PersonaStateCallback");

        assert_eq!(callback.name().len(), MAX_PERSONA_NAME_LEN);
        assert_eq!(callback.clan_tag().len(), MAX_PERSONA_NAME_LEN);
        assert_eq!(callback.game_name().len(), MAX_GAME_NAME_LEN);
        assert_eq!(
            callback
                .avatar_hash()
                .expect("the avatar hash is present")
                .len(),
            MAX_AVATAR_HASH_LEN
        );
        assert_eq!(
            callback
                .game_data_blob()
                .expect("the game data blob is present")
                .len(),
            MAX_GAME_DATA_BLOB_LEN
        );
    }

    #[tokio::test]
    async fn local_persona_name_from_persona_change_is_truncated() {
        let (client, handler) = handler_and_client();
        let long_name = "x".repeat(MAX_PERSONA_NAME_LEN * 2);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientPersonaChangeResponse,
                    CMsgPersonaChangeResponse {
                        result: Some(1),
                        player_name: Some(long_name),
                    },
                ),
            )
            .await
            .expect("persona change response must be handled");

        let name = handler
            .get_persona_name()
            .expect("the local name is cached");
        assert_eq!(name.len(), MAX_PERSONA_NAME_LEN);

        let callback = client
            .get_callback()
            .expect("a PersonaChangeCallback is posted");
        let callback = callback
            .as_any()
            .downcast_ref::<PersonaChangeCallback>()
            .expect("the callback is a PersonaChangeCallback");
        assert!(callback.name().len() <= MAX_PERSONA_NAME_LEN);
    }

    #[tokio::test]
    async fn local_persona_name_from_account_info_is_truncated() {
        let (client, handler) = handler_and_client();
        let long_name = "ä".repeat(MAX_PERSONA_NAME_LEN);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientAccountInfo,
                    CMsgClientAccountInfo {
                        persona_name: Some(long_name),
                        ..Default::default()
                    },
                ),
            )
            .await
            .expect("account info must be handled");

        let name = handler
            .get_persona_name()
            .expect("the local name is cached");
        assert!(name.len() <= MAX_PERSONA_NAME_LEN);
        assert!("ä".repeat(MAX_PERSONA_NAME_LEN).starts_with(&name));

        handler.clear_local_user();
        assert!(handler.get_persona_name().is_none());
    }

    fn chat_enter_packet(chat_id: u64) -> PacketClientMsg {
        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.steam_id_chat = chat_id;
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = 0;
        msg.payload.write_null_term_string("room");

        PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet")
    }

    #[tokio::test]
    async fn unsolicited_chat_enter_is_ignored() {
        let (client, handler) = handler_and_client();

        handler
            .handle_msg(&client, &chat_enter_packet(123))
            .await
            .expect("chat enter must be handled");

        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn chat_enter_for_a_joined_chat_is_posted() {
        let (client, handler) = handler_and_client();
        let chat_id = 456;
        handler
            .joined_chats
            .lock()
            .insert(SteamID::from_id(chat_id));

        handler
            .handle_msg(&client, &chat_enter_packet(chat_id))
            .await
            .expect("chat enter must be handled");

        let callback = client
            .get_callback()
            .expect("a ChatEnterCallback is posted for a joined chat");
        let callback = callback
            .as_any()
            .downcast_ref::<ChatEnterCallback>()
            .expect("the callback is a ChatEnterCallback");
        assert_eq!(callback.chat_id(), SteamID::from_id(chat_id));
    }

    #[tokio::test]
    async fn log_off_clears_joined_chats() {
        let (client, handler) = handler_and_client();
        handler.joined_chats.lock().insert(SteamID::from_id(789));

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientLoggedOff,
                    steamkit_protos::steam::CMsgClientLoggedOff::default(),
                ),
            )
            .await
            .expect("log off must be handled");

        assert!(handler.joined_chats.lock().is_empty());
    }

    #[tokio::test]
    async fn unsolicited_chat_enter_with_member_payload_is_dropped_before_decoding() {
        let (client, handler) = handler_and_client();
        let chat_id = 321u64;

        let mut msg = ClientMsg::<MsgClientChatEnter>::new(EMsg::ClientChatEnter);
        msg.body.steam_id_chat = chat_id;
        msg.body.enter_response = EChatRoomEnterResponse::Success;
        msg.body.num_members = i32::MAX;
        msg.payload.write_null_term_string("room");

        // Would otherwise be decoded as up to 1024 members.
        let mut junk = Vec::with_capacity(48 * 1024);
        while junk.len() < 48 * 1024 {
            junk.extend_from_slice(&[0x01, b'k', 0, b'v', 0]);
        }
        msg.payload.write_bytes(&junk);

        let packet = PacketClientMsg::new(EMsg::ClientChatEnter, msg.serialize())
            .expect("the crafted chat enter message must serialize into a packet");

        // The header-only pre-check reads the chat id without touching the
        // room/member payload.
        let peeked =
            ChatEnterCallback::chat_id_from_packet(&packet).expect("the chat id is in the header");
        assert_eq!(peeked, SteamID::from_id(chat_id));

        handler
            .handle_msg(&client, &packet)
            .await
            .expect("unsolicited chat enter must be handled");

        assert!(client.get_callback().is_none());
    }
}
