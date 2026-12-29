//! Creating, joining and looking up lobbies.
//!
//! Requests fail with an error when we're not logged on.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use dashmap::DashMap;
use steamkit_protos::steam::{
    CMsgClientMmsCreateLobby, CMsgClientMmsCreateLobbyResponse, CMsgClientMmsGetLobbyData,
    CMsgClientMmsGetLobbyList, CMsgClientMmsGetLobbyListResponse, CMsgClientMmsInviteToLobby,
    CMsgClientMmsJoinLobby, CMsgClientMmsJoinLobbyResponse, CMsgClientMmsLeaveLobby,
    CMsgClientMmsLeaveLobbyResponse, CMsgClientMmsLobbyData, CMsgClientMmsSetLobbyData,
    CMsgClientMmsSetLobbyDataResponse, CMsgClientMmsSetLobbyOwner,
    CMsgClientMmsSetLobbyOwnerResponse, CMsgClientMmsUserJoinedLobby, CMsgClientMmsUserLeftLobby,
    MmsKeyValuePair,
};

use crate::base::client_msg::{ClientMsgProtobuf, IClientMsg};
use crate::base::generated::steam_language::{EChatRoomEnterResponse, ELobbyType, EMsg, EResult};
use crate::base::packet_base::IPacketMsg;
use crate::error::{SteamError, SteamResult};
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::handlers::steam_friends::steam_friends::SteamFriends;
use crate::steam::steam_client::steam_client::SteamClient;
use crate::types::job_id::JobID;
use crate::types::steam_id::SteamID;
use crate::util::net_helpers::NetHelpers;

use super::callbacks::{
    CreateLobbyCallback, GetLobbyListCallback, JoinLobbyCallback, LeaveLobbyCallback,
    LobbyDataCallback, SetLobbyDataCallback, SetLobbyOwnerCallback, UserJoinedLobbyCallback,
    UserLeftLobbyCallback,
};
use super::lobby::{Filter, Lobby, Member};
use super::lobby_cache::LobbyCache;

/// The request body of a pending lobby manipulation, kept until the response
/// arrives.
#[derive(Clone, Debug)]
enum LobbyManipulationRequest {
    /// The body of a `ClientMMSCreateLobby` request.
    CreateLobby(CMsgClientMmsCreateLobby),
    /// The body of a `ClientMMSSetLobbyData` request.
    SetLobbyData(CMsgClientMmsSetLobbyData),
    /// The body of a `ClientMMSSetLobbyOwner` request.
    SetLobbyOwner(CMsgClientMmsSetLobbyOwner),
}

struct ManipulationGuard<'a> {
    requests: &'a DashMap<JobID, LobbyManipulationRequest>,
    job_id: JobID,
}

impl<'a> ManipulationGuard<'a> {
    fn new(requests: &'a DashMap<JobID, LobbyManipulationRequest>, job_id: JobID) -> Self {
        Self { requests, job_id }
    }
}

impl Drop for ManipulationGuard<'_> {
    fn drop(&mut self) {
        self.requests.remove(&self.job_id);
    }
}

/// The most lobbies cached or returned from one lobby-list response.
const MAX_LOBBIES_PER_RESPONSE: usize = 1000;

/// The most lobbies the local user is tracked as being in at once. A hostile
/// CM decides which join and create responses succeed, so the membership set
/// needs its own bound instead of growing with every accepted reply.
const MAX_JOINED_LOBBIES: usize = 256;

/// The most members read from one lobby-data message.
pub(super) const MAX_LOBBY_MEMBERS: usize = 1024;

/// The longest persona name retained for a lobby member.
pub(super) const MAX_PERSONA_NAME_LEN: usize = 256;

/// The most member metadata (raw bytes) retained from one lobby message.
const MAX_METADATA_BYTES_PER_MESSAGE: usize = 1024 * 1024;

/// A lobby request whose response is still expected.
#[derive(Clone, Debug)]
enum PendingLobbyRequest {
    /// A `get_lobby_list` request: the app and how many lobbies were asked for.
    GetLobbyList { app_id: u32, max_lobbies: i32 },
    /// A `get_lobby_data` request: the app and lobby it was for.
    GetLobbyData {
        app_id: u32,
        lobby_steam_id: SteamID,
    },
    /// A `join_lobby` request: the app and lobby it was for.
    JoinLobby {
        app_id: u32,
        lobby_steam_id: SteamID,
    },
    /// A `leave_lobby` request: the app and lobby it was for.
    LeaveLobby {
        app_id: u32,
        lobby_steam_id: SteamID,
    },
}

/// Removes a pending lobby request when the request fails or is cancelled.
struct PendingLobbyGuard<'a> {
    requests: &'a DashMap<JobID, PendingLobbyRequest>,
    job_id: JobID,
}

impl<'a> PendingLobbyGuard<'a> {
    fn new(requests: &'a DashMap<JobID, PendingLobbyRequest>, job_id: JobID) -> Self {
        Self { requests, job_id }
    }
}

impl Drop for PendingLobbyGuard<'_> {
    fn drop(&mut self) {
        self.requests.remove(&self.job_id);
    }
}

/// Creates, joins and looks up lobbies.
pub struct SteamMatchmaking {
    client: Weak<SteamClient>,
    lobby_manipulation_requests: DashMap<JobID, LobbyManipulationRequest>,
    pending_lobby_requests: DashMap<JobID, PendingLobbyRequest>,
    lobby_cache: LobbyCache,
    /// Lobbies the local user is currently in, mapped to their app id.
    joined_lobbies: DashMap<SteamID, u32>,
}

impl std::fmt::Debug for SteamMatchmaking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteamMatchmaking")
            .field(
                "pending_manipulations",
                &self.lobby_manipulation_requests.len(),
            )
            .field("pending_lobby_requests", &self.pending_lobby_requests.len())
            .field("joined_lobbies", &self.joined_lobbies.len())
            .finish()
    }
}

impl SteamMatchmaking {
    /// Creates the handler and stores a weak back-reference to the client.
    pub fn new(client: &Arc<SteamClient>) -> Self {
        Self {
            client: Arc::downgrade(client),
            lobby_manipulation_requests: DashMap::new(),
            pending_lobby_requests: DashMap::new(),
            lobby_cache: LobbyCache::new(),
            joined_lobbies: DashMap::new(),
        }
    }

    /// Upgrades the weak client reference.
    fn client(&self) -> SteamResult<Arc<SteamClient>> {
        self.client
            .upgrade()
            .ok_or_else(|| SteamError::Connection("SteamClient has been dropped".to_string()))
    }

    /// Creates a new lobby.
    ///
    /// * `app_id` - the app the lobby belongs to.
    /// * `lobby_type` - the type of the lobby.
    /// * `max_members` - the maximum number of members.
    /// * `lobby_flags` - the lobby flags.
    /// * `metadata` - the lobby metadata; `None` means none.
    pub async fn create_lobby(
        &self,
        app_id: u32,
        lobby_type: ELobbyType,
        max_members: i32,
        lobby_flags: i32,
        metadata: Option<&BTreeMap<String, String>>,
    ) -> SteamResult<CreateLobbyCallback> {
        let client = self.client()?;

        let Some(cell_id) = client.cell_id() else {
            return Err(SteamError::Connection("User not logged in.".to_string()));
        };

        let persona_name = client
            .get_required_handler::<SteamFriends>()?
            .get_persona_name();

        let mut create_lobby =
            ClientMsgProtobuf::<CMsgClientMmsCreateLobby>::new(EMsg::ClientMMSCreateLobby);

        {
            let body = create_lobby.body_mut();
            body.app_id = Some(app_id);
            body.lobby_type = Some(lobby_type.value());
            body.max_members = Some(max_members);
            body.lobby_flags = Some(lobby_flags);
            body.cell_id = Some(cell_id);
            body.public_ip = Some(NetHelpers::get_msg_ip_address(&public_ip_of(&client)));
            body.persona_name_owner = persona_name;
            body.metadata = Lobby::encode_metadata(metadata);
        }

        let job_id = client.get_next_job_id();
        create_lobby.set_source_job_id(job_id);

        let job = client.start_job::<CreateLobbyCallback>(job_id);

        self.lobby_manipulation_requests.insert(
            job_id,
            LobbyManipulationRequest::CreateLobby(create_lobby.body().clone()),
        );

        if let Err(error) = self.send(&mut create_lobby, app_id) {
            self.lobby_manipulation_requests.remove(&job_id);
            return Err(error);
        }

        let _guard = ManipulationGuard::new(&self.lobby_manipulation_requests, job_id);

        self.finish_manipulation(job_id, job.wait().await)
    }

    /// Updates a lobby: its type, maximum number of members, flags and metadata.
    pub async fn set_lobby_data(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
        lobby_type: ELobbyType,
        max_members: i32,
        lobby_flags: i32,
        metadata: Option<&BTreeMap<String, String>>,
    ) -> SteamResult<SetLobbyDataCallback> {
        let client = self.client()?;

        let mut set_lobby_data =
            ClientMsgProtobuf::<CMsgClientMmsSetLobbyData>::new(EMsg::ClientMMSSetLobbyData);

        {
            let body = set_lobby_data.body_mut();
            body.app_id = Some(app_id);
            body.steam_id_lobby = Some(lobby_steam_id.convert_to_u64());
            body.steam_id_member = Some(0);
            body.lobby_type = Some(lobby_type.value());
            body.max_members = Some(max_members);
            body.lobby_flags = Some(lobby_flags);
            body.metadata = Lobby::encode_metadata(metadata);
        }

        let job_id = client.get_next_job_id();
        set_lobby_data.set_source_job_id(job_id);

        let job = client.start_job::<SetLobbyDataCallback>(job_id);

        self.lobby_manipulation_requests.insert(
            job_id,
            LobbyManipulationRequest::SetLobbyData(set_lobby_data.body().clone()),
        );

        if let Err(error) = self.send(&mut set_lobby_data, app_id) {
            self.lobby_manipulation_requests.remove(&job_id);
            return Err(error);
        }

        let _guard = ManipulationGuard::new(&self.lobby_manipulation_requests, job_id);

        self.finish_manipulation(job_id, job.wait().await)
    }

