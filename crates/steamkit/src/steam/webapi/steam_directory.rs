//! Loading CM servers from the Steam Directory Web API.

use tokio_util::sync::CancellationToken;

use crate::error::SteamError;
use crate::networking::steam3::protocol_type::ProtocolTypes;
use crate::steam::discovery::server_record::ServerRecord;
use crate::steam::steam_client::configuration::steam_configuration::SteamConfiguration;

use super::steam_configuration_web_api_extensions::get_async_web_api_interface;
use super::web_api::{web_api_args, AsyncInterface, WebApiArgument, WebApiValue};

/// Loads CM servers from the Steam Directory Web API.
pub struct SteamDirectory;

impl SteamDirectory {
    /// Loads a list of CM servers.
    pub async fn load(configuration: &SteamConfiguration) -> Result<Vec<ServerRecord>, SteamError> {
        Self::load_core(configuration, None, CancellationToken::new()).await
    }

    /// Loads a list of CM servers, cancellable.
    pub async fn load_with_cancellation(
        configuration: &SteamConfiguration,
        cancellation: CancellationToken,
    ) -> Result<Vec<ServerRecord>, SteamError> {
        Self::load_core(configuration, None, cancellation).await
    }

    /// Loads a list of CM servers. `max_num_servers` caps the result; the API
    /// usually returns that many per server type (socket and WebSocket).
    pub async fn load_with_max_num_servers(
        configuration: &SteamConfiguration,
        max_num_servers: i32,
        cancellation: CancellationToken,
    ) -> Result<Vec<ServerRecord>, SteamError> {
        Self::load_core(configuration, Some(max_num_servers), cancellation).await
    }

    /// The actual query.
    async fn load_core(
        configuration: &SteamConfiguration,
        max_num_servers: Option<i32>,
        cancellation: CancellationToken,
    ) -> Result<Vec<ServerRecord>, SteamError> {
        let directory = get_async_web_api_interface(configuration, "ISteamDirectory");

        Self::load_with_interface(
            &directory,
            configuration.cell_id(),
            max_num_servers,
            configuration.protocol_types(),
            cancellation,
        )
        .await
    }

    /// Loads a list of CM servers through an already prepared Steam Directory
    /// interface. The discovery module reuses this part.
    pub async fn load_with_interface(
        directory: &AsyncInterface,
        cell_id: u32,
        max_num_servers: Option<i32>,
        protocol_types: ProtocolTypes,
        cancellation: CancellationToken,
    ) -> Result<Vec<ServerRecord>, SteamError> {
        let mut args = web_api_args([("cellid", WebApiValue::Text(cell_id.to_string()))]);

        if let Some(max_num_servers) = max_num_servers {
            args.push(WebApiArgument::new(
                "maxcount",
                WebApiValue::Text(max_num_servers.to_string()),
            ));
        }

        if !protocol_types.has(ProtocolTypes::WEB_SOCKET) {
            args.push(WebApiArgument::new(
                "cmtype",
                WebApiValue::Text("netfilter".to_string()),
            ));
        }

        if cancellation.is_cancelled() {
            return Err(SteamError::Cancelled);
        }

        let response = directory
            .call_with_method(reqwest::Method::GET, "GetCMListForConnect", 1, &args)
            .await?;

        if cancellation.is_cancelled() {
            return Err(SteamError::Cancelled);
        }

        if !response.get("success").as_boolean(false) {
            let message = response.get("message").as_string().unwrap_or("unknown");

            return Err(SteamError::Other(format!(
                "Steam Web API returned failure - {message}"
            )));
        }

        let socket_list = response.get("serverlist");
        let mut server_records = Vec::with_capacity(socket_list.children().len());

        for child in socket_list.children() {
            let Some(endpoint) = child.get("endpoint").value() else {
                continue;
            };

            if let Some(record) =
                create_directory_record(child.get("type").value(), endpoint, protocol_types)?
            {
                server_records.push(record);
            }
        }

        Ok(server_records)
    }
}

/// Builds one record from a Steam Directory entry.
///
/// The entry comes from an untrusted directory response. When the
/// configuration allows the TLS WebSocket transport, the entry's type may not
/// remove it: a `netfilter`-labelled entry keeps the WebSocket bit so a
/// hostile response cannot downgrade the whole list to the unauthenticated
/// TCP envelope channel.
fn create_directory_record(
    entry_type: Option<&str>,
    endpoint: &str,
    protocol_types: ProtocolTypes,
) -> Result<Option<ServerRecord>, SteamError> {
    let record = match entry_type {
        Some("websockets") => ServerRecord::create_web_socket_server(endpoint)?,
        Some("netfilter") => ServerRecord::create_dns_socket_server(endpoint)?,
        // There's also a "china" type (WebSockets); we skip it.
        _ => return Ok(None),
    };

    let protocols = if protocol_types.has(ProtocolTypes::WEB_SOCKET) {
        record.protocol_types() | ProtocolTypes::WEB_SOCKET
    } else {
        record.protocol_types()
    };

    Ok(Some(ServerRecord::new(
        record.endpoint().clone(),
        protocols,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_entries_advertise_websocket() {
        let record = create_directory_record(
            Some("websockets"),
            "cmp1.steamserver.net:443",
            ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET,
        )
        .expect("the entry is valid")
        .expect("the entry is kept");

        assert_eq!(ProtocolTypes::WEB_SOCKET, record.protocol_types());
    }

    #[test]
    fn netfilter_entries_keep_websocket_when_configured() {
        let record = create_directory_record(
            Some("netfilter"),
            "ext1.steamserver.net:27017",
            ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET,
        )
        .expect("the entry is valid")
        .expect("the entry is kept");

        assert!(record.protocol_types().has(ProtocolTypes::WEB_SOCKET));
        assert!(record.protocol_types().has(ProtocolTypes::TCP));
        assert!(record.protocol_types().has(ProtocolTypes::UDP));
    }

    #[test]
    fn netfilter_entries_stay_tcp_udp_when_websocket_is_disabled() {
        let record = create_directory_record(
            Some("netfilter"),
            "ext1.steamserver.net:27017",
            ProtocolTypes::TCP,
        )
        .expect("the entry is valid")
        .expect("the entry is kept");

        assert_eq!(
            ProtocolTypes::TCP | ProtocolTypes::UDP,
            record.protocol_types()
        );
    }

    #[test]
    fn unknown_entry_types_are_skipped() {
        let record = create_directory_record(
            Some("china"),
            "cmp1.steamserver.net:443",
            ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET,
        )
        .expect("an unknown type is not an error");

        assert!(record.is_none());
    }

    #[test]
    fn invalid_endpoints_are_rejected() {
        let result = create_directory_record(
            Some("netfilter"),
            "evil.example/path:27017",
            ProtocolTypes::TCP | ProtocolTypes::WEB_SOCKET,
        );

        assert!(matches!(result, Err(SteamError::InvalidArgument(_))));
    }
}
