//! Downloading game content (manifests and chunks) from Steam's CDN.

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::Url;

use crate::error::SteamError;
use crate::steam::discovery::server_record::is_valid_host;
use crate::steam::steam_client::configuration::steam_configuration::HttpClientPurpose;
use crate::steam::steam_client::steam_client::SteamClient;
use crate::types::depot_manifest::{ChunkData, DepotManifest};

use super::depot_chunk::DepotChunk;
use super::server::{ConnectionProtocol, Server};

/// The default timeout to use when making requests, in milliseconds.
static REQUEST_TIMEOUT: AtomicU64 = AtomicU64::new(10_000);

/// The default timeout to use when reading the response body, in milliseconds.
static RESPONSE_BODY_TIMEOUT: AtomicU64 = AtomicU64::new(60_000);

/// The version of the depot manifest format that is requested.
const MANIFEST_VERSION: u32 = 5;

/// The largest depot manifest response body accepted over HTTP, in bytes.
/// Manifest archives are tiny in practice; this matches the zip inflation cap.
const MAX_MANIFEST_SIZE: usize = 64 * 1024 * 1024;

/// The largest depot chunk response body accepted over HTTP, in bytes. Real
/// Steam chunks are about 1 MiB; this leaves generous headroom for larger ones.
const MAX_DEPOT_CHUNK_SIZE: u64 = 64 * 1024 * 1024;

/// The maximum number of same-origin redirects followed for a CDN request.
const MAX_CDN_REDIRECTS: usize = 4;

/// Downloads game content from Steam's content servers.
#[derive(Clone, Debug)]
pub struct Client {
    http_client: reqwest::Client,
}

impl Client {
    /// Creates a client that uses the given HTTP client.
    pub fn new(http_client: reqwest::Client) -> Self {
        Client { http_client }
    }

    /// Creates a client using the HTTP client the Steam client's configuration
    /// provides for CDN requests.
    pub fn from_steam_client(steam_client: &SteamClient) -> Self {
        let factory = steam_client.configuration().http_client_factory().clone();

        Client::new(factory(HttpClientPurpose::CDN))
    }

    /// Creates a client with a default HTTP client.
    pub(crate) fn with_default_client() -> Result<Self, SteamError> {
        let http_client = reqwest::Client::builder()
            // CDN requests carry the CDN auth token in their URL query, so never
            // echo it in a Referer header and never follow a redirect off-origin.
            .redirect(cdn_redirect_policy())
            .referer(false)
            .build()
            .map_err(|error| SteamError::Connection(error.to_string()))?;

        Ok(Client::new(http_client))
    }

    /// Default timeout to use when making requests.
    pub fn request_timeout() -> Duration {
        Duration::from_millis(REQUEST_TIMEOUT.load(Ordering::Relaxed))
    }

    /// Sets the default timeout to use when making requests.
    pub fn set_request_timeout(value: Duration) {
        REQUEST_TIMEOUT.store(value.as_millis() as u64, Ordering::Relaxed);
    }

    /// Default timeout to use when reading the response body.
    pub fn response_body_timeout() -> Duration {
        Duration::from_millis(RESPONSE_BODY_TIMEOUT.load(Ordering::Relaxed))
    }

    /// Sets the default timeout to use when reading the response body.
    pub fn set_response_body_timeout(value: Duration) {
        RESPONSE_BODY_TIMEOUT.store(value.as_millis() as u64, Ordering::Relaxed);
    }