    /// Updates the current user's member metadata in a lobby.
    pub async fn set_lobby_member_data(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
        metadata: &BTreeMap<String, String>,
    ) -> SteamResult<SetLobbyDataCallback> {
        let client = self.client()?;

        let Some(steam_id) = client.steam_id() else {
            return Err(SteamError::Connection("User not logged in.".to_string()));
        };

        let mut set_lobby_data =
            ClientMsgProtobuf::<CMsgClientMmsSetLobbyData>::new(EMsg::ClientMMSSetLobbyData);

        {
            let body = set_lobby_data.body_mut();
            body.app_id = Some(app_id);
            body.steam_id_lobby = Some(lobby_steam_id.convert_to_u64());
            body.steam_id_member = Some(steam_id.convert_to_u64());
            body.metadata = Lobby::encode_metadata(Some(metadata));
        }

        let job_id = client.get_next_job_id();
        set_lobby_data.set_source_job_id(job_id);

        let job = client.start_job::<SetLobbyDataCallback>(job_id);

        self.lobby_manipulation_requests.insert(
            job_id,
            LobbyManipulationRequest::SetLobbyData(set_lobby_data.body().clone()),
        );

        if let Err(error) = self.send(&mut set_lobby_data, app_id) {
            self.lobby_manipulation_requests.remove(&job_id);
            return Err(error);
        }

        let _guard = ManipulationGuard::new(&self.lobby_manipulation_requests, job_id);

        self.finish_manipulation(job_id, job.wait().await)
    }

    /// Changes the owner of a lobby.
    pub async fn set_lobby_owner(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
        new_owner: SteamID,
    ) -> SteamResult<SetLobbyOwnerCallback> {
        let client = self.client()?;

        let mut set_lobby_owner =
            ClientMsgProtobuf::<CMsgClientMmsSetLobbyOwner>::new(EMsg::ClientMMSSetLobbyOwner);

        {
            let body = set_lobby_owner.body_mut();
            body.app_id = Some(app_id);
            body.steam_id_lobby = Some(lobby_steam_id.convert_to_u64());
            body.steam_id_new_owner = Some(new_owner.convert_to_u64());
        }

        let job_id = client.get_next_job_id();
        set_lobby_owner.set_source_job_id(job_id);

        let job = client.start_job::<SetLobbyOwnerCallback>(job_id);

        self.lobby_manipulation_requests.insert(
            job_id,
            LobbyManipulationRequest::SetLobbyOwner(set_lobby_owner.body().clone()),
        );

        if let Err(error) = self.send(&mut set_lobby_owner, app_id) {
            self.lobby_manipulation_requests.remove(&job_id);
            return Err(error);
        }

        let _guard = ManipulationGuard::new(&self.lobby_manipulation_requests, job_id);

        self.finish_manipulation(job_id, job.wait().await)
    }

    /// Requests a list of lobbies.
    ///
    /// * `filters` - optional filters.
    /// * `max_lobbies` - optional maximum number of lobbies; `-1` means no limit.
    pub async fn get_lobby_list(
        &self,
        app_id: u32,
        filters: Option<&[Box<dyn Filter>]>,
        max_lobbies: i32,
    ) -> SteamResult<GetLobbyListCallback> {
        let client = self.client()?;

        let Some(cell_id) = client.cell_id() else {
            return Err(SteamError::Connection("User not logged in.".to_string()));
        };

        let mut get_lobbies =
            ClientMsgProtobuf::<CMsgClientMmsGetLobbyList>::new(EMsg::ClientMMSGetLobbyList);

        {
            let body = get_lobbies.body_mut();
            body.app_id = Some(app_id);
            body.cell_id = Some(cell_id);
            body.public_ip = Some(NetHelpers::get_msg_ip_address(&public_ip_of(&client)));
            body.num_lobbies_requested = Some(max_lobbies);

            if let Some(filters) = filters {
                body.filters = filters.iter().map(|filter| filter.serialize()).collect();
            }
        }

        let job_id = client.get_next_job_id();
        get_lobbies.set_source_job_id(job_id);

        let job = client.start_job::<GetLobbyListCallback>(job_id);

        self.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyList {
                app_id,
                max_lobbies,
            },
        );
        let _guard = PendingLobbyGuard::new(&self.pending_lobby_requests, job_id);

        if let Err(error) = self.send(&mut get_lobbies, app_id) {
            return Err(error);
        }

