//! What `SteamFriends` knows about the local user, other users and clans.

use dashmap::DashMap;
use parking_lot::RwLock;

use crate::base::generated::steam_language::{
    EClanRelationship, EFriendRelationship, EPersonaState,
};
use crate::types::steam_id::SteamID;

use super::steam_friends::{truncate_str, MAX_PERSONA_NAME_LEN};

/// Cached information about a user account.
#[derive(Clone, Debug)]
pub(crate) struct User {
    /// The SteamID of the account.
    pub(crate) steam_id: SteamID,

    /// The persona name of the account, if it is known.
    pub(crate) name: Option<String>,

    /// The SHA-1 avatar hash of the account, if it is known.
    pub(crate) avatar_hash: Option<Vec<u8>>,

    /// The relationship of the account to the local user.
    pub(crate) relationship: EFriendRelationship,

    /// The persona state of the account.
    pub(crate) persona_state: EPersonaState,

    /// The raw persona state flags of the account.
    pub(crate) persona_state_flags: u32,

    /// The app ID of the game the account is playing.
    pub(crate) game_app_id: u32,

    /// The game ID of the game the account is playing.
    pub(crate) game_id: u64,

    /// The name of the game the account is playing.
    pub(crate) game_name: Option<String>,
}

impl User {
    /// Creates an empty cache entry for the given SteamID.
    pub(crate) fn new(steam_id: SteamID) -> Self {
        Self {
            steam_id,
            name: None,
            avatar_hash: None,
            relationship: EFriendRelationship::None,
            persona_state: EPersonaState::Offline,
            persona_state_flags: 0,
            game_app_id: 0,
            game_id: 0,
            game_name: None,
        }
    }
}

/// Cached information about a clan account.
#[derive(Clone, Debug)]
pub(crate) struct Clan {
    /// The SteamID of the clan.
    pub(crate) steam_id: SteamID,

    /// The name of the clan, if it is known.
    pub(crate) name: Option<String>,

    /// The SHA-1 avatar hash of the clan, if it is known.
    pub(crate) avatar_hash: Option<Vec<u8>>,

    /// The relationship of the clan to the local user.
    pub(crate) relationship: EClanRelationship,
}

impl Clan {
    /// Creates an empty cache entry for the given SteamID.
    pub(crate) fn new(steam_id: SteamID) -> Self {
        Self {
            steam_id,
            name: None,
            avatar_hash: None,
            relationship: EClanRelationship::None,
        }
    }
}

/// The accounts this client knows about.
pub(crate) struct AccountCache {
    local_user: RwLock<User>,
    users: DashMap<SteamID, User>,
    clans: DashMap<SteamID, Clan>,
}

/// The most account records kept. Steam's real limits are far lower; past
/// these, updates are applied to a temporary record and not retained, so a
/// hostile peer cannot grow the cache without bound. (A concurrent insert can
/// overshoot by the number of racing writers; the handlers are single-task.)
const MAX_CACHED_USERS: usize = 65_536;
const MAX_CACHED_CLANS: usize = 4_096;

impl AccountCache {
    /// Creates an empty cache.
    pub(crate) fn new() -> Self {
        Self {
            local_user: RwLock::new(User::new(SteamID::new())),
            users: DashMap::new(),
            clans: DashMap::new(),
        }
    }

    /// Whether the given SteamID is the local user.
    pub(crate) fn is_local_user(&self, steam_id: SteamID) -> bool {
        self.local_user.read().steam_id == steam_id
    }

    /// A snapshot of the cached local user.
    pub(crate) fn local_user(&self) -> User {
        self.local_user.read().clone()
    }

    /// Sets the persona name of the local user.
    pub(crate) fn set_local_user_name(&self, name: String) {
        let name = truncate_str(&name, MAX_PERSONA_NAME_LEN);
        self.local_user.write().name = Some(name);
    }

    /// Resets the cached local user.
    pub(crate) fn clear_local_user(&self) {
        *self.local_user.write() = User::new(SteamID::new());
    }

    /// Sets the SteamID of the local user.
    pub(crate) fn set_local_user_steam_id(&self, steam_id: SteamID) {
        self.local_user.write().steam_id = steam_id;
    }

    /// The persona state of the local user.
    pub(crate) fn local_user_persona_state(&self) -> EPersonaState {
        self.local_user.read().persona_state
    }

    /// Sets the persona state of the local user.
    pub(crate) fn set_local_user_persona_state(&self, state: EPersonaState) {
        self.local_user.write().persona_state = state;
    }

    /// A copy of the cached user; creates the entry if it's unknown.
    pub(crate) fn user(&self, steam_id: SteamID) -> User {
        if self.is_local_user(steam_id) {
            return self.local_user();
        }

        self.users
            .entry(steam_id)
            .or_insert_with(|| User::new(steam_id))
            .clone()
    }

    /// Whether a user record exists for the given SteamID (the local user
    /// counts).
    pub(crate) fn has_user(&self, steam_id: SteamID) -> bool {
        self.is_local_user(steam_id) || self.users.contains_key(&steam_id)
    }

    /// Whether a clan record exists for the given SteamID.
    pub(crate) fn has_clan(&self, steam_id: SteamID) -> bool {
        self.clans.contains_key(&steam_id)
    }

    /// Modifies the cached user; creates the entry if it's unknown.
    pub(crate) fn with_user<R>(&self, steam_id: SteamID, f: impl FnOnce(&mut User) -> R) -> R {
        if self.is_local_user(steam_id) {
            let mut local_user = self.local_user.write();
            return f(&mut local_user);
        }

        if let Some(mut entry) = self.users.get_mut(&steam_id) {
            return f(entry.value_mut());
        }

        if self.users.len() >= MAX_CACHED_USERS {
            let mut user = User::new(steam_id);
            return f(&mut user);
        }

        let mut entry = self
            .users
            .entry(steam_id)
            .or_insert_with(|| User::new(steam_id));
        f(entry.value_mut())
    }

    /// A copy of the cached clan; creates the entry if it's unknown.
    pub(crate) fn clan(&self, steam_id: SteamID) -> Clan {
        self.clans
            .entry(steam_id)
            .or_insert_with(|| Clan::new(steam_id))
            .clone()
    }

    /// Modifies the cached clan; creates the entry if it's unknown.
    pub(crate) fn with_clan<R>(&self, steam_id: SteamID, f: impl FnOnce(&mut Clan) -> R) -> R {
        if let Some(mut entry) = self.clans.get_mut(&steam_id) {
            return f(entry.value_mut());
        }

        if self.clans.len() >= MAX_CACHED_CLANS {
            let mut clan = Clan::new(steam_id);
            return f(&mut clan);
        }

        let mut entry = self
            .clans
            .entry(steam_id)
            .or_insert_with(|| Clan::new(steam_id));
        f(entry.value_mut())
    }
}