    /// Downloads the depot manifest specified by the given manifest ID, and optionally
    /// decrypts the manifest's filenames if the depot decryption key has been provided.
    ///
    /// * `depot_id` - the id of the depot being accessed.
    /// * `manifest_id` - the unique identifier of the manifest to be downloaded.
    /// * `manifest_request_code` - the manifest request code for the manifest that is
    ///   being downloaded.
    /// * `server` - the content server to connect to.
    /// * `depot_key` - the depot decryption key for the depot that will be downloaded.
    ///   This is used for decrypting filenames (if needed) in depot manifests.
    /// * `proxy_server` - optional content server marked as `UseAsProxy` which
    ///   transforms the request.
    /// * `cdn_auth_token` - CDN auth token for CDN content server endpoints if
    ///   necessary.
    pub async fn download_manifest_async(
        &self,
        depot_id: u32,
        manifest_id: u64,
        manifest_request_code: u64,
        server: &Server,
        depot_key: Option<&[u8]>,
        proxy_server: Option<&Server>,
        cdn_auth_token: Option<&str>,
    ) -> Result<DepotManifest, SteamError> {
        let url = if manifest_request_code > 0 {
            format!(
                "depot/{depot_id}/manifest/{manifest_id}/{MANIFEST_VERSION}/{manifest_request_code}"
            )
        } else {
            format!("depot/{depot_id}/manifest/{manifest_id}/{MANIFEST_VERSION}")
        };

        let built_url = Self::build_command(server, &url, cdn_auth_token, proxy_server)?;

        let response = self
            .send_request(self.http_client.get(built_url))
            .await
            .map_err(|error| {
                tracing::debug!("Failed to download manifest: {error}");
                error
            })?;

        let body = Self::read_body_capped(response, MAX_MANIFEST_SIZE as u64).await?;

        // Decompress the zipped manifest data.
        let manifest_data = extract_first_zip_entry(&body)?;

        let mut depot_manifest = DepotManifest::deserialize(&manifest_data)?;

        if let Some(depot_key) = depot_key {
            // If we have the depot key, decrypt the manifest filenames.
            depot_manifest.decrypt_filenames(depot_key);
        }

        Ok(depot_manifest)
    }

    /// Downloads the specified depot chunk, and optionally processes the chunk and
    /// verifies the checksum if the depot decryption key has been provided.
    ///
    /// This function will also validate the length of the downloaded chunk with the
    /// value of `ChunkData::compressed_length`, if it has been assigned a value.
    ///
    /// * `depot_id` - the id of the depot being accessed.
    /// * `chunk` - the chunk to download. This value should come from a manifest
    ///   downloaded with [`Client::download_manifest_async`].
    /// * `server` - the content server to connect to.
    /// * `destination` - the buffer to receive the chunk data. If `depot_key` is
    ///   provided, this will be the decompressed buffer. Allocate a buffer that is equal
    ///   or longer than `ChunkData::uncompressed_length`.
    /// * `depot_key` - the depot decryption key for the depot that will be downloaded.
    ///   This is used to process the chunk data.
    /// * `proxy_server` - optional content server marked as `UseAsProxy` which
    ///   transforms the request.
    /// * `cdn_auth_token` - CDN auth token for CDN content server endpoints if
    ///   necessary.
    ///
    /// Returns the total number of bytes written to `destination`.
    pub async fn download_depot_chunk_async(
        &self,
        depot_id: u32,
        chunk: &ChunkData,
        server: &Server,
        destination: &mut [u8],
        depot_key: Option<&[u8]>,
        proxy_server: Option<&Server>,
        cdn_auth_token: Option<&str>,
    ) -> Result<usize, SteamError> {
        let chunk_id = chunk.chunk_id.as_ref().ok_or_else(|| {
            SteamError::InvalidArgument("Chunk must have a ChunkID.".to_string())
        })?;

        match depot_key {
            None => {
                if destination.len() < chunk.compressed_length as usize {
                    return Err(SteamError::InvalidArgument(format!(
                        "The destination buffer must be longer than the chunk CompressedLength ({}) (since no depot key was provided).",
                        chunk.compressed_length
                    )));
                }
            }
            Some(_) => {
                if destination.len() < chunk.uncompressed_length as usize {
                    return Err(SteamError::InvalidArgument(format!(
                        "The destination buffer must be longer than the chunk UncompressedLength ({}).",
                        chunk.uncompressed_length
                    )));
                }
            }
        }

        let chunk_id = hex::encode(chunk_id);
        let url = format!("depot/{depot_id}/chunk/{chunk_id}");

        let request = if Self::use_lancache_server() {
            Self::build_lancache_request(&self.http_client, server, &url, cdn_auth_token)?
        } else {
            let built_url = Self::build_command(server, &url, cdn_auth_token, proxy_server)?;
            self.http_client.get(built_url)
        };

        let response = self.send_request(request).await.map_err(|error| {
            tracing::debug!("Failed to download a depot chunk: {error}");
            error
        })?;

        let mut content_length = chunk.compressed_length as usize;

        if let Some(length) = response.content_length() {
            content_length = usize::try_from(length).map_err(|_| {
                SteamError::Malformed(format!(
                    "Content-Length {length} does not fit in memory on this platform."
                ))
            })?;

            // Only check the length if the chunk has one.
            if chunk.compressed_length > 0 && content_length != chunk.compressed_length as usize {
                return Err(SteamError::Malformed(format!(
                    "Content-Length mismatch for depot chunk! (was {content_length}, but should be {})",
                    chunk.compressed_length
                )));
            }
        } else if content_length > 0 {
            tracing::debug!(
                "Response does not have Content-Length, falling back to chunk.CompressedLength."
            );
        } else {
            return Err(SteamError::Other(
                "Response does not have Content-Length and chunk.CompressedLength is not set."
                    .to_string(),
            ));
        }

        validate_chunk_length(content_length, destination.len(), depot_key.is_some())?;

        let body = Self::read_body_capped(response, content_length as u64).await?;

        if body.len() != content_length {
            return Err(SteamError::Malformed(format!(
                "Length mismatch after downloading depot chunk! (was {}, but should be {content_length})",
                body.len()
            )));
        }

        match depot_key {
            // No depot key: use the data as-is.
            None => {
                let Some(destination) = destination.get_mut(..content_length) else {
                    return Err(SteamError::Malformed(
                        "Downloaded depot chunk does not fit in the destination buffer."
                            .to_string(),
                    ));
                };
                destination.copy_from_slice(&body);

                Ok(content_length)
            }
            // Decrypt and decompress the chunk.
            Some(depot_key) => {
                DepotChunk::process(chunk, &body[..content_length], destination, depot_key)
            }
        }
    }