        job.wait().await
    }

    /// Joins a lobby.
    pub async fn join_lobby(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
    ) -> SteamResult<JoinLobbyCallback> {
        let client = self.client()?;

        let Some(persona_name) = client
            .get_required_handler::<SteamFriends>()?
            .get_persona_name()
        else {
            return Err(SteamError::Connection("User not logged in.".to_string()));
        };

        let mut join_lobby =
            ClientMsgProtobuf::<CMsgClientMmsJoinLobby>::new(EMsg::ClientMMSJoinLobby);

        {
            let body = join_lobby.body_mut();
            body.app_id = Some(app_id);
            body.persona_name = Some(persona_name);
            body.steam_id_lobby = Some(lobby_steam_id.convert_to_u64());
        }

        let job_id = client.get_next_job_id();
        join_lobby.set_source_job_id(job_id);

        let job = client.start_job::<JoinLobbyCallback>(job_id);

        self.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::JoinLobby {
                app_id,
                lobby_steam_id,
            },
        );
        let _guard = PendingLobbyGuard::new(&self.pending_lobby_requests, job_id);

        if let Err(error) = self.send(&mut join_lobby, app_id) {
            return Err(error);
        }

        job.wait().await
    }

    /// Leaves a lobby.
    pub async fn leave_lobby(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
    ) -> SteamResult<LeaveLobbyCallback> {
        let client = self.client()?;

        let mut leave_lobby =
            ClientMsgProtobuf::<CMsgClientMmsLeaveLobby>::new(EMsg::ClientMMSLeaveLobby);

        {
            let body = leave_lobby.body_mut();
            body.app_id = Some(app_id);
            body.steam_id_lobby = Some(lobby_steam_id.convert_to_u64());
        }

        let job_id = client.get_next_job_id();
        leave_lobby.set_source_job_id(job_id);

        let job = client.start_job::<LeaveLobbyCallback>(job_id);

        self.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::LeaveLobby {
                app_id,
                lobby_steam_id,
            },
        );
        let _guard = PendingLobbyGuard::new(&self.pending_lobby_requests, job_id);

        if let Err(error) = self.send(&mut leave_lobby, app_id) {
            return Err(error);
        }

        job.wait().await
    }

    /// Requests a lobby's data.
    pub async fn get_lobby_data(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
    ) -> SteamResult<LobbyDataCallback> {
        let client = self.client()?;

        let mut get_lobby_data =
            ClientMsgProtobuf::<CMsgClientMmsGetLobbyData>::new(EMsg::ClientMMSGetLobbyData);

        {
            let body = get_lobby_data.body_mut();
            body.app_id = Some(app_id);
            body.steam_id_lobby = Some(lobby_steam_id.convert_to_u64());
        }

        let job_id = client.get_next_job_id();
        get_lobby_data.set_source_job_id(job_id);

        let job = client.start_job::<LobbyDataCallback>(job_id);

        self.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id,
                lobby_steam_id,
            },
        );
        let _guard = PendingLobbyGuard::new(&self.pending_lobby_requests, job_id);

        if let Err(error) = self.send(&mut get_lobby_data, app_id) {
            return Err(error);
        }

        job.wait().await
    }

    /// Invites a user to a lobby. Steam doesn't tell us whether the invite
    /// worked.
    pub fn invite_to_lobby(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
        user_steam_id: SteamID,
    ) -> SteamResult<()> {
        self.client()?;

        let mut invite =
            ClientMsgProtobuf::<CMsgClientMmsInviteToLobby>::new(EMsg::ClientMMSInviteToLobby);

        {
            let body = invite.body_mut();
            body.app_id = Some(app_id);
            body.steam_id_lobby = Some(lobby_steam_id.convert_to_u64());
            body.steam_id_user_invited = Some(user_steam_id.convert_to_u64());
        }

        self.send(&mut invite, app_id)
    }

    /// A lobby from the local cache, if it's there. Doesn't send any request.
    pub fn get_lobby(&self, app_id: u32, lobby_steam_id: SteamID) -> Option<Lobby> {
        self.lobby_cache.get_lobby(app_id, lobby_steam_id)
    }

    /// Sends a matchmaking message for the given app.
    pub fn send<T>(&self, msg: &mut ClientMsgProtobuf<T>, app_id: u32) -> SteamResult<()>
    where
        T: prost::Message + Default,
    {
        msg.proto_header_mut().routing_appid = Some(app_id);

        let client = self.client()?;
        client.send(msg)
    }

    /// Removes every cached lobby and forgets the lobbies we were in.
    pub fn clear_lobby_cache(&self) {
        self.lobby_cache.clear();
        self.joined_lobbies.clear();
    }

    /// Records that the local user is in a lobby, unless the membership set is
    /// already at `MAX_JOINED_LOBBIES`. Re-recording a known lobby is always
    /// allowed.
    fn track_joined_lobby(&self, lobby_steam_id: SteamID, app_id: u32) {
        if self.joined_lobbies.contains_key(&lobby_steam_id)
            || self.joined_lobbies.len() < MAX_JOINED_LOBBIES
        {
            self.joined_lobbies.insert(lobby_steam_id, app_id);
        }
    }

    /// Finishes a lobby manipulation job. Handled responses remove their
    /// request from the pending ones; this also removes it when the job fails
    /// or is cancelled (on disconnect, for example).
    fn finish_manipulation<T>(&self, job_id: JobID, result: SteamResult<T>) -> SteamResult<T> {
        if result.is_err() {
            self.lobby_manipulation_requests.remove(&job_id);
        }

        result
    }

    /// Handles the response of a create lobby request.
    fn handle_create_lobby_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response =
            ClientMsgProtobuf::<CMsgClientMmsCreateLobbyResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let job_id = response.target_job_id();

        if let Some((_, request)) = self.lobby_manipulation_requests.remove(&job_id) {
            if is_ok(body.eresult) {
                if let LobbyManipulationRequest::CreateLobby(create_lobby) = request {
                    let steam_id = client.steam_id();

                    let members = vec![Member::new(
                        steam_id.unwrap_or_default(),
                        truncate_str(
                            create_lobby
                                .persona_name_owner
                                .as_deref()
                                .unwrap_or_default(),
                            MAX_PERSONA_NAME_LEN,
                        ),
                        None,
                    )];

                    let metadata = Lobby::decode_metadata(
                        &create_lobby.metadata,
                        create_lobby.metadata_kv.as_deref(),
                    )?;
                    let app_id = create_lobby.app_id.unwrap_or(0);
                    let lobby_steam_id = SteamID::from_id(body.steam_id_lobby.unwrap_or(0));

                    self.lobby_cache.cache_lobby(
                        app_id,
                        Lobby::new(
                            lobby_steam_id,
                            lobby_type_of(create_lobby.lobby_type),
                            create_lobby.lobby_flags.unwrap_or(0),
                            steam_id,
                            Some(metadata),
                            create_lobby.max_members.unwrap_or(0),
                            1,
                            Some(members),
                            None,
                            None,
                        ),
                    );
                    // Creating a lobby puts the local user in it.
                    self.track_joined_lobby(lobby_steam_id, app_id);
                }
            }
        }

        client.post_callback(Box::new(CreateLobbyCallback::new(
            job_id,
            body.app_id.unwrap_or(0),
            result_of(body.eresult),
            SteamID::from_id(body.steam_id_lobby.unwrap_or(0)),
        )));

        Ok(())
    }

    /// Handles the response of a set lobby data request.
    fn handle_set_lobby_data_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response =
            ClientMsgProtobuf::<CMsgClientMmsSetLobbyDataResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let job_id = response.target_job_id();

        if let Some((_, request)) = self.lobby_manipulation_requests.remove(&job_id) {
            if is_ok(body.eresult) {
                if let LobbyManipulationRequest::SetLobbyData(set_lobby_data) = request {
                    let app_id = set_lobby_data.app_id.unwrap_or(0);
                    let lobby_steam_id =
                        SteamID::from_id(set_lobby_data.steam_id_lobby.unwrap_or(0));

                    if let Some(lobby) = self.lobby_cache.get_lobby(app_id, lobby_steam_id) {
                        let metadata = Lobby::decode_metadata(
                            &set_lobby_data.metadata,
                            set_lobby_data.metadata_kv.as_deref(),
                        )?;

                        if set_lobby_data.steam_id_member.unwrap_or(0) == 0 {
                            self.lobby_cache.cache_lobby(
                                app_id,
                                Lobby::new(
                                    lobby.steam_id(),
                                    lobby_type_of(set_lobby_data.lobby_type),
                                    set_lobby_data.lobby_flags.unwrap_or(0),
                                    lobby.owner_steam_id(),
                                    Some(metadata),
                                    set_lobby_data.max_members.unwrap_or(0),
                                    lobby.num_members(),
                                    Some(lobby.members().to_vec()),
                                    lobby.distance(),
                                    lobby.weight(),
                                ),
                            );
                        } else {
                            let member_id =
                                SteamID::from_id(set_lobby_data.steam_id_member.unwrap_or(0));

                            let members: Vec<Member> = lobby
                                .members()
                                .iter()
                                .map(|member| {
                                    if member.steam_id() == member_id {
                                        Member::new(
                                            member.steam_id(),
                                            member.persona_name(),
                                            Some(metadata.clone()),
                                        )
                                    } else {
                                        member.clone()
                                    }
                                })
                                .collect();

                            self.lobby_cache
                                .update_lobby_members(app_id, &lobby, Some(members));
                        }
                    }
                }
            }
        }

        client.post_callback(Box::new(SetLobbyDataCallback::new(
            job_id,
            body.app_id.unwrap_or(0),
            result_of(body.eresult),
            SteamID::from_id(body.steam_id_lobby.unwrap_or(0)),
        )));

        Ok(())
    }

    /// Handles the response of a set lobby owner request.
    fn handle_set_lobby_owner_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response =
            ClientMsgProtobuf::<CMsgClientMmsSetLobbyOwnerResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let job_id = response.target_job_id();

        if let Some((_, request)) = self.lobby_manipulation_requests.remove(&job_id) {
            if is_ok(body.eresult) {
                if let LobbyManipulationRequest::SetLobbyOwner(set_lobby_owner) = request {
                    self.lobby_cache.update_lobby_owner(
                        body.app_id.unwrap_or(0),
                        SteamID::from_id(body.steam_id_lobby.unwrap_or(0)),
                        SteamID::from_id(set_lobby_owner.steam_id_new_owner.unwrap_or(0)),
                    );
                }
            }
        }

        client.post_callback(Box::new(SetLobbyOwnerCallback::new(
            job_id,
            body.app_id.unwrap_or(0),
            result_of(body.eresult),
            SteamID::from_id(body.steam_id_lobby.unwrap_or(0)),
        )));

        Ok(())
    }

    /// Handles the response of a get lobby list request.
    fn handle_get_lobby_list_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response =
            ClientMsgProtobuf::<CMsgClientMmsGetLobbyListResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let job_id = response.target_job_id();

        // Only the response to our own request is processed; an unsolicited
        // one must not grow the cache or the callback queue.
        let requested =
            self.pending_lobby_requests
                .get(&job_id)
                .and_then(|request| match &*request {
                    PendingLobbyRequest::GetLobbyList {
                        app_id,
                        max_lobbies,
                    } => Some((*app_id, *max_lobbies)),
                    _ => None,
                });

        let Some((app_id, requested_max)) = requested else {
            return Ok(());
        };
        self.pending_lobby_requests.remove(&job_id);

        let max_lobbies = if requested_max < 0 {
            MAX_LOBBIES_PER_RESPONSE
        } else {
            (requested_max as usize).min(MAX_LOBBIES_PER_RESPONSE)
        };

        let mut lobby_list = Vec::with_capacity(body.lobbies.len().min(max_lobbies));
        let mut metadata_bytes = 0usize;

        for lobby in body.lobbies.iter().take(max_lobbies) {
            metadata_bytes = metadata_bytes.saturating_add(raw_metadata_bytes(
                &lobby.metadata,
                lobby.metadata_kv.as_deref(),
            ));
            if metadata_bytes > MAX_METADATA_BYTES_PER_MESSAGE {
                return Err(SteamError::Malformed(
                    "Lobby list metadata exceeded its byte budget".to_string(),
                ));
            }

            let existing_lobby = self
                .lobby_cache
                .get_lobby(app_id, SteamID::from_id(lobby.steam_id.unwrap_or(0)));

            let members = existing_lobby
                .as_ref()
                .map(|existing| existing.members().to_vec());

            let metadata = Lobby::decode_metadata(&lobby.metadata, lobby.metadata_kv.as_deref())?;

            lobby_list.push(Lobby::new(
                SteamID::from_id(lobby.steam_id.unwrap_or(0)),
                lobby_type_of(lobby.lobby_type),
                lobby.lobby_flags.unwrap_or(0),
                existing_lobby
                    .as_ref()
                    .and_then(|existing| existing.owner_steam_id()),
                Some(metadata),
                lobby.max_members.unwrap_or(0),
                lobby.num_members.unwrap_or(0),
                members,
                lobby.distance,
                lobby.weight,
            ));
        }

        for lobby in &lobby_list {
            self.lobby_cache.cache_lobby(app_id, lobby.clone());
        }

        client.post_callback(Box::new(GetLobbyListCallback::new(
            job_id,
            app_id,
            result_of(body.eresult),
            lobby_list,
        )));

        Ok(())
    }

    /// Handles the response of a join lobby request.
    fn handle_join_lobby_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response =
            ClientMsgProtobuf::<CMsgClientMmsJoinLobbyResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let job_id = response.target_job_id();

        // Unsolicited join responses must not grow the cache or the callback
        // queue: accept only the reply to our own join_lobby request. The
        // cache key and the callback are bound to the ids we asked for, never
        // the peer-supplied body ids, so a reply cannot create entries under
        // another app or lobby.
        let requested =
            self.pending_lobby_requests
                .get(&job_id)
                .and_then(|request| match &*request {
                    PendingLobbyRequest::JoinLobby {
                        app_id,
                        lobby_steam_id,
                    } => Some((*app_id, *lobby_steam_id)),
                    _ => None,
                });

        let Some((app_id, lobby_steam_id)) = requested else {
            return Ok(());
        };
        self.pending_lobby_requests.remove(&job_id);

        let enter_response =
            EChatRoomEnterResponse::from_value(body.chat_room_enter_response.unwrap_or(0))
                .unwrap_or(EChatRoomEnterResponse::Error);
        let mut joined_lobby: Option<Lobby> = None;

        if body.steam_id_lobby.is_some() {
            let mut members = Vec::with_capacity(body.members.len().min(MAX_LOBBY_MEMBERS));
            let mut metadata_bytes = 0usize;

            for member in body.members.iter().take(MAX_LOBBY_MEMBERS) {
                metadata_bytes = metadata_bytes.saturating_add(raw_metadata_bytes(
                    &member.metadata,
                    member.metadata_kv.as_deref(),
                ));
                if metadata_bytes > MAX_METADATA_BYTES_PER_MESSAGE {
                    return Err(SteamError::Malformed(
                        "Lobby members exceeded their metadata byte budget".to_string(),
                    ));
                }

                let metadata =
                    Lobby::decode_metadata(&member.metadata, member.metadata_kv.as_deref())?;

                members.push(Member::new(
                    SteamID::from_id(member.steam_id.unwrap_or(0)),
                    truncate_str(
                        member.persona_name.as_deref().unwrap_or_default(),
                        MAX_PERSONA_NAME_LEN,
                    ),
                    Some(metadata),
                ));
            }

            let cached_lobby = self.lobby_cache.get_lobby(app_id, lobby_steam_id);

            let metadata = Lobby::decode_metadata(&body.metadata, body.metadata_kv.as_deref())?;

            let lobby = Lobby::new(
                lobby_steam_id,
                lobby_type_of(body.lobby_type),
                body.lobby_flags.unwrap_or(0),
                Some(SteamID::from_id(body.steam_id_owner.unwrap_or(0))),
                Some(metadata),
                body.max_members.unwrap_or(0),
                members.len() as i32,
                Some(members),
                cached_lobby.as_ref().and_then(|cached| cached.distance()),
                cached_lobby.as_ref().and_then(|cached| cached.weight()),
            );

            self.lobby_cache.cache_lobby(app_id, lobby.clone());
            if enter_response == EChatRoomEnterResponse::Success {
                self.track_joined_lobby(lobby_steam_id, app_id);
            }
            joined_lobby = Some(lobby);
        }

        client.post_callback(Box::new(JoinLobbyCallback::new(
            job_id,
            app_id,
            enter_response,
            joined_lobby,
        )));

        Ok(())
    }

    /// Handles the response of a leave lobby request.
    fn handle_leave_lobby_response(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response =
            ClientMsgProtobuf::<CMsgClientMmsLeaveLobbyResponse>::from_packet(packet_msg)?;
        let body = response.body();
        let job_id = response.target_job_id();

        // Only the reply to our own leave_lobby request is processed; an
        // unsolicited one must not clear the cached lobby or post a callback.
        let requested =
            self.pending_lobby_requests
                .get(&job_id)
                .and_then(|request| match &*request {
                    PendingLobbyRequest::LeaveLobby {
                        app_id,
                        lobby_steam_id,
                    } => Some((*app_id, *lobby_steam_id)),
                    _ => None,
                });

        let Some((requested_app_id, requested_lobby_id)) = requested else {
            return Ok(());
        };
        self.pending_lobby_requests.remove(&job_id);

        if is_ok(body.eresult) {
            self.joined_lobbies.remove(&requested_lobby_id);
            self.lobby_cache
                .clear_lobby_members(requested_app_id, requested_lobby_id);
        }

        client.post_callback(Box::new(LeaveLobbyCallback::new(
            job_id,
            body.app_id.unwrap_or(0),
            result_of(body.eresult),
            SteamID::from_id(body.steam_id_lobby.unwrap_or(0)),
        )));

        Ok(())
    }

    /// Handles the lobby data Steam sends us.
    fn handle_lobby_data(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response = ClientMsgProtobuf::<CMsgClientMmsLobbyData>::from_packet(packet_msg)?;
        let body = response.body();
        let job_id = response.target_job_id();
        let lobby_steam_id = SteamID::from_id(body.steam_id_lobby.unwrap_or(0));

        // The request knows the app id even when the response omits it. An
        // unsolicited update is accepted only for a lobby the local user is
        // in, and takes the app id from that tracked membership; anything else
        // (for example a cached lobby-list entry the user never joined) must
        // not rewrite the cache or post a callback.
        let requested_app_id = self
            .pending_lobby_requests
            .get(&job_id)
            .and_then(|request| match &*request {
                PendingLobbyRequest::GetLobbyData {
                    app_id,
                    lobby_steam_id: request_lobby_id,
                } if *request_lobby_id == lobby_steam_id => Some(*app_id),
                _ => None,
            });
        let app_id = if let Some(requested_app_id) = requested_app_id {
            requested_app_id
        } else if let Some(joined_app_id) = self.joined_lobbies.get(&lobby_steam_id).map(|app| *app)
        {
            joined_app_id
        } else {
            return Ok(());
        };

        let cached_lobby = self.lobby_cache.get_lobby(app_id, lobby_steam_id);

        if requested_app_id.is_some() {
            self.pending_lobby_requests.remove(&job_id);
        }

        let members = if body.members.is_empty() {
            cached_lobby
                .as_ref()
                .map(|cached| cached.members().to_vec())
                .unwrap_or_default()
        } else {
            let mut members = Vec::with_capacity(body.members.len().min(MAX_LOBBY_MEMBERS));
            let mut metadata_bytes = 0usize;

            for member in body.members.iter().take(MAX_LOBBY_MEMBERS) {
                metadata_bytes = metadata_bytes.saturating_add(raw_metadata_bytes(
                    &member.metadata,
                    member.metadata_kv.as_deref(),
                ));
                if metadata_bytes > MAX_METADATA_BYTES_PER_MESSAGE {
                    return Err(SteamError::Malformed(
                        "Lobby members exceeded their metadata byte budget".to_string(),
                    ));
                }

                let metadata =
                    Lobby::decode_metadata(&member.metadata, member.metadata_kv.as_deref())?;

                members.push(Member::new(
                    SteamID::from_id(member.steam_id.unwrap_or(0)),
                    truncate_str(
                        member.persona_name.as_deref().unwrap_or_default(),
                        MAX_PERSONA_NAME_LEN,
                    ),
                    Some(metadata),
                ));
            }

            members
        };

        let metadata = Lobby::decode_metadata(&body.metadata, body.metadata_kv.as_deref())?;

        let updated_lobby = Lobby::new(
            lobby_steam_id,
            lobby_type_of(body.lobby_type),
            body.lobby_flags.unwrap_or(0),
            Some(SteamID::from_id(body.steam_id_owner.unwrap_or(0))),
            Some(metadata),
            body.max_members.unwrap_or(0),
            body.num_members.unwrap_or(0),
            Some(members),
            cached_lobby.as_ref().and_then(|cached| cached.distance()),
            cached_lobby.as_ref().and_then(|cached| cached.weight()),
        );

        self.lobby_cache.cache_lobby(app_id, updated_lobby.clone());

        client.post_callback(Box::new(LobbyDataCallback::new(
            job_id,
            app_id,
            updated_lobby,
        )));

        Ok(())
    }

    /// Handles the message that a user joined a lobby.
    fn handle_user_joined_lobby(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response = ClientMsgProtobuf::<CMsgClientMmsUserJoinedLobby>::from_packet(packet_msg)?;
        let body = response.body();
        let lobby_steam_id = SteamID::from_id(body.steam_id_lobby.unwrap_or(0));

        // Membership updates are legitimate only for lobbies the local user is
        // in; anything else is a hostile or confused CM rewriting our cache.
        // The app id comes from the tracked membership, not the body.
        let Some(app_id) = self.joined_lobbies.get(&lobby_steam_id).map(|app| *app) else {
            return Ok(());
        };

        let joining_member = self.lobby_cache.add_cached_lobby_member(
            app_id,
            lobby_steam_id,
            SteamID::from_id(body.steam_id_user.unwrap_or(0)),
            body.persona_name.as_deref().unwrap_or_default(),
        );

        if let Some(joining_member) = joining_member {
            client.post_callback(Box::new(UserJoinedLobbyCallback::new(
                app_id,
                lobby_steam_id,
                joining_member,
            )));
        }

        Ok(())
    }

    /// Handles the message that a user left a lobby.
    fn handle_user_left_lobby(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let response = ClientMsgProtobuf::<CMsgClientMmsUserLeftLobby>::from_packet(packet_msg)?;
        let body = response.body();
        let lobby_steam_id = SteamID::from_id(body.steam_id_lobby.unwrap_or(0));

        // Like joins, a leave is accepted only for a lobby the local user is
        // in, and the app id comes from the tracked membership.
        let Some(app_id) = self.joined_lobbies.get(&lobby_steam_id).map(|app| *app) else {
            return Ok(());
        };

        let Some(leaving_member) = self.lobby_cache.remove_cached_lobby_member(
            app_id,
            lobby_steam_id,
            SteamID::from_id(body.steam_id_user.unwrap_or(0)),
        ) else {
            return Ok(());
        };

        if Some(leaving_member.steam_id()) == client.steam_id() {
            self.lobby_cache.clear_lobby_members(app_id, lobby_steam_id);
            self.joined_lobbies.remove(&lobby_steam_id);
        }

        client.post_callback(Box::new(UserLeftLobbyCallback::new(
            app_id,
            lobby_steam_id,
            leaving_member,
        )));

        Ok(())
    }
}

