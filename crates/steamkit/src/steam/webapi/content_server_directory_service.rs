//! Loading content servers from the `IContentServerDirectoryService` Web API.

use steamkit_protos::steam::{
    CContentServerDirectoryGetServersForSteamPipeRequest,
    CContentServerDirectoryGetServersForSteamPipeResponse,
};
use tokio_util::sync::CancellationToken;

use crate::error::SteamError;
use crate::steam::cdn::server::{ConnectionProtocol, Server};
use crate::steam::discovery::server_record::is_valid_host;
use crate::steam::steam_client::configuration::steam_configuration::SteamConfiguration;

use super::steam_configuration_web_api_extensions::get_async_web_api_interface;

/// Loads content servers from the `IContentServerDirectoryService` Web API.
pub struct ContentServerDirectoryService;

impl ContentServerDirectoryService {
    /// Loads a list of content servers.
    pub async fn load(
        configuration: &SteamConfiguration,
    ) -> Result<Vec<Server>, SteamError> {
        Self::load_core(configuration, None, None, CancellationToken::new()).await
    }

    /// Loads a list of content servers, cancellable.
    pub async fn load_with_cancellation(
        configuration: &SteamConfiguration,
        cancellation: CancellationToken,
    ) -> Result<Vec<Server>, SteamError> {
        Self::load_core(configuration, None, None, cancellation).await
    }

    /// Loads a list of content servers; `cell_id` is the preferred cell id.
    pub async fn load_with_cell_id(
        configuration: &SteamConfiguration,
        cell_id: u32,
        cancellation: CancellationToken,
    ) -> Result<Vec<Server>, SteamError> {
        Self::load_core(configuration, Some(cell_id), None, cancellation).await
    }

    /// Loads a list of content servers. `cell_id` is the preferred cell id and
    /// `max_num_servers` caps the result.
    pub async fn load_with_cell_id_and_max_num_servers(
        configuration: &SteamConfiguration,
        cell_id: u32,
        max_num_servers: u32,
        cancellation: CancellationToken,
    ) -> Result<Vec<Server>, SteamError> {
        Self::load_core(
            configuration,
            Some(cell_id),
            Some(max_num_servers),
            cancellation,
        )
        .await
    }

    /// The actual query.
    async fn load_core(
        configuration: &SteamConfiguration,
        cell_id: Option<u32>,
        max_num_servers: Option<u32>,
        cancellation: CancellationToken,
    ) -> Result<Vec<Server>, SteamError> {
        let directory = get_async_web_api_interface(configuration, "IContentServerDirectoryService");

        let mut request = CContentServerDirectoryGetServersForSteamPipeRequest {
            cell_id: Some(cell_id.unwrap_or_else(|| configuration.cell_id())),
            ..Default::default()
        };

        if let Some(max_num_servers) = max_num_servers {
            request.max_servers = Some(max_num_servers);
        }

        if cancellation.is_cancelled() {
            return Err(SteamError::Cancelled);
        }

        let response = directory
            .call_protobuf_with_request::<
                CContentServerDirectoryGetServersForSteamPipeResponse,
                CContentServerDirectoryGetServersForSteamPipeRequest,
            >(
                reqwest::Method::GET,
                "GetServersForSteamPipe",
                &request,
                1,
                &[],
            )
            .await?;

        if cancellation.is_cancelled() {
            return Err(SteamError::Cancelled);
        }

        Ok(Self::convert_server_list(&response.body))
    }