    /// Builds the request URL for a CDN command.
    ///
    /// * `server` - the content server to connect to.
    /// * `command` - the command (path) to request.
    /// * `query` - the query string of the request, for example a CDN auth token.
    /// * `proxy_server` - optional content server marked as `UseAsProxy` which
    ///   transforms the request.
    pub fn build_command(
        server: &Server,
        command: &str,
        query: Option<&str>,
        proxy_server: Option<&Server>,
    ) -> Result<Url, SteamError> {
        let mut scheme = match server.protocol {
            ConnectionProtocol::Http => "http",
            ConnectionProtocol::Https => "https",
        };
        let mut host = server.v_host.as_deref().ok_or_else(|| {
            SteamError::InvalidArgument("The server does not have a virtual host.".to_string())
        })?;
        let mut port = server.port;
        let mut path = format!("/{}", command.trim_start_matches('/'));

        if !is_valid_host(host) {
            return Err(SteamError::InvalidArgument(format!(
                "Invalid CDN host: {host:?}"
            )));
        }

        if let Some(proxy_server) = proxy_server {
            if proxy_server.use_as_proxy {
                if let Some(path_template) = proxy_server.proxy_request_path_template.as_deref() {
                    path = path_template
                        .replace("%host%", host)
                        .replace("%path%", &path);
                    scheme = match proxy_server.protocol {
                        ConnectionProtocol::Http => "http",
                        ConnectionProtocol::Https => "https",
                    };
                    host = proxy_server.v_host.as_deref().ok_or_else(|| {
                        SteamError::InvalidArgument(
                            "The proxy server does not have a virtual host.".to_string(),
                        )
                    })?;
                    if !is_valid_host(host) {
                        return Err(SteamError::InvalidArgument(format!(
                            "Invalid CDN proxy host: {host:?}"
                        )));
                    }
                    port = proxy_server.port;
                }
            }
        }

        if !(1..=i32::from(u16::MAX)).contains(&port) {
            return Err(SteamError::InvalidArgument(format!(
                "Invalid CDN port: {port}"
            )));
        }

        if !path.starts_with('/') {
            path.insert(0, '/');
        }

        if !is_valid_cdn_path(&path) {
            return Err(SteamError::InvalidArgument(format!(
                "Invalid CDN request path: {path:?}"
            )));
        }

        // The host and port are validated above and `set_path` cannot alter the
        // authority, so no directory-supplied string can redirect the request.
        let mut url = Url::parse(&format!("{scheme}://{host}:{port}/"))
            .map_err(|error| SteamError::InvalidArgument(format!("Invalid CDN url: {error}")))?;
        url.set_path(&path);

        if let Some(query) = query {
            if !query.is_empty() {
                url.set_query(Some(query));
            }
        }

        Ok(url)
    }