#[async_trait]
impl ClientMsgHandler for SteamMatchmaking {
    async fn handle_msg(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        match packet_msg.msg_type() {
            EMsg::ClientMMSCreateLobbyResponse => {
                self.handle_create_lobby_response(client, packet_msg)?;
            }
            EMsg::ClientMMSSetLobbyDataResponse => {
                self.handle_set_lobby_data_response(client, packet_msg)?;
            }
            EMsg::ClientMMSSetLobbyOwnerResponse => {
                self.handle_set_lobby_owner_response(client, packet_msg)?;
            }
            EMsg::ClientMMSLobbyData => {
                self.handle_lobby_data(client, packet_msg)?;
            }
            EMsg::ClientMMSGetLobbyListResponse => {
                self.handle_get_lobby_list_response(client, packet_msg)?;
            }
            EMsg::ClientMMSJoinLobbyResponse => {
                self.handle_join_lobby_response(client, packet_msg)?;
            }
            EMsg::ClientMMSLeaveLobbyResponse => {
                self.handle_leave_lobby_response(client, packet_msg)?;
            }
            EMsg::ClientMMSUserJoinedLobby => {
                self.handle_user_joined_lobby(client, packet_msg)?;
            }
            EMsg::ClientMMSUserLeftLobby => {
                self.handle_user_left_lobby(client, packet_msg)?;
            }
            EMsg::ClientLogOff | EMsg::ClientLoggedOff => {
                // Forget lobby membership on log off.
                self.joined_lobbies.clear();
            }
            _ => {}
        }

        Ok(())
    }
}

