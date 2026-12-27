//! The local cache of lobbies Steam told us about, by app id and then by lobby
//! SteamID.
//!
//! The inner maps are `Arc<DashMap<..>>`s, so a lookup never holds two shard
//! locks at once.

use std::collections::HashSet;
use std::sync::Arc;

use dashmap::DashMap;

use crate::types::steam_id::SteamID;

use super::lobby::{Lobby, Member};
use super::steam_matchmaking::{truncate_str, MAX_LOBBY_MEMBERS, MAX_PERSONA_NAME_LEN};

/// The most lobbies kept per app. Far above what a real app lists; it bounds
/// what a hostile peer can retain.
const MAX_LOBBIES_PER_APP: usize = 4096;

/// A cached lobby and the SteamIDs of its members, so membership updates
/// don't scan the member list.
#[derive(Debug)]
struct CachedLobby {
    lobby: Lobby,
    member_ids: HashSet<SteamID>,
}

impl CachedLobby {
    /// Wraps a lobby and indexes its current members.
    fn new(lobby: Lobby) -> Self {
        let member_ids = lobby.members().iter().map(Member::steam_id).collect();
        Self { lobby, member_ids }
    }
}

/// The lobbies known locally.
#[derive(Debug, Default)]
pub struct LobbyCache {
    lobbies: DashMap<u32, Arc<DashMap<SteamID, CachedLobby>>>,
}

impl LobbyCache {
    /// Creates an empty cache.
    pub fn new() -> Self {
        Self {
            lobbies: DashMap::new(),
        }
    }

    /// The cached lobby, if it's known.
    pub fn get_lobby(&self, app_id: u32, lobby_steam_id: SteamID) -> Option<Lobby> {
        let app_lobbies = self.lobbies.get(&app_id)?;
        app_lobbies
            .get(&lobby_steam_id)
            .map(|cached| cached.lobby.clone())
    }

    /// Stores a lobby in the cache, unless the app already holds the maximum.
    pub fn cache_lobby(&self, app_id: u32, lobby: Lobby) {
        let app_lobbies = self.app_lobbies(app_id);

        if app_lobbies.contains_key(&lobby.steam_id()) || app_lobbies.len() < MAX_LOBBIES_PER_APP {
            app_lobbies.insert(lobby.steam_id(), CachedLobby::new(lobby));
        }
    }

    /// Adds a member to a cached lobby without cloning the lobby first.
    /// Returns `None` if the lobby isn't cached, its member list is empty, the
    /// lobby is full, or the member was already in it.
    pub(crate) fn add_cached_lobby_member(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
        member_id: SteamID,
        persona_name: &str,
    ) -> Option<Member> {
        let app_lobbies = self.lobbies.get(&app_id)?.clone();
        let mut entry = app_lobbies.get_mut(&lobby_steam_id)?;
        let cached = entry.value_mut();

        if cached.lobby.members().is_empty() {
            return None;
        }

        Self::insert_member(cached, member_id, persona_name)
    }

    /// Adds a member to a lobby. Returns `None` if the member was already in
    /// it or the lobby is full.
    pub fn add_lobby_member(
        &self,
        app_id: u32,
        lobby: &Lobby,
        member_id: SteamID,
        persona_name: &str,
    ) -> Option<Member> {
        let app_lobbies = self.app_lobbies(app_id);
        let lobby_id = lobby.steam_id();

        if let Some(mut entry) = app_lobbies.get_mut(&lobby_id) {
            return Self::insert_member(entry.value_mut(), member_id, persona_name);
        }

        let mut cached = CachedLobby::new(lobby.clone());
        let added_member = Self::insert_member(&mut cached, member_id, persona_name)?;

        if app_lobbies.len() < MAX_LOBBIES_PER_APP {
            app_lobbies.insert(lobby_id, cached);
        }

        Some(added_member)
    }

    /// Inserts a member into a cached lobby, enforcing the member cap and
    /// bounding the stored persona name.
    fn insert_member(
        cached: &mut CachedLobby,
        member_id: SteamID,
        persona_name: &str,
    ) -> Option<Member> {
        let member_count = cached.lobby.members().len();
        let max_members = cached.lobby.max_members();

        // A hostile peer drives this through ClientMMSUserJoinedLobby; bound
        // what it can retain exactly like the lobby-data path does.
        if member_count >= MAX_LOBBY_MEMBERS
            || (max_members > 0 && member_count >= max_members as usize)
        {
            return None;
        }

        if cached.member_ids.contains(&member_id) {
            return None;
        }

        let added_member = Member::new(
            member_id,
            truncate_str(persona_name, MAX_PERSONA_NAME_LEN),
            None,
        );

        cached.lobby.push_member(added_member.clone());
        cached.member_ids.insert(member_id);

        Some(added_member)
    }

    /// Removes a member from a cached lobby in place. Returns `None` if the
    /// lobby isn't cached or the member wasn't in it. When the last member
    /// leaves, the lobby is deleted, like Steam does.
    pub(crate) fn remove_cached_lobby_member(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
        member_id: SteamID,
    ) -> Option<Member> {
        let app_lobbies = self.lobbies.get(&app_id)?.clone();
        let mut entry = app_lobbies.get_mut(&lobby_steam_id)?;
        let cached = entry.value_mut();

        let removed_member = cached.lobby.remove_member(member_id)?;
        cached.member_ids.remove(&member_id);

        if !cached.lobby.members().is_empty() {
            return Some(removed_member);
        }

        // Drop the shard guard before removing the lobby from the same map.
        drop(entry);
        self.delete_lobby(app_id, lobby_steam_id);
        Some(removed_member)
    }