    /// Sends a request and waits for the response headers.
    async fn send_request(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, SteamError> {
        let timeout = Self::request_timeout();

        match tokio::time::timeout(timeout, request.send()).await {
            Ok(result) => {
                let response = result.map_err(|error| map_reqwest_error(error, timeout))?;

                if !response.status().is_success() {
                    return Err(SteamError::Other(format!(
                        "Response status code does not indicate success: {}",
                        response.status()
                    )));
                }

                Ok(response)
            }
            Err(_) => Err(SteamError::Timeout(timeout)),
        }
    }

    /// Reads the whole response body, refusing to buffer more than `cap` bytes.
    async fn read_body_capped(
        mut response: reqwest::Response,
        cap: u64,
    ) -> Result<bytes::Bytes, SteamError> {
        check_body_length(response.content_length(), cap)?;

        let timeout = Self::response_body_timeout();
        let mut body = CappedBody::new(cap, response.content_length());

        match tokio::time::timeout(timeout, async {
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| map_reqwest_error(error, timeout))?
            {
                body.push(&chunk)?;
            }

            Ok::<(), SteamError>(())
        })
        .await
        {
            Ok(result) => result.map(|()| body.into_bytes()),
            Err(_) => Err(SteamError::Timeout(timeout)),
        }
    }
}

/// A response body buffer that refuses to grow past `cap` bytes.
struct CappedBody {
    buffer: Vec<u8>,
    cap: u64,
}

impl CappedBody {
    /// Creates a buffer that holds at most `cap` bytes, reserving at most
    /// `capacity_hint` bytes (clamped to `cap`).
    fn new(cap: u64, capacity_hint: Option<u64>) -> Self {
        let capacity = capacity_hint.unwrap_or(0).min(cap).min(usize::MAX as u64) as usize;

        CappedBody {
            buffer: Vec::with_capacity(capacity),
            cap,
        }
    }

    /// Appends `chunk`, failing with [`SteamError::Malformed`] if it would push
    /// the body past the cap.
    fn push(&mut self, chunk: &[u8]) -> Result<(), SteamError> {
        let new_len = self.buffer.len().saturating_add(chunk.len());

        if new_len as u64 > self.cap {
            return Err(SteamError::Malformed(format!(
                "Response body exceeds the maximum allowed size of {} bytes.",
                self.cap
            )));
        }

        self.buffer.extend_from_slice(chunk);
        Ok(())
    }

    fn into_bytes(self) -> bytes::Bytes {
        bytes::Bytes::from(self.buffer)
    }
}

/// Rejects a declared response length above `cap` before the body is read.
fn check_body_length(declared: Option<u64>, cap: u64) -> Result<(), SteamError> {
    if let Some(length) = declared {
        if length > cap {
            return Err(SteamError::Malformed(format!(
                "Response Content-Length {length} exceeds the maximum allowed size of {cap} bytes."
            )));
        }
    }

    Ok(())
}

/// Validates the determined depot chunk length before the body is read.
fn validate_chunk_length(
    content_length: usize,
    destination_len: usize,
    encrypted: bool,
) -> Result<(), SteamError> {
    if content_length as u64 > MAX_DEPOT_CHUNK_SIZE {
        return Err(SteamError::Malformed(format!(
            "Depot chunk length {content_length} exceeds the maximum allowed size of {MAX_DEPOT_CHUNK_SIZE} bytes."
        )));
    }

    if !encrypted && content_length > destination_len {
        return Err(SteamError::Malformed(format!(
            "Content-Length {content_length} exceeds the destination buffer ({destination_len} bytes) for depot chunk!"
        )));
    }

    Ok(())
}

/// Whether `path` is a plain absolute path that cannot escape into the
/// authority, query or fragment of an assembled CDN URL.
fn is_valid_cdn_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && !path.contains('?')
        && !path.contains('#')
        && !path.bytes().any(|byte| byte <= 0x20 || byte == 0x7F)
}

/// Whether a CDN redirect may be followed: a bounded number of same-origin hops
/// so a content server cannot steer a token-bearing request to another origin.
fn should_follow_cdn_redirect(previous: &Url, next: &Url, redirects: usize) -> bool {
    redirects <= MAX_CDN_REDIRECTS
        && previous.scheme() == next.scheme()
        && previous.host_str() == next.host_str()
        && previous.port_or_known_default() == next.port_or_known_default()
}