    /// Converts the protobuf response to CDN server records.
    pub fn convert_server_list(
        response: &CContentServerDirectoryGetServersForSteamPipeResponse,
    ) -> Vec<Server> {
        let mut server_records = Vec::with_capacity(response.servers.len());

        for child in &response.servers {
            // Hosts from the directory are untrusted: a host with URL syntax
            // would let the CDN client be steered to another origin.
            if !Self::is_valid_server_host(child.host.as_deref())
                || !Self::is_valid_server_host(child.vhost.as_deref())
            {
                tracing::debug!(
                    host = ?child.host,
                    vhost = ?child.vhost,
                    "Skipping content server with an invalid host name."
                );
                continue;
            }

            let https_support = child.https_support.as_deref();
            // HTTPS is the default; only an explicit negative switches to HTTP.
            let https_unsupported = https_support.is_some_and(|support| {
                support.eq_ignore_ascii_case("disabled") || support.eq_ignore_ascii_case("unsupported")
            });
            let protocol = if https_unsupported {
                ConnectionProtocol::Http
            } else {
                ConnectionProtocol::Https
            };

            server_records.push(Server {
                protocol,
                host: child.host.clone(),
                v_host: child.vhost.clone(),
                port: if protocol == ConnectionProtocol::Https {
                    443
                } else {
                    80
                },
                server_type: child.r#type.clone(),
                source_id: child.source_id.unwrap_or_default(),
                cell_id: child.cell_id.unwrap_or_default() as u32,
                load: child.load.unwrap_or_default(),
                weighted_load: child.weighted_load.unwrap_or_default(),
                num_entries: child.num_entries_in_client_list.unwrap_or_default(),
                steam_china_only: child.steam_china_only.unwrap_or_default(),
                use_as_proxy: child.use_as_proxy.unwrap_or_default(),
                proxy_request_path_template: child.proxy_request_path_template.clone(),
                allowed_app_ids: child.allowed_app_ids.clone(),
                bypass_proxies_of_type: child.bypass_proxies_of_type.clone(),
            });
        }

        server_records
    }

    /// Whether an optional directory-provided host is absent or a bare host.
    fn is_valid_server_host(host: Option<&str>) -> bool {
        host.is_none_or(is_valid_host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamkit_protos::steam::CContentServerDirectoryServerInfo;

    fn protocol_for(https_support: Option<&str>) -> (ConnectionProtocol, i32) {
        let response = CContentServerDirectoryGetServersForSteamPipeResponse {
            servers: vec![CContentServerDirectoryServerInfo {
                host: Some("cdn.example.com".to_string()),
                vhost: Some("cdn.example.com".to_string()),
                https_support: https_support.map(str::to_string),
                ..Default::default()
            }],
            ..Default::default()
        };

        let servers = ContentServerDirectoryService::convert_server_list(&response);

        (servers[0].protocol(), servers[0].port())
    }

    #[test]
    fn convert_server_list_defaults_to_https() {
        for https_support in [None, Some("mandatory"), Some("optional")] {
            assert_eq!(
                (ConnectionProtocol::Https, 443),
                protocol_for(https_support)
            );
        }
    }

    #[test]
    fn convert_server_list_uses_http_only_when_https_is_disabled_or_unsupported() {
        for https_support in [Some("disabled"), Some("unsupported")] {
            assert_eq!((ConnectionProtocol::Http, 80), protocol_for(https_support));
        }
    }

    #[test]
    fn convert_server_list_skips_servers_with_hostile_hosts() {
        let server = |host: &str, vhost: &str| CContentServerDirectoryServerInfo {
            host: Some(host.to_string()),
            vhost: Some(vhost.to_string()),
            ..Default::default()
        };
        let response = CContentServerDirectoryGetServersForSteamPipeResponse {
            servers: vec![
                server("cdn.example.com", "cdn.example.com"),
                server("evil.example/path", "cdn.example.com"),
                server("cdn.example.com", "user@evil.example"),
                server("cdn.steamcontent.com@evil.example", "cdn.example.com"),
                server("http://evil.example", "cdn.example.com"),
                server("cdn.example.com", "evil.example\\@attacker.example"),
                server("cdn.example.com", "evil.example\r\nX-Injected: 1"),
                server("cdn.example.com", "evil.example?x=1"),
                server("cdn.example.com", "[::1]x"),
            ],
            ..Default::default()
        };

        let servers = ContentServerDirectoryService::convert_server_list(&response);

        assert_eq!(1, servers.len());
        assert_eq!(Some("cdn.example.com"), servers[0].host());
        assert_eq!(Some("cdn.example.com"), servers[0].v_host());
    }

    #[test]
    fn convert_server_list_keeps_missing_hosts_and_accepts_ip_literals() {
        let response = CContentServerDirectoryGetServersForSteamPipeResponse {
            servers: vec![
                CContentServerDirectoryServerInfo::default(),
                CContentServerDirectoryServerInfo {
                    host: Some("127.0.0.1".to_string()),
                    vhost: Some("[::1]".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let servers = ContentServerDirectoryService::convert_server_list(&response);

        assert_eq!(2, servers.len());
        assert_eq!(Some("127.0.0.1"), servers[1].host());
        assert_eq!(Some("[::1]"), servers[1].v_host());
    }
}
