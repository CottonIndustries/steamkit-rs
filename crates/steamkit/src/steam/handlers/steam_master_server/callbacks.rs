//! Callbacks posted by [`SteamMasterServer`](super::steam_master_server::SteamMasterServer).

use std::any::Any;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use steamkit_protos::steam::{
    c_msg_gms_client_server_query_response, CMsgGmsClientServerQueryResponse,
};

use crate::base::client_msg::ClientMsgProtobuf;
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamResult;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::types::job_id::JobID;
use crate::util::net_helpers::NetHelpers;

/// The most servers a query callback keeps from one response. Callers can ask
/// for any `max_servers`; this is far above a normal query result while
/// keeping the retained list bounded.
const MAX_QUERY_SERVERS: usize = 4096;

/// The response to
/// [`SteamMasterServer::server_query`](crate::steam::handlers::steam_master_server::steam_master_server::SteamMasterServer::server_query).
#[derive(Clone, Debug)]
pub struct QueryCallback {
    job_id: JobID,
    servers: Vec<Server>,
}

/// One server from a master server query.
#[derive(Clone, Debug)]
pub struct Server {
    end_point: SocketAddr,
    authed_players: u32,
}

impl Server {
    /// Builds the server from its protobuf form.
    fn from_server(server: &c_msg_gms_client_server_query_response::Server) -> Self {
        // Steam doesn't always send an address; use the unspecified address
        // rather than dropping the entry.
        let ip = server
            .server_ip
            .as_ref()
            .and_then(|ip| NetHelpers::get_ip_address_from_msg(ip))
            .unwrap_or_else(|| IpAddr::V4(Ipv4Addr::UNSPECIFIED));

        let port = u16::try_from(server.query_port.unwrap_or_default()).unwrap_or(0);

        Self {
            end_point: SocketAddr::new(ip, port),
            authed_players: server.auth_players.unwrap_or_default(),
        }
    }

    /// The server's address and port.
    pub fn end_point(&self) -> SocketAddr {
        self.end_point
    }

    /// The number of Steam authenticated players on this server.
    pub fn authed_players(&self) -> u32 {
        self.authed_players
    }
}

impl QueryCallback {
    /// Builds the callback from a `GMSClientServerQueryResponse`.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let query_response =
            ClientMsgProtobuf::<CMsgGmsClientServerQueryResponse>::from_packet(packet_msg)?;

        let servers = query_response
            .body
            .servers
            .iter()
            .take(MAX_QUERY_SERVERS)
            .map(Server::from_server)
            .collect();

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            servers,
        })
    }

    /// The list of servers.
    pub fn servers(&self) -> &[Server] {
        &self.servers
    }
}

impl CallbackMsg for QueryCallback {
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
    use crate::base::packet_base::PacketClientMsgProtobuf;

    fn proto_packet(
        e_msg: EMsg,
        body: CMsgGmsClientServerQueryResponse,
    ) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgGmsClientServerQueryResponse>::new(e_msg);
        message.set_body(body);
        PacketClientMsgProtobuf::new(e_msg, message.serialize())
            .expect("the crafted message serializes to a valid packet")
    }

    fn server(authed_players: u32) -> c_msg_gms_client_server_query_response::Server {
        c_msg_gms_client_server_query_response::Server {
            query_port: Some(27015),
            auth_players: Some(authed_players),
            ..Default::default()
        }
    }

    #[test]
    fn server_query_list_is_truncated_to_the_cap() {
        let body = CMsgGmsClientServerQueryResponse {
            servers: (0..(MAX_QUERY_SERVERS as u32 + 3)).map(server).collect(),
            ..Default::default()
        };
        let packet = proto_packet(EMsg::GMSClientServerQueryResponse, body);

        let callback = QueryCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(MAX_QUERY_SERVERS, callback.servers().len());
        assert_eq!(0, callback.servers()[0].authed_players());
        assert_eq!(
            MAX_QUERY_SERVERS as u32 - 1,
            callback.servers()[MAX_QUERY_SERVERS - 1].authed_players()
        );
        assert_eq!(27015, callback.servers()[0].end_point().port());
    }

    #[test]
    fn normal_server_query_list_is_unchanged() {
        let body = CMsgGmsClientServerQueryResponse {
            servers: vec![server(12), server(34)],
            ..Default::default()
        };
        let packet = proto_packet(EMsg::GMSClientServerQueryResponse, body);

        let callback = QueryCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(2, callback.servers().len());
        assert_eq!(12, callback.servers()[0].authed_players());
        assert_eq!(34, callback.servers()[1].authed_players());
        assert_eq!(27015, callback.servers()[0].end_point().port());
    }
}