/// The raw byte size of a metadata pair list plus the optional legacy blob.
fn raw_metadata_bytes(pairs: &[MmsKeyValuePair], legacy_buffer: Option<&[u8]>) -> usize {
    pairs
        .iter()
        .fold(0usize, |total, pair| {
            total
                .saturating_add(pair.name.as_ref().map_or(0, |name| name.len()))
                .saturating_add(pair.value.as_ref().map_or(0, |value| value.len()))
        })
        .saturating_add(legacy_buffer.map_or(0, |buffer| buffer.len()))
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

/// Our public IP address, or the unspecified address if it isn't known yet.
fn public_ip_of(client: &SteamClient) -> IpAddr {
    client
        .public_ip()
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Whether the result code means success.
fn is_ok(eresult: Option<i32>) -> bool {
    eresult.unwrap_or(0) == EResult::OK.value()
}

/// Converts a raw result code into an [`EResult`].
fn result_of(eresult: Option<i32>) -> EResult {
    EResult::from_value(eresult.unwrap_or(0)).unwrap_or(EResult::Invalid)
}

/// Converts a raw lobby type into an [`ELobbyType`].
fn lobby_type_of(lobby_type: Option<i32>) -> ELobbyType {
    ELobbyType::from_value(lobby_type.unwrap_or(0)).unwrap_or(ELobbyType::Private)
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamkit_protos::steam::{
        c_msg_client_mms_get_lobby_list_response, c_msg_client_mms_join_lobby_response,
        c_msg_client_mms_lobby_data,
    };

    use crate::base::client_msg::IClientMsg;
    use crate::base::packet_base::PacketClientMsgProtobuf;

    const APP_ID: u32 = 480;

    fn proto_packet<T>(e_msg: EMsg, job_id: Option<JobID>, body: T) -> PacketClientMsgProtobuf
    where
        T: prost::Message + Default,
    {
        let mut msg = ClientMsgProtobuf::<T>::new(e_msg);
        msg.set_body(body);
        if let Some(job_id) = job_id {
            msg.set_target_job_id(job_id);
        }

        PacketClientMsgProtobuf::new(e_msg, msg.serialize())
            .expect("the crafted message must serialize into a packet")
    }

    fn handler_and_client() -> (Arc<SteamClient>, Arc<SteamMatchmaking>) {
        let client = SteamClient::new();
        let handler = client
            .get_handler::<SteamMatchmaking>()
            .expect("SteamMatchmaking is registered by default");
        (client, handler)
    }

    fn lobby_data(lobby_id: SteamID, members: usize) -> CMsgClientMmsLobbyData {
        CMsgClientMmsLobbyData {
            app_id: Some(APP_ID),
            steam_id_lobby: Some(lobby_id.convert_to_u64()),
            members: (0..members)
                .map(|index| c_msg_client_mms_lobby_data::Member {
                    steam_id: Some(76561197960265728 + index as u64),
                    persona_name: Some("member".to_string()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn unsolicited_lobby_data_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(1);

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSLobbyData, None, lobby_data(lobby_id, 3)),
            )
            .await
            .expect("lobby data must be handled");

        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn requested_lobby_data_is_accepted_and_capped() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(2);
        let job_id = JobID::from_value(77);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSLobbyData,
                    Some(job_id),
                    lobby_data(lobby_id, MAX_LOBBY_MEMBERS + 10),
                ),
            )
            .await
            .expect("lobby data must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the requested lobby is cached");
        assert_eq!(lobby.members().len(), MAX_LOBBY_MEMBERS);

        let callback = client
            .get_callback()
            .expect("a LobbyDataCallback is posted for a requested lobby");
        let callback = callback
            .as_any()
            .downcast_ref::<LobbyDataCallback>()
            .expect("the callback is a LobbyDataCallback");
        assert_eq!(callback.lobby().steam_id(), lobby_id);

        assert!(handler.pending_lobby_requests.is_empty());
    }

    #[tokio::test]
    async fn lobby_data_for_another_lobby_does_not_consume_the_request() {
        let (client, handler) = handler_and_client();
        let requested_id = SteamID::from_id(3);
        let other_id = SteamID::from_id(4);
        let job_id = JobID::from_value(78);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id: APP_ID,
                lobby_steam_id: requested_id,
            },
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSLobbyData,
                    Some(job_id),
                    lobby_data(other_id, 1),
                ),
            )
            .await
            .expect("lobby data must be handled");

        assert!(handler.get_lobby(APP_ID, other_id).is_none());
        assert!(client.get_callback().is_none());
        assert_eq!(
            handler.pending_lobby_requests.len(),
            1,
            "the request is still pending"
        );
    }

    fn lobby_list_response(count: usize) -> CMsgClientMmsGetLobbyListResponse {
        CMsgClientMmsGetLobbyListResponse {
            app_id: Some(APP_ID),
            lobbies: (0..count)
                .map(|index| c_msg_client_mms_get_lobby_list_response::Lobby {
                    steam_id: Some(index as u64 + 1),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn unsolicited_lobby_list_response_is_ignored() {
        let (client, handler) = handler_and_client();

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSGetLobbyListResponse,
                    None,
                    lobby_list_response(10),
                ),
            )
            .await
            .expect("lobby list response must be handled");

        assert!(handler.get_lobby(APP_ID, SteamID::from_id(1)).is_none());
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn requested_lobby_list_response_is_accepted_and_capped() {
        let (client, handler) = handler_and_client();
        let job_id = JobID::from_value(79);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyList {
                app_id: APP_ID,
                max_lobbies: -1,
            },
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSGetLobbyListResponse,
                    Some(job_id),
                    lobby_list_response(MAX_LOBBIES_PER_RESPONSE + 100),
                ),
            )
            .await
            .expect("lobby list response must be handled");

        let callback = client
            .get_callback()
            .expect("a GetLobbyListCallback is posted for a requested list");
        let callback = callback
            .as_any()
            .downcast_ref::<GetLobbyListCallback>()
            .expect("the callback is a GetLobbyListCallback");
        assert_eq!(callback.lobbies().len(), MAX_LOBBIES_PER_RESPONSE);

        assert!(handler.get_lobby(APP_ID, SteamID::from_id(1)).is_some());
        assert!(handler
            .get_lobby(APP_ID, SteamID::from_id(MAX_LOBBIES_PER_RESPONSE as u64))
            .is_some());
        assert!(handler
            .get_lobby(
                APP_ID,
                SteamID::from_id(MAX_LOBBIES_PER_RESPONSE as u64 + 1)
            )
            .is_none());
    }

    fn test_member(index: u64, name: &str) -> Member {
        Member::new(SteamID::from_id(76561197960265728 + index), name, None)
    }

    fn cached_lobby(lobby_id: SteamID, members: Vec<Member>, max_members: i32) -> Lobby {
        Lobby::new(
            lobby_id,
            ELobbyType::Private,
            0,
            Some(SteamID::from_id(1)),
            None,
            max_members,
            members.len() as i32,
            Some(members),
            None,
            None,
        )
    }

    fn join_response(
        lobby_id: SteamID,
        members: usize,
        persona_name: &str,
    ) -> CMsgClientMmsJoinLobbyResponse {
        CMsgClientMmsJoinLobbyResponse {
            app_id: Some(APP_ID),
            steam_id_lobby: Some(lobby_id.convert_to_u64()),
            chat_room_enter_response: Some(EChatRoomEnterResponse::Success.value()),
            max_members: Some(MAX_LOBBY_MEMBERS as i32),
            lobby_type: Some(ELobbyType::Private.value()),
            steam_id_owner: Some(1),
            members: (0..members)
                .map(|index| c_msg_client_mms_join_lobby_response::Member {
                    steam_id: Some(76561197960265728 + index as u64),
                    persona_name: Some(persona_name.to_string()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn user_joined(
        lobby_id: SteamID,
        user: u64,
        persona_name: &str,
    ) -> CMsgClientMmsUserJoinedLobby {
        CMsgClientMmsUserJoinedLobby {
            app_id: Some(APP_ID),
            steam_id_lobby: Some(lobby_id.convert_to_u64()),
            steam_id_user: Some(76561197960265728 + user),
            persona_name: Some(persona_name.to_string()),
        }
    }

    fn leave_response(lobby_id: SteamID) -> CMsgClientMmsLeaveLobbyResponse {
        CMsgClientMmsLeaveLobbyResponse {
            app_id: Some(APP_ID),
            steam_id_lobby: Some(lobby_id.convert_to_u64()),
            eresult: Some(EResult::OK.value()),
        }
    }

    #[tokio::test]
    async fn unsolicited_join_lobby_response_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(10);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSJoinLobbyResponse,
                    None,
                    join_response(lobby_id, 3, "member"),
                ),
            )
            .await
            .expect("join lobby response must be handled");

        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(client.get_callback().is_none());
        assert!(handler.pending_lobby_requests.is_empty());
    }

    #[tokio::test]
    async fn join_lobby_response_for_another_pending_request_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(11);
        let job_id = JobID::from_value(80);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSJoinLobbyResponse,
                    Some(job_id),
                    join_response(lobby_id, 3, "member"),
                ),
            )
            .await
            .expect("join lobby response must be handled");

        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(client.get_callback().is_none());
        assert_eq!(handler.pending_lobby_requests.len(), 1);
    }

    #[tokio::test]
    async fn requested_join_lobby_response_is_capped_and_truncated() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(12);
        let job_id = JobID::from_value(81);
        let long_name = "n".repeat(MAX_PERSONA_NAME_LEN * 2);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::JoinLobby {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSJoinLobbyResponse,
                    Some(job_id),
                    join_response(lobby_id, MAX_LOBBY_MEMBERS + 10, &long_name),
                ),
            )
            .await
            .expect("join lobby response must be handled");

        assert!(handler.pending_lobby_requests.is_empty());

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the requested lobby is cached");
        assert_eq!(lobby.members().len(), MAX_LOBBY_MEMBERS);
        assert!(lobby
            .members()
            .iter()
            .all(|member| member.persona_name().len() == MAX_PERSONA_NAME_LEN));

        let callback = client
            .get_callback()
            .expect("a JoinLobbyCallback is posted for a requested join");
        let callback = callback
            .as_any()
            .downcast_ref::<JoinLobbyCallback>()
            .expect("the callback is a JoinLobbyCallback");
        assert_eq!(callback.app_id(), APP_ID);
        assert_eq!(
            callback.chat_room_enter_response().value(),
            EChatRoomEnterResponse::Success.value()
        );
        let callback_lobby = callback.lobby().expect("the join succeeded");
        assert_eq!(callback_lobby.members().len(), MAX_LOBBY_MEMBERS);
        assert!(callback_lobby
            .members()
            .iter()
            .all(|member| member.persona_name().len() <= MAX_PERSONA_NAME_LEN));
    }

    #[tokio::test]
    async fn join_lobby_response_uses_requested_ids_not_peer_supplied_ids() {
        let (client, handler) = handler_and_client();
        let requested_lobby_id = SteamID::from_id(14);
        let other_lobby_id = SteamID::from_id(15);
        let attacker_app_id = 9999;
        let job_id = JobID::from_value(83);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::JoinLobby {
                app_id: APP_ID,
                lobby_steam_id: requested_lobby_id,
            },
        );

        let mut response = join_response(other_lobby_id, 2, "member");
        response.app_id = Some(attacker_app_id);

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSJoinLobbyResponse, Some(job_id), response),
            )
            .await
            .expect("join lobby response must be handled");

        assert!(handler.pending_lobby_requests.is_empty());
        assert!(
            handler.get_lobby(attacker_app_id, other_lobby_id).is_none(),
            "the peer-supplied ids must not create cache entries"
        );
        assert!(handler.get_lobby(APP_ID, other_lobby_id).is_none());

        let lobby = handler
            .get_lobby(APP_ID, requested_lobby_id)
            .expect("the lobby is cached under the requested ids");
        assert_eq!(lobby.steam_id(), requested_lobby_id);

        let callback = client
            .get_callback()
            .expect("a JoinLobbyCallback is posted for a requested join");
        let callback = callback
            .as_any()
            .downcast_ref::<JoinLobbyCallback>()
            .expect("the callback is a JoinLobbyCallback");
        assert_eq!(callback.app_id(), APP_ID);
        let callback_lobby = callback.lobby().expect("the join succeeded");
        assert_eq!(callback_lobby.steam_id(), requested_lobby_id);
    }

    #[tokio::test]
    async fn failed_join_lobby_response_without_ids_completes_the_request() {
        let (client, handler) = handler_and_client();
        let requested_lobby_id = SteamID::from_id(16);
        let job_id = JobID::from_value(84);

        let job = client.job_manager().start_job::<JoinLobbyCallback>(job_id);
        let task = job.to_task();

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::JoinLobby {
                app_id: APP_ID,
                lobby_steam_id: requested_lobby_id,
            },
        );

        let response = CMsgClientMmsJoinLobbyResponse {
            chat_room_enter_response: Some(EChatRoomEnterResponse::Error.value()),
            ..Default::default()
        };

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSJoinLobbyResponse, Some(job_id), response),
            )
            .await
            .expect("join lobby response must be handled");

        assert!(handler.pending_lobby_requests.is_empty());
        assert!(handler.get_lobby(APP_ID, requested_lobby_id).is_none());

        let callback = task
            .wait()
            .await
            .expect("a failed join without ids still completes its job");
        assert_eq!(callback.app_id(), APP_ID);
        assert_eq!(
            callback.chat_room_enter_response().value(),
            EChatRoomEnterResponse::Error.value()
        );
        assert!(callback.lobby().is_none());
    }

    #[tokio::test]
    async fn join_lobby_cleans_up_pending_request_when_send_fails() {
        let (client, handler) = handler_and_client();
        let friends = client
            .get_handler::<SteamFriends>()
            .expect("SteamFriends is registered by default");
        let _ = friends.set_persona_name("local");
        let lobby_id = SteamID::from_id(13);

        let result = handler.join_lobby(APP_ID, lobby_id).await;

        assert!(result.is_err());
        assert!(handler.pending_lobby_requests.is_empty());
    }

    #[tokio::test]
    async fn user_joined_lobby_truncates_persona_name() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(20);
        let long_name = "n".repeat(MAX_PERSONA_NAME_LEN * 2);

        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(lobby_id, vec![test_member(0, "owner")], 0),
        );
        handler.joined_lobbies.insert(lobby_id, APP_ID);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, 1, &long_name),
                ),
            )
            .await
            .expect("user joined must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is cached");
        assert_eq!(lobby.members().len(), 2);
        assert_eq!(
            lobby.members()[1].persona_name().len(),
            MAX_PERSONA_NAME_LEN
        );

        let callback = client
            .get_callback()
            .expect("a UserJoinedLobbyCallback is posted");
        let callback = callback
            .as_any()
            .downcast_ref::<UserJoinedLobbyCallback>()
            .expect("the callback is a UserJoinedLobbyCallback");
        assert_eq!(callback.user().persona_name().len(), MAX_PERSONA_NAME_LEN);
    }

    #[tokio::test]
    async fn user_joined_lobby_beyond_member_cap_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(21);
        let members = (0..MAX_LOBBY_MEMBERS as u64)
            .map(|index| test_member(index, "member"))
            .collect();

        handler
            .lobby_cache
            .cache_lobby(APP_ID, cached_lobby(lobby_id, members, 0));
        handler.joined_lobbies.insert(lobby_id, APP_ID);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, MAX_LOBBY_MEMBERS as u64, "late"),
                ),
            )
            .await
            .expect("user joined must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is cached");
        assert_eq!(lobby.members().len(), MAX_LOBBY_MEMBERS);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn user_joined_lobby_respects_lobby_max_members() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(22);

        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(
                lobby_id,
                vec![test_member(0, "owner"), test_member(1, "member")],
                2,
            ),
        );
        handler.joined_lobbies.insert(lobby_id, APP_ID);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, 2, "extra"),
                ),
            )
            .await
            .expect("user joined must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is cached");
        assert_eq!(lobby.members().len(), 2);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn duplicate_user_join_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(23);

        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(lobby_id, vec![test_member(0, "owner")], 0),
        );
        handler.joined_lobbies.insert(lobby_id, APP_ID);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, 1, "first"),
                ),
            )
            .await
            .expect("user joined must be handled");
        assert!(client.get_callback().is_some());

        for user in [0, 1] {
            handler
                .handle_msg(
                    &client,
                    &proto_packet(
                        EMsg::ClientMMSUserJoinedLobby,
                        None,
                        user_joined(lobby_id, user, "duplicate"),
                    ),
                )
                .await
                .expect("duplicate user joined must be handled");
        }

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is cached");
        assert_eq!(lobby.members().len(), 2);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn user_joined_lobby_for_unknown_lobby_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(24);

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, 1, "member"),
                ),
            )
            .await
            .expect("user joined must be handled");

        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn unsolicited_leave_lobby_response_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(30);

        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(
                lobby_id,
                vec![test_member(0, "owner"), test_member(1, "member")],
                0,
            ),
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSLeaveLobbyResponse,
                    None,
                    leave_response(lobby_id),
                ),
            )
            .await
            .expect("leave lobby response must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is still cached");
        assert_eq!(lobby.members().len(), 2);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn requested_leave_lobby_response_clears_members_and_posts_callback() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(31);
        let job_id = JobID::from_value(82);

        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(
                lobby_id,
                vec![test_member(0, "owner"), test_member(1, "member")],
                0,
            ),
        );
        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::LeaveLobby {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSLeaveLobbyResponse,
                    Some(job_id),
                    leave_response(lobby_id),
                ),
            )
            .await
            .expect("leave lobby response must be handled");

        assert!(handler.pending_lobby_requests.is_empty());
        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby stays cached without members");
        assert!(lobby.members().is_empty());

        let callback = client
            .get_callback()
            .expect("a LeaveLobbyCallback is posted for a requested leave");
        let callback = callback
            .as_any()
            .downcast_ref::<LeaveLobbyCallback>()
            .expect("the callback is a LeaveLobbyCallback");
        assert_eq!(callback.app_id(), APP_ID);
        assert_eq!(callback.lobby_steam_id(), lobby_id);
        assert_eq!(callback.result().value(), EResult::OK.value());
    }

    #[tokio::test]
    async fn leave_lobby_cleans_up_pending_request_when_send_fails() {
        let (_client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(32);

        let result = handler.leave_lobby(APP_ID, lobby_id).await;

        assert!(result.is_err());
        assert!(handler.pending_lobby_requests.is_empty());
    }

    fn user_left(lobby_id: SteamID, user: u64) -> CMsgClientMmsUserLeftLobby {
        CMsgClientMmsUserLeftLobby {
            app_id: Some(APP_ID),
            steam_id_lobby: Some(lobby_id.convert_to_u64()),
            steam_id_user: Some(76561197960265728 + user),
            persona_name: Some("member".to_string()),
        }
    }

    /// Feeds a successful join response for `lobby_id` through the handler.
    async fn join_lobby_for_test(
        client: &Arc<SteamClient>,
        handler: &SteamMatchmaking,
        job_id: JobID,
        lobby_id: SteamID,
        members: usize,
    ) {
        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::JoinLobby {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        handler
            .handle_msg(
                client,
                &proto_packet(
                    EMsg::ClientMMSJoinLobbyResponse,
                    Some(job_id),
                    join_response(lobby_id, members, "member"),
                ),
            )
            .await
            .expect("the requested join response must be handled");
    }

    #[tokio::test]
    async fn unsolicited_user_joined_lobby_for_cached_lobby_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(40);

        // Known from a lobby list or lobby data, but the local user never
        // joined it: the CM must not be able to forge members.
        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(lobby_id, vec![test_member(0, "owner")], 0),
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, 1, "forged"),
                ),
            )
            .await
            .expect("user joined must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is cached");
        assert_eq!(lobby.members().len(), 1);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn unsolicited_user_left_lobby_for_cached_lobby_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(41);

        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(
                lobby_id,
                vec![test_member(0, "owner"), test_member(1, "member")],
                0,
            ),
        );

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSUserLeftLobby, None, user_left(lobby_id, 0)),
            )
            .await
            .expect("user left must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is cached");
        assert_eq!(lobby.members().len(), 2);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn joined_lobby_membership_updates_use_the_tracked_app_id() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(42);
        join_lobby_for_test(&client, &handler, JobID::from_value(90), lobby_id, 1).await;
        assert!(client.get_callback().is_some(), "the join callback");
        assert!(handler.joined_lobbies.contains_key(&lobby_id));

        // The body claims another app id; the tracked membership wins.
        let mut forged_app = user_joined(lobby_id, 1, "guest");
        forged_app.app_id = Some(9999);
        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSUserJoinedLobby, None, forged_app),
            )
            .await
            .expect("user joined must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the joined lobby is cached");
        assert_eq!(lobby.members().len(), 2);
        assert!(handler.get_lobby(9999, lobby_id).is_none());

        let callback = client
            .get_callback()
            .expect("a UserJoinedLobbyCallback is posted");
        let callback = callback
            .as_any()
            .downcast_ref::<UserJoinedLobbyCallback>()
            .expect("the callback is a UserJoinedLobbyCallback");
        assert_eq!(callback.app_id(), APP_ID);

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSUserLeftLobby, None, user_left(lobby_id, 1)),
            )
            .await
            .expect("user left must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the joined lobby is cached");
        assert_eq!(lobby.members().len(), 1);

        let callback = client
            .get_callback()
            .expect("a UserLeftLobbyCallback is posted");
        let callback = callback
            .as_any()
            .downcast_ref::<UserLeftLobbyCallback>()
            .expect("the callback is a UserLeftLobbyCallback");
        assert_eq!(callback.app_id(), APP_ID);
    }

    #[tokio::test]
    async fn leave_lobby_response_drops_joined_membership() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(43);
        join_lobby_for_test(&client, &handler, JobID::from_value(91), lobby_id, 2).await;
        assert!(client.get_callback().is_some(), "the join callback");

        let job_id = JobID::from_value(92);
        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::LeaveLobby {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );
        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSLeaveLobbyResponse,
                    Some(job_id),
                    leave_response(lobby_id),
                ),
            )
            .await
            .expect("leave lobby response must be handled");
        assert!(client.get_callback().is_some(), "the leave callback");
        assert!(!handler.joined_lobbies.contains_key(&lobby_id));

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, 5, "late"),
                ),
            )
            .await
            .expect("user joined must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby stays cached");
        assert_eq!(lobby.members().len(), 0);
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn clear_lobby_cache_drops_joined_memberships() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(44);
        join_lobby_for_test(&client, &handler, JobID::from_value(93), lobby_id, 1).await;
        let _ = client.get_callback();
        assert!(handler.joined_lobbies.contains_key(&lobby_id));

        handler.clear_lobby_cache();
        assert!(handler.joined_lobbies.is_empty());
        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
    }

    #[tokio::test]
    async fn log_off_drops_joined_memberships() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(45);
        join_lobby_for_test(&client, &handler, JobID::from_value(94), lobby_id, 1).await;
        assert!(handler.joined_lobbies.contains_key(&lobby_id));

        let packet = PacketClientMsgProtobuf::new(
            EMsg::ClientLoggedOff,
            ClientMsgProtobuf::<steamkit_protos::steam::CMsgClientLoggedOff>::new(
                EMsg::ClientLoggedOff,
            )
            .serialize(),
        )
        .expect("the logged off message must serialize into a packet");
        handler
            .handle_msg(&client, &packet)
            .await
            .expect("log off must be handled");

        assert!(handler.joined_lobbies.is_empty());
    }

    #[tokio::test]
    async fn created_lobby_tracks_membership_for_updates() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(46);
        let job_id = JobID::from_value(95);

        handler.lobby_manipulation_requests.insert(
            job_id,
            LobbyManipulationRequest::CreateLobby(CMsgClientMmsCreateLobby {
                app_id: Some(APP_ID),
                lobby_type: Some(ELobbyType::Private.value()),
                max_members: Some(4),
                lobby_flags: Some(0),
                persona_name_owner: Some("owner".to_string()),
                ..Default::default()
            }),
        );

        let response = CMsgClientMmsCreateLobbyResponse {
            app_id: Some(APP_ID),
            eresult: Some(EResult::OK.value()),
            steam_id_lobby: Some(lobby_id.convert_to_u64()),
        };
        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSCreateLobbyResponse, Some(job_id), response),
            )
            .await
            .expect("create lobby response must be handled");
        assert!(client.get_callback().is_some(), "the create callback");
        assert!(handler.joined_lobbies.contains_key(&lobby_id));

        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSUserJoinedLobby,
                    None,
                    user_joined(lobby_id, 1, "guest"),
                ),
            )
            .await
            .expect("user joined must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the created lobby is cached");
        assert_eq!(lobby.members().len(), 2);
    }

    #[tokio::test]
    async fn lobby_membership_churn_is_bounded_and_linear() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(47);
        join_lobby_for_test(&client, &handler, JobID::from_value(96), lobby_id, 1).await;
        let _ = client.get_callback();

        let start = std::time::Instant::now();
        for user in 1..MAX_LOBBY_MEMBERS as u64 {
            handler
                .handle_msg(
                    &client,
                    &proto_packet(
                        EMsg::ClientMMSUserJoinedLobby,
                        None,
                        user_joined(lobby_id, user, "member"),
                    ),
                )
                .await
                .expect("user joined must be handled");
        }
        // Further joins beyond the cap are refused without rebuilding anything.
        for user in 0..100u64 {
            handler
                .handle_msg(
                    &client,
                    &proto_packet(
                        EMsg::ClientMMSUserJoinedLobby,
                        None,
                        user_joined(lobby_id, MAX_LOBBY_MEMBERS as u64 + user, "late"),
                    ),
                )
                .await
                .expect("user joined must be handled");
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "membership churn must be linear, took {elapsed:?}"
        );
        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the joined lobby is cached");
        assert_eq!(lobby.members().len(), MAX_LOBBY_MEMBERS);
    }

    fn metadata_pair(name: &str, value: &str) -> MmsKeyValuePair {
        MmsKeyValuePair {
            name: Some(name.to_string()),
            value: Some(value.to_string()),
        }
    }

    #[tokio::test]
    async fn requested_lobby_data_caches_small_metadata() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(50);
        let job_id = JobID::from_value(100);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        let mut data = lobby_data(lobby_id, 1);
        data.metadata = vec![metadata_pair("map", "de_dust2")];

        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSLobbyData, Some(job_id), data),
            )
            .await
            .expect("lobby data must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the requested lobby is cached");
        assert_eq!(
            lobby.metadata().get("map").map(String::as_str),
            Some("de_dust2")
        );
        assert_eq!(lobby.members().len(), 1);
    }

    #[tokio::test]
    async fn oversized_lobby_metadata_is_rejected() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(51);
        let job_id = JobID::from_value(101);
        let max_metadata = super::super::lobby::MAX_METADATA_BYTES;

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        let mut data = lobby_data(lobby_id, 1);
        data.metadata = vec![metadata_pair("big", &"v".repeat(max_metadata + 1))];

        let result = handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSLobbyData, Some(job_id), data),
            )
            .await;

        assert!(result.is_err());
        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn oversized_lobby_metadata_buffer_is_rejected() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(52);
        let job_id = JobID::from_value(102);
        let max_metadata = super::super::lobby::MAX_METADATA_BYTES;

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        let mut data = lobby_data(lobby_id, 1);
        data.metadata_kv = Some(vec![0u8; max_metadata + 1]);

        let result = handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSLobbyData, Some(job_id), data),
            )
            .await;

        assert!(result.is_err());
        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn member_metadata_over_message_budget_is_rejected() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(53);
        let job_id = JobID::from_value(103);
        let value = "v".repeat(super::super::lobby::MAX_METADATA_BYTES - 1);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyData {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        // Each member is within the per-member cap, but 17 of them exceed the
        // per-message budget.
        let mut data = lobby_data(lobby_id, 0);
        data.members = (0..17u64)
            .map(|index| c_msg_client_mms_lobby_data::Member {
                steam_id: Some(76561197960265728 + index),
                persona_name: Some("member".to_string()),
                metadata: vec![metadata_pair("k", &value)],
                ..Default::default()
            })
            .collect();

        let result = handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSLobbyData, Some(job_id), data),
            )
            .await;

        assert!(result.is_err());
        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn join_lobby_member_metadata_over_message_budget_is_rejected() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(54);
        let job_id = JobID::from_value(104);
        let value = "v".repeat(super::super::lobby::MAX_METADATA_BYTES - 1);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::JoinLobby {
                app_id: APP_ID,
                lobby_steam_id: lobby_id,
            },
        );

        let mut response = join_response(lobby_id, 0, "member");
        response.members = (0..17u64)
            .map(|index| c_msg_client_mms_join_lobby_response::Member {
                steam_id: Some(76561197960265728 + index),
                persona_name: Some("member".to_string()),
                metadata: vec![metadata_pair("k", &value)],
                ..Default::default()
            })
            .collect();

        let result = handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSJoinLobbyResponse, Some(job_id), response),
            )
            .await;

        assert!(result.is_err());
        assert!(handler.get_lobby(APP_ID, lobby_id).is_none());
        assert!(!handler.joined_lobbies.contains_key(&lobby_id));
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn lobby_list_metadata_over_message_budget_is_rejected() {
        let (client, handler) = handler_and_client();
        let job_id = JobID::from_value(105);
        let value = "v".repeat(super::super::lobby::MAX_METADATA_BYTES - 1);

        handler.pending_lobby_requests.insert(
            job_id,
            PendingLobbyRequest::GetLobbyList {
                app_id: APP_ID,
                max_lobbies: -1,
            },
        );

        let response = CMsgClientMmsGetLobbyListResponse {
            app_id: Some(APP_ID),
            lobbies: (0..17u64)
                .map(|index| c_msg_client_mms_get_lobby_list_response::Lobby {
                    steam_id: Some(index + 1),
                    metadata: vec![metadata_pair("k", &value)],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };

        let result = handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSGetLobbyListResponse, Some(job_id), response),
            )
            .await;

        assert!(result.is_err());
        assert!(handler.get_lobby(APP_ID, SteamID::from_id(1)).is_none());
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn unsolicited_lobby_data_for_cached_but_unjoined_lobby_is_ignored() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(57);

        // Cached from a lobby list, but the local user never joined it.
        handler.lobby_cache.cache_lobby(
            APP_ID,
            cached_lobby(
                lobby_id,
                vec![test_member(0, "owner"), test_member(1, "member")],
                0,
            ),
        );

        let mut data = lobby_data(lobby_id, 1);
        data.members[0].persona_name = Some("forged".to_string());

        handler
            .handle_msg(&client, &proto_packet(EMsg::ClientMMSLobbyData, None, data))
            .await
            .expect("lobby data must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the lobby is still cached");
        assert_eq!(lobby.members().len(), 2);
        assert_eq!(lobby.members()[0].persona_name(), "owner");
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn unsolicited_lobby_data_for_joined_lobby_is_accepted() {
        let (client, handler) = handler_and_client();
        let lobby_id = SteamID::from_id(58);
        join_lobby_for_test(&client, &handler, JobID::from_value(106), lobby_id, 1).await;
        let _ = client.get_callback();

        // The body claims another app id and carries the updated roster; the
        // tracked membership decides the app id and makes the push legitimate.
        let mut data = lobby_data(lobby_id, 2);
        data.app_id = Some(9999);
        data.metadata = vec![metadata_pair("map", "de_dust2")];

        handler
            .handle_msg(&client, &proto_packet(EMsg::ClientMMSLobbyData, None, data))
            .await
            .expect("lobby data must be handled");

        let lobby = handler
            .get_lobby(APP_ID, lobby_id)
            .expect("the joined lobby is cached");
        assert_eq!(lobby.members().len(), 2);
        assert_eq!(
            lobby.metadata().get("map").map(String::as_str),
            Some("de_dust2")
        );
        assert!(handler.get_lobby(9999, lobby_id).is_none());

        let callback = client
            .get_callback()
            .expect("a LobbyDataCallback is posted for the joined lobby");
        let callback = callback
            .as_any()
            .downcast_ref::<LobbyDataCallback>()
            .expect("the callback is a LobbyDataCallback");
        assert_eq!(callback.app_id(), APP_ID);
    }

    #[tokio::test]
    async fn joined_lobbies_are_capped_across_join_responses() {
        let (client, handler) = handler_and_client();
        let overflow = 16usize;

        for index in 0..MAX_JOINED_LOBBIES + overflow {
            let lobby_id = SteamID::from_id(1_000 + index as u64);
            join_lobby_for_test(
                &client,
                &handler,
                JobID::from_value(1_000 + index as u64),
                lobby_id,
                1,
            )
            .await;
            let _ = client.get_callback();
        }

        assert_eq!(handler.joined_lobbies.len(), MAX_JOINED_LOBBIES);
        assert!(handler
            .joined_lobbies
            .contains_key(&SteamID::from_id(1_000)));
        let overflow_id = SteamID::from_id(1_000 + MAX_JOINED_LOBBIES as u64);
        assert!(!handler.joined_lobbies.contains_key(&overflow_id));

        // A lobby beyond the cap is not tracked, so its unsolicited lobby
        // data is not accepted as a membership update.
        handler
            .handle_msg(
                &client,
                &proto_packet(EMsg::ClientMMSLobbyData, None, lobby_data(overflow_id, 2)),
            )
            .await
            .expect("lobby data must be handled");
        assert!(client.get_callback().is_none());
    }

    #[tokio::test]
    async fn joined_lobby_cap_frees_a_slot_and_covers_create() {
        let (client, handler) = handler_and_client();

        for index in 0..MAX_JOINED_LOBBIES {
            let lobby_id = SteamID::from_id(2_000 + index as u64);
            join_lobby_for_test(
                &client,
                &handler,
                JobID::from_value(2_000 + index as u64),
                lobby_id,
                1,
            )
            .await;
            let _ = client.get_callback();
        }
        assert_eq!(handler.joined_lobbies.len(), MAX_JOINED_LOBBIES);

        let overflow_id = SteamID::from_id(3_000);
        join_lobby_for_test(&client, &handler, JobID::from_value(3_000), overflow_id, 1).await;
        let _ = client.get_callback();
        assert!(!handler.joined_lobbies.contains_key(&overflow_id));

        // Leaving a tracked lobby frees a slot for a later join.
        let first_id = SteamID::from_id(2_000);
        let leave_job = JobID::from_value(3_001);
        handler.pending_lobby_requests.insert(
            leave_job,
            PendingLobbyRequest::LeaveLobby {
                app_id: APP_ID,
                lobby_steam_id: first_id,
            },
        );
        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSLeaveLobbyResponse,
                    Some(leave_job),
                    leave_response(first_id),
                ),
            )
            .await
            .expect("leave lobby response must be handled");
        let _ = client.get_callback();
        assert!(!handler.joined_lobbies.contains_key(&first_id));

        join_lobby_for_test(&client, &handler, JobID::from_value(3_002), overflow_id, 1).await;
        let _ = client.get_callback();
        assert_eq!(handler.joined_lobbies.len(), MAX_JOINED_LOBBIES);
        assert!(handler.joined_lobbies.contains_key(&overflow_id));

        // A successful create response at the cap must not grow the set.
        let created_id = SteamID::from_id(5_000);
        let create_job = JobID::from_value(5_000);
        handler.lobby_manipulation_requests.insert(
            create_job,
            LobbyManipulationRequest::CreateLobby(CMsgClientMmsCreateLobby {
                app_id: Some(APP_ID),
                lobby_type: Some(ELobbyType::Private.value()),
                max_members: Some(4),
                lobby_flags: Some(0),
                persona_name_owner: Some("owner".to_string()),
                ..Default::default()
            }),
        );
        let response = CMsgClientMmsCreateLobbyResponse {
            app_id: Some(APP_ID),
            eresult: Some(EResult::OK.value()),
            steam_id_lobby: Some(created_id.convert_to_u64()),
        };
        handler
            .handle_msg(
                &client,
                &proto_packet(
                    EMsg::ClientMMSCreateLobbyResponse,
                    Some(create_job),
                    response,
                ),
            )
            .await
            .expect("create lobby response must be handled");
        assert_eq!(handler.joined_lobbies.len(), MAX_JOINED_LOBBIES);
        assert!(!handler.joined_lobbies.contains_key(&created_id));
        assert!(client.get_callback().is_some());
    }
}