    /// Removes a member from a lobby. Returns `None` if the member wasn't in it.
    /// When the last member leaves, the lobby is deleted, like Steam does.
    pub fn remove_lobby_member(
        &self,
        app_id: u32,
        lobby: &Lobby,
        member_id: SteamID,
    ) -> Option<Member> {
        let removed_member = lobby
            .members()
            .iter()
            .find(|member| member.steam_id() == member_id)
            .cloned()?;

        let members: Vec<Member> = lobby
            .members()
            .iter()
            .filter(|member| member.steam_id() != removed_member.steam_id())
            .cloned()
            .collect();

        if !members.is_empty() {
            self.update_lobby_members(app_id, lobby, Some(members));
        } else {
            // Steam deletes lobbies without members.
            self.delete_lobby(app_id, lobby.steam_id());
        }

        Some(removed_member)
    }

    /// Removes every member from a lobby.
    pub fn clear_lobby_members(&self, app_id: u32, lobby_steam_id: SteamID) {
        let Some(lobby) = self.get_lobby(app_id, lobby_steam_id) else {
            return;
        };

        self.update_lobby_members_with_owner(app_id, &lobby, lobby.owner_steam_id(), None);
    }

    /// Changes the owner of a lobby.
    pub fn update_lobby_owner(
        &self,
        app_id: u32,
        lobby_steam_id: SteamID,
        owner_steam_id: SteamID,
    ) {
        let Some(lobby) = self.get_lobby(app_id, lobby_steam_id) else {
            return;
        };

        let members = lobby.members().to_vec();
        self.update_lobby_members_with_owner(app_id, &lobby, Some(owner_steam_id), Some(members));
    }

    /// Replaces the member list of a lobby, keeping its owner.
    pub fn update_lobby_members(&self, app_id: u32, lobby: &Lobby, members: Option<Vec<Member>>) {
        self.update_lobby_members_with_owner(app_id, lobby, lobby.owner_steam_id(), members);
    }

    /// Removes every cached lobby.
    pub fn clear(&self) {
        self.lobbies.clear();
    }

    /// Stores a new version of a lobby.
    fn update_lobby_members_with_owner(
        &self,
        app_id: u32,
        lobby: &Lobby,
        owner: Option<SteamID>,
        members: Option<Vec<Member>>,
    ) {
        self.cache_lobby(
            app_id,
            Lobby::new(
                lobby.steam_id(),
                lobby.lobby_type(),
                lobby.lobby_flags(),
                owner,
                Some(lobby.metadata().clone()),
                lobby.max_members(),
                lobby.num_members(),
                members,
                lobby.distance(),
                lobby.weight(),
            ),
        );
    }

    /// The lobby map of an app, created if needed.
    fn app_lobbies(&self, app_id: u32) -> Arc<DashMap<SteamID, CachedLobby>> {
        self.lobbies
            .entry(app_id)
            .or_insert_with(|| Arc::new(DashMap::new()))
            .clone()
    }

    /// Removes a lobby from the cache.
    fn delete_lobby(&self, app_id: u32, lobby_steam_id: SteamID) -> Option<Lobby> {
        let app_lobbies = self.lobbies.get(&app_id)?;
        app_lobbies
            .remove(&lobby_steam_id)
            .map(|(_, cached)| cached.lobby)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::generated::steam_language::ELobbyType;

    fn lobby(lobby_id: SteamID, members: Vec<Member>) -> Lobby {
        Lobby::new(
            lobby_id,
            ELobbyType::Private,
            0,
            Some(SteamID::from_id(1)),
            None,
            0,
            members.len() as i32,
            Some(members),
            None,
            None,
        )
    }

    #[test]
    fn add_and_remove_member_in_place() {
        let cache = LobbyCache::new();
        let lobby_id = SteamID::from_id(50);
        let owner = Member::new(SteamID::from_id(100), "owner", None);
        cache.cache_lobby(1, lobby(lobby_id, vec![owner]));

        let added = cache
            .add_cached_lobby_member(1, lobby_id, SteamID::from_id(101), "guest")
            .expect("a new member is added");
        assert_eq!(added.steam_id(), SteamID::from_id(101));
        assert_eq!(
            cache
                .get_lobby(1, lobby_id)
                .expect("cached")
                .members()
                .len(),
            2
        );

        assert!(cache
            .add_cached_lobby_member(1, lobby_id, SteamID::from_id(101), "guest")
            .is_none());

        let removed = cache
            .remove_cached_lobby_member(1, lobby_id, SteamID::from_id(101))
            .expect("the member is removed");
        assert_eq!(removed.steam_id(), SteamID::from_id(101));
        assert_eq!(
            cache
                .get_lobby(1, lobby_id)
                .expect("cached")
                .members()
                .len(),
            1
        );

        // Removing the last member deletes the lobby.
        assert!(cache
            .remove_cached_lobby_member(1, lobby_id, SteamID::from_id(100))
            .is_some());
        assert!(cache.get_lobby(1, lobby_id).is_none());
    }
}