/// The redirect policy of the CDN HTTP client. Shared with
/// `default_http_client_factory` so CDN-purpose clients built from a
/// configuration use the same policy.
pub(crate) fn cdn_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let follow = attempt.previous().last().is_some_and(|previous| {
            should_follow_cdn_redirect(previous, attempt.url(), attempt.previous().len())
        });

        if follow {
            attempt.follow()
        } else {
            attempt.error("refusing to follow a cross-origin or excessive CDN redirect")
        }
    })
}

/// Maps a reqwest error to a [`SteamError`].
fn map_reqwest_error(error: reqwest::Error, timeout: Duration) -> SteamError {
    if error.is_timeout() {
        SteamError::Timeout(timeout)
    } else if error.is_connect() {
        SteamError::Connection(error.to_string())
    } else {
        SteamError::Other(error.to_string())
    }
}

/// Extracts the first entry of a ZIP archive. Reads the central directory
/// directly and inflates the entry with [`flate2`].
fn extract_first_zip_entry(data: &[u8]) -> Result<Vec<u8>, SteamError> {
    const CENTRAL_FILE_HEADER: u32 = 0x0201_4b50;
    const LOCAL_FILE_HEADER: u32 = 0x0403_4b50;

    let eocd = find_end_of_central_directory(data)?;

    let entry_count = read_u16(data, eocd + 10)? as usize;
    let central_offset = read_u32(data, eocd + 16)? as usize;

    if entry_count == 0 {
        return Err(SteamError::Malformed(
            "Expected the zip to contain only one file".to_string(),
        ));
    }

    if read_u32(data, central_offset)? != CENTRAL_FILE_HEADER {
        return Err(SteamError::Malformed(
            "Invalid zip central directory header".to_string(),
        ));
    }

    let method = read_u16(data, central_offset + 10)?;
    let compressed_size = read_u32(data, central_offset + 20)? as usize;
    let uncompressed_size = read_u32(data, central_offset + 24)? as usize;
    let local_offset = read_u32(data, central_offset + 42)? as usize;

    if read_u32(data, local_offset)? != LOCAL_FILE_HEADER {
        return Err(SteamError::Malformed(
            "Invalid zip local file header".to_string(),
        ));
    }

    let local_name_length = read_u16(data, local_offset + 26)? as usize;
    let local_extra_length = read_u16(data, local_offset + 28)? as usize;

    let data_start = local_offset + 30 + local_name_length + local_extra_length;
    let data_end = if compressed_size == 0 {
        data.len()
    } else {
        data_start
            .checked_add(compressed_size)
            .ok_or_else(|| SteamError::Malformed("Truncated zip archive".to_string()))?
    };

    if data_end > data.len() {
        return Err(SteamError::Malformed(
            "Truncated zip archive".to_string(),
        ));
    }

    let compressed = &data[data_start..data_end];

    match method {
        0 => {
            if uncompressed_size > MAX_MANIFEST_SIZE || compressed.len() > MAX_MANIFEST_SIZE {
                return Err(SteamError::Malformed("Zip entry too large".to_string()));
            }

            Ok(compressed.to_vec())
        }
        8 => {
            if uncompressed_size > MAX_MANIFEST_SIZE {
                return Err(SteamError::Malformed("Zip entry too large".to_string()));
            }

            // Never reserve what the archive claims; real manifests are tiny.
            let mut output =
                Vec::with_capacity(uncompressed_size.min(compressed.len().saturating_mul(4)));
            let decoder = flate2::read::DeflateDecoder::new(compressed);

            decoder
                .take(MAX_MANIFEST_SIZE as u64 + 1)
                .read_to_end(&mut output)
                .map_err(|error| SteamError::Decompression(format!("Failed to inflate zip entry: {error}")))?;

            if output.len() > MAX_MANIFEST_SIZE {
                return Err(SteamError::Malformed("Zip entry too large".to_string()));
            }

            if output.len() != uncompressed_size {
                return Err(SteamError::Malformed(format!(
                    "Zip entry size mismatch: the archive says {uncompressed_size}, the entry is {}",
                    output.len()
                )));
            }

            Ok(output)
        }
        other => Err(SteamError::Decompression(format!(
            "Unsupported zip compression method {other}"
        ))),
    }
}

/// Finds the end of central directory record of a ZIP archive.
fn find_end_of_central_directory(data: &[u8]) -> Result<usize, SteamError> {
    const END_OF_CENTRAL_DIRECTORY: u32 = 0x0605_4b50;

    if data.len() < 22 {
        return Err(SteamError::Malformed(
            "The zip archive is too small".to_string(),
        ));
    }

    let start = data.len().saturating_sub(22 + 0xFFFF);
    let mut index = data.len() - 22;

    loop {
        if read_u32(data, index)? == END_OF_CENTRAL_DIRECTORY {
            return Ok(index);
        }

        if index == start {
            break;
        }

        index -= 1;
    }

    Err(SteamError::Malformed(
        "Zip end of central directory record not found".to_string(),
    ))
}

/// Reads a little endian `u16` from the given buffer.
fn read_u16(data: &[u8], offset: usize) -> Result<u16, SteamError> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| SteamError::Malformed("Truncated zip archive".to_string()))?;

    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Reads a little endian `u32` from the given buffer.
fn read_u32(data: &[u8], offset: usize) -> Result<u32, SteamError> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| SteamError::Malformed("Truncated zip archive".to_string()))?;

    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Builds a single-entry ZIP archive around `entry_data`.
    fn zip_with_entry(method: u16, uncompressed_size: u32, entry_data: &[u8]) -> Vec<u8> {
        const LOCAL_FILE_HEADER: u32 = 0x0403_4b50;
        const CENTRAL_FILE_HEADER: u32 = 0x0201_4b50;
        const END_OF_CENTRAL_DIRECTORY: u32 = 0x0605_4b50;

        let name = b"entry";
        let mut data = Vec::new();

        // Local file header.
        data.extend_from_slice(&LOCAL_FILE_HEADER.to_le_bytes());
        data.extend_from_slice(&20u16.to_le_bytes()); // version needed
        data.extend_from_slice(&0u16.to_le_bytes()); // flags
        data.extend_from_slice(&method.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes()); // mod time
        data.extend_from_slice(&0u16.to_le_bytes()); // mod date
        data.extend_from_slice(&0u32.to_le_bytes()); // crc
        data.extend_from_slice(&(entry_data.len() as u32).to_le_bytes());
        data.extend_from_slice(&uncompressed_size.to_le_bytes());
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes()); // extra length
        data.extend_from_slice(name);
        data.extend_from_slice(entry_data);

        let central_offset = data.len();

        // Central directory.
        data.extend_from_slice(&CENTRAL_FILE_HEADER.to_le_bytes());
        data.extend_from_slice(&20u16.to_le_bytes()); // version made by
        data.extend_from_slice(&20u16.to_le_bytes()); // version needed
        data.extend_from_slice(&0u16.to_le_bytes()); // flags
        data.extend_from_slice(&method.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes()); // mod time
        data.extend_from_slice(&0u16.to_le_bytes()); // mod date
        data.extend_from_slice(&0u32.to_le_bytes()); // crc
        data.extend_from_slice(&(entry_data.len() as u32).to_le_bytes());
        data.extend_from_slice(&uncompressed_size.to_le_bytes());
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes()); // extra length
        data.extend_from_slice(&0u16.to_le_bytes()); // comment length
        data.extend_from_slice(&0u16.to_le_bytes()); // disk number
        data.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        data.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        data.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        data.extend_from_slice(name);

        let central_size = data.len() - central_offset;

        // End of central directory.
        data.extend_from_slice(&END_OF_CENTRAL_DIRECTORY.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes()); // disk number
        data.extend_from_slice(&0u16.to_le_bytes()); // central directory disk
        data.extend_from_slice(&1u16.to_le_bytes()); // entries on this disk
        data.extend_from_slice(&1u16.to_le_bytes()); // entries
        data.extend_from_slice(&(central_size as u32).to_le_bytes());
        data.extend_from_slice(&(central_offset as u32).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes()); // comment length

        data
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(data)
            .expect("in-memory deflate cannot fail");
        encoder.finish().expect("in-memory deflate cannot fail")
    }

    #[test]
    fn extract_first_zip_entry_inflates_a_valid_entry() {
        let content = b"hello manifest";
        let archive = zip_with_entry(8, content.len() as u32, &deflate(content));

        assert_eq!(
            content.to_vec(),
            extract_first_zip_entry(&archive).expect("the entry inflates")
        );
    }

    #[test]
    fn extract_first_zip_entry_reads_a_stored_entry() {
        let content = b"stored manifest";
        let archive = zip_with_entry(0, content.len() as u32, content);

        assert_eq!(
            content.to_vec(),
            extract_first_zip_entry(&archive).expect("the stored entry is returned")
        );
    }

    #[test]
    fn extract_first_zip_entry_rejects_an_implausible_uncompressed_size() {
        let archive = zip_with_entry(8, u32::MAX, &deflate(b"tiny"));

        match extract_first_zip_entry(&archive) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("too large"), "got: {message}")
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    #[test]
    fn extract_first_zip_entry_rejects_a_size_mismatch() {
        let archive = zip_with_entry(8, 100, &deflate(b"tiny"));

        match extract_first_zip_entry(&archive) {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("mismatch"), "got: {message}")
            }
            other => panic!("expected a malformed error, got: {other:?}"),
        }
    }

    #[test]
    fn capped_body_accepts_a_body_at_the_cap() {
        let mut body = CappedBody::new(4, Some(4));
        body.push(b"ab").expect("within the cap");
        body.push(b"cd").expect("at the cap");
        assert_eq!(&body.into_bytes()[..], b"abcd");
    }

    #[test]
    fn capped_body_rejects_a_body_past_the_cap() {
        let mut body = CappedBody::new(4, None);
        body.push(b"abc").expect("within the cap");
        let error = body.push(b"de").expect_err("over the cap must fail");
        assert!(matches!(
            error,
            SteamError::Malformed(message) if message.contains("maximum allowed size")
        ));
    }

    #[test]
    fn capped_body_clamps_an_oversized_capacity_hint() {
        let body = CappedBody::new(4, Some(u64::MAX));
        assert!(body.into_bytes().is_empty());
    }

    #[test]
    fn check_body_length_rejects_a_declared_length_above_the_cap() {
        assert!(check_body_length(None, 8).is_ok());
        assert!(check_body_length(Some(8), 8).is_ok());
        let error = check_body_length(Some(9), 8).expect_err("over the cap must fail");
        assert!(matches!(
            error,
            SteamError::Malformed(message) if message.contains("Content-Length")
        ));
    }

    #[test]
    fn validate_chunk_length_rejects_a_chunk_larger_than_the_destination() {
        // Regression: a chunk with compressed_length = 0 answered with a
        // Content-Length larger than the destination must be an error.
        let error = validate_chunk_length(16, 0, false).expect_err("must reject");
        assert!(matches!(
            error,
            SteamError::Malformed(message) if message.contains("destination")
        ));
        assert!(validate_chunk_length(16, 16, false).is_ok());
        assert!(validate_chunk_length(16, 0, true).is_ok());
    }

    #[test]
    fn validate_chunk_length_rejects_a_chunk_above_the_hard_cap() {
        let chunk_cap = usize::try_from(MAX_DEPOT_CHUNK_SIZE).expect("the chunk cap fits in usize");
        let oversized = chunk_cap + 1;
        let error = validate_chunk_length(oversized, oversized, true).expect_err("must reject");
        assert!(matches!(
            error,
            SteamError::Malformed(message) if message.contains("maximum allowed size")
        ));
    }

    fn server_with_vhost(vhost: &str) -> Server {
        Server {
            protocol: ConnectionProtocol::Https,
            host: Some(vhost.to_string()),
            v_host: Some(vhost.to_string()),
            port: 443,
            ..Server::default()
        }
    }

    #[test]
    fn build_command_keeps_the_token_on_a_validated_host() {
        let server = server_with_vhost("cdn.example.com");
        let url = Client::build_command(
            &server,
            "depot/440/chunk/abcd",
            Some("cdn_authtoken=secret"),
            None,
        )
        .expect("a valid host is accepted");

        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("cdn.example.com"));
        assert_eq!(url.path(), "/depot/440/chunk/abcd");
        assert_eq!(url.query(), Some("cdn_authtoken=secret"));
    }

    #[test]
    fn build_command_accepts_an_ipv6_literal_host() {
        let server = server_with_vhost("[::1]");
        let url = Client::build_command(&server, "depot/1/chunk/ab", None, None)
            .expect("an IPv6 literal is valid");

        assert_eq!(url.host_str(), Some("[::1]"));
        assert_eq!(url.path(), "/depot/1/chunk/ab");
    }

    #[test]
    fn build_command_rejects_hostile_hosts() {
        let hostile_hosts = [
            "evil.example/path",
            "user@evil.example",
            "cdn.steamcontent.com@evil.example",
            "http://evil.example",
            "https://evil.example",
            "evil.example\\@attacker.example",
            "evil.example\\path",
            "evil.example:443",
            "evil.example?x=1",
            "evil.example#frag",
            "evil.example ",
            " evil.example",
            "evil.example\r\nX-Injected: 1",
            "",
            "[::1]x",
        ];

        for host in hostile_hosts {
            let server = server_with_vhost(host);
            let result = Client::build_command(
                &server,
                "depot/1/chunk/ab",
                Some("cdn_authtoken=secret"),
                None,
            );
            assert!(
                matches!(result, Err(SteamError::InvalidArgument(_))),
                "expected {host:?} to be rejected, got: {:?}",
                result.map(|url| url.to_string())
            );
        }
    }

    #[test]
    fn build_command_rejects_a_hostile_proxy_host() {
        let server = server_with_vhost("cdn.example.com");
        let proxy = Server {
            protocol: ConnectionProtocol::Https,
            host: Some("proxy.example.com".to_string()),
            v_host: Some("user@evil.example".to_string()),
            port: 443,
            use_as_proxy: true,
            proxy_request_path_template: Some("/proxy/%host%%path%".to_string()),
            ..Server::default()
        };

        let result = Client::build_command(
            &server,
            "depot/1/chunk/ab",
            Some("cdn_authtoken=secret"),
            Some(&proxy),
        );
        assert!(matches!(result, Err(SteamError::InvalidArgument(_))));
    }

    #[test]
    fn build_command_applies_a_valid_proxy_path_template() {
        let server = server_with_vhost("cdn.example.com");
        let proxy = Server {
            protocol: ConnectionProtocol::Https,
            host: Some("proxy.example.com".to_string()),
            v_host: Some("proxy.example.com".to_string()),
            port: 443,
            use_as_proxy: true,
            proxy_request_path_template: Some("/proxy/%host%%path%".to_string()),
            ..Server::default()
        };

        let url = Client::build_command(
            &server,
            "depot/1/chunk/ab",
            Some("cdn_authtoken=secret"),
            Some(&proxy),
        )
        .expect("a valid proxy template is accepted");

        assert_eq!(url.host_str(), Some("proxy.example.com"));
        assert_eq!(url.path(), "/proxy/cdn.example.com/depot/1/chunk/ab");
        assert_eq!(url.query(), Some("cdn_authtoken=secret"));
    }

    #[test]
    fn build_command_rejects_hostile_path_templates() {
        let server = server_with_vhost("cdn.example.com");

        for template in [
            "//evil.example/%host%%path%",
            "/proxy?x=1",
            "/proxy#frag",
            "/proxy\\evil",
            "/proxy\r\nHeader: 1",
            "/proxy %host%%path%",
        ] {
            let proxy = Server {
                protocol: ConnectionProtocol::Https,
                host: Some("proxy.example.com".to_string()),
                v_host: Some("proxy.example.com".to_string()),
                port: 443,
                use_as_proxy: true,
                proxy_request_path_template: Some(template.to_string()),
                ..Server::default()
            };

            let result = Client::build_command(
                &server,
                "depot/1/chunk/ab",
                Some("cdn_authtoken=secret"),
                Some(&proxy),
            );
            assert!(
                matches!(result, Err(SteamError::InvalidArgument(_))),
                "expected template {template:?} to be rejected"
            );
        }
    }

    #[test]
    fn cdn_redirects_are_limited_to_same_origin() {
        let url = |value: &str| Url::parse(value).expect("a valid test URL");
        let base = url("https://cdn.example.com:443/depot/1/chunk/ab?cdn_authtoken=secret");

        assert!(should_follow_cdn_redirect(
            &base,
            &url("https://cdn.example.com/other"),
            1
        ));
        assert!(!should_follow_cdn_redirect(
            &base,
            &url("https://evil.example/other"),
            1
        ));
        assert!(!should_follow_cdn_redirect(
            &base,
            &url("http://cdn.example.com/other"),
            1
        ));
        assert!(!should_follow_cdn_redirect(
            &base,
            &url("https://cdn.example.com:8443/other"),
            1
        ));
        assert!(!should_follow_cdn_redirect(
            &base,
            &url("https://cdn.example.com/other"),
            MAX_CDN_REDIRECTS + 1
        ));
    }

    #[test]
    fn cdn_http_client_uses_the_redirect_policy_and_disables_referer() {
        let _client = reqwest::Client::builder()
            .redirect(cdn_redirect_policy())
            .referer(false)
            .build()
            .expect("the CDN HTTP client configuration is valid");
    }
}
