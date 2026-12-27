//! Calling the Steam Web API.
//!
//! Interfaces have explicit methods ([`AsyncInterface::call`],
//! [`AsyncInterface::call_protobuf`], [`AsyncInterface::call_protobuf_with_request`])
//! rather than SteamKit2's dynamic `api.ISteamDirectory.GetCMListForConnect(...)`
//! calls. [`Interface`] is async as well.
//!
//! Arguments are an ordered [`WebApiArgs`] list, so the query string comes out
//! in a stable order.

use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use crate::base::generated::steam_language::EResult;
use crate::error::SteamError;
use crate::types::key_value::KeyValue;

use super::web_api_request_exception::WebAPIRequestException;

/// The default base address used for the Steam Web API.
pub const DEFAULT_BASE_ADDRESS: &str = "https://api.steampowered.com/";

/// The default timeout used for Web API requests.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(100);

/// The largest Web API response body accepted, in bytes. Steam Web API
/// responses are small; this leaves generous headroom for large directory
/// responses while keeping a hostile server from exhausting memory.
const MAX_WEB_API_RESPONSE_SIZE: u64 = 64 * 1024 * 1024;

/// The characters `Uri.EscapeDataString` leaves alone: `A-Z`, `a-z`, `0-9`,
/// `-`, `_`, `.` and `~`. `percent_encoding` has no constant for exactly this
/// set.
fn uri_unreserved() -> &'static AsciiSet {
    static SET: OnceLock<AsciiSet> = OnceLock::new();

    SET.get_or_init(|| {
        NON_ALPHANUMERIC
            .remove(b'-')
            .remove(b'_')
            .remove(b'.')
            .remove(b'~')
    })
}

/// The value of a Web API argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebApiValue {
    /// Text; escaped like `Uri.EscapeDataString`.
    Text(String),
    /// Binary; every byte is escaped as `%XX`.
    Bytes(Vec<u8>),
    /// Left out of the request.
    Null,
    /// A list; each item becomes `name[0]`, `name[1]`, ... in the query string.
    List(Vec<WebApiValue>),
}

impl From<String> for WebApiValue {
    /// A text value.
    fn from(value: String) -> Self {
        WebApiValue::Text(value)
    }
}

impl From<&str> for WebApiValue {
    /// A text value.
    fn from(value: &str) -> Self {
        WebApiValue::Text(value.to_string())
    }
}

impl From<Vec<u8>> for WebApiValue {
    /// A binary value.
    fn from(value: Vec<u8>) -> Self {
        WebApiValue::Bytes(value)
    }
}

impl From<i32> for WebApiValue {
    /// The number as text.
    fn from(value: i32) -> Self {
        WebApiValue::Text(value.to_string())
    }
}

impl From<u32> for WebApiValue {
    /// The number as text.
    fn from(value: u32) -> Self {
        WebApiValue::Text(value.to_string())
    }
}

impl From<i64> for WebApiValue {
    /// The number as text.
    fn from(value: i64) -> Self {
        WebApiValue::Text(value.to_string())
    }
}

impl From<u64> for WebApiValue {
    /// The number as text.
    fn from(value: u64) -> Self {
        WebApiValue::Text(value.to_string())
    }
}

impl From<bool> for WebApiValue {
    /// The boolean as text.
    fn from(value: bool) -> Self {
        WebApiValue::Text(value.to_string())
    }
}

/// A single argument of a Web API call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebApiArgument {
    /// The name of the argument.
    pub name: String,
    /// The value of the argument.
    pub value: WebApiValue,
}

impl WebApiArgument {
    /// Creates an argument with the given name and value.
    pub fn new(name: impl Into<String>, value: impl Into<WebApiValue>) -> Self {
        WebApiArgument {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// The arguments of a Web API call.
pub type WebApiArgs = Vec<WebApiArgument>;

/// Builds the argument list of a Web API call. The arguments keep their order
/// in the query string.
pub fn web_api_args<const N: usize>(entries: [(&str, WebApiValue); N]) -> WebApiArgs {
    entries
        .into_iter()
        .map(|(name, value)| WebApiArgument::new(name, value))
        .collect()
}

/// A response to a Web API request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAPIResponse<TResponse> {
    /// The result of the response.
    pub result: EResult,
    /// The body of the response.
    pub body: TResponse,
}

impl<TResponse> WebAPIResponse<TResponse> {
    /// Creates a response.
    pub fn new(result: EResult, body: TResponse) -> Self {
        WebAPIResponse { result, body }
    }
}

/// Calling the Steam Web API.
///
/// The interfaces from the `get_*` constructors use an HTTP client that does
/// not follow redirects and does not send a `Referer` header, because the API
/// key is part of the request URL. A client passed to [`AsyncInterface::new`]
/// or [`Interface::new`] directly (for example from a custom
/// `HttpClientFactory`) should be configured the same way.
pub struct WebAPI;

impl WebAPI {
    /// The default base address of the Steam Web API. Use a `SteamConfiguration`
    /// or the `_with_base_address` functions for a different one.
    pub fn default_base_address() -> reqwest::Url {
        // A valid constant, so this can't fail.
        reqwest::Url::parse(DEFAULT_BASE_ADDRESS)
            .expect("DEFAULT_BASE_ADDRESS is a valid absolute URL")
    }

    /// The default timeout used for Web API requests.
    pub(crate) fn default_timeout() -> Duration {
        DEFAULT_TIMEOUT
    }

    /// An interface for calling the given Web API interface.
    pub fn get_interface(iface: &str, api_key: &str) -> Interface {
        Interface::new(
            create_default_http_client(),
            Self::default_base_address(),
            iface,
            api_key,
        )
    }

    /// An interface for calling the given Web API interface at `base_address`.
    pub fn get_interface_with_base_address(
        base_address: reqwest::Url,
        iface: &str,
        api_key: &str,
    ) -> Interface {
        Interface::new(create_default_http_client(), base_address, iface, api_key)
    }

    /// An async interface for calling the given Web API interface.
    pub fn get_async_interface(iface: &str, api_key: &str) -> AsyncInterface {
        AsyncInterface::new(
            create_default_http_client(),
            Self::default_base_address(),
            iface,
            api_key,
        )
    }

    /// An async interface for calling the given Web API interface at `base_address`.
    pub fn get_async_interface_with_base_address(
        base_address: reqwest::Url,
        iface: &str,
        api_key: &str,
    ) -> AsyncInterface {
        AsyncInterface::new(create_default_http_client(), base_address, iface, api_key)
    }
}

/// A `reqwest::ClientBuilder` with the Web API protections applied.
///
/// Web API requests carry the API key in their URL query string, so the client
/// never follows redirects (a redirect could hand the key-bearing URL to
/// another host) and never echoes the URL in a `Referer` header.
pub(crate) fn web_api_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
}

/// The default HTTP client for Web API interfaces.
fn create_default_http_client() -> reqwest::Client {
    web_api_client_builder()
        .timeout(DEFAULT_TIMEOUT)
        .build()
        .expect("the default Web API HTTP client builds")
}

/// One interface of the Web API. Wraps an [`AsyncInterface`].
pub struct Interface {
    inner: Arc<AsyncInterface>,
}

impl Interface {
    /// Creates an interface for the given Web API interface.
    pub fn new(
        http_client: reqwest::Client,
        base_address: reqwest::Url,
        iface: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Interface {
            inner: Arc::new(AsyncInterface::new(
                http_client,
                base_address,
                iface,
                api_key,
            )),
        }
    }

    /// The async interface this wraps.
    pub(crate) fn async_interface(&self) -> &AsyncInterface {
        &self.inner
    }

    /// The name of the Web API interface, for example `ISteamDirectory`.
    pub(crate) fn iface(&self) -> &str {
        self.inner.iface()
    }

    /// The timeout for Web API requests.
    pub fn timeout(&self) -> Duration {
        self.inner.timeout()
    }

    /// Sets the timeout for Web API requests.
    pub fn set_timeout(&self, timeout: Duration) {
        self.inner.set_timeout(timeout);
    }

    /// Calls a Web API function.
    pub async fn call(
        &self,
        func: &str,
        version: i32,
        args: &[WebApiArgument],
    ) -> Result<KeyValue, SteamError> {
        self.inner.call(func, version, args).await
    }

    /// Calls a Web API function with the given HTTP method.
    pub async fn call_with_method(
        &self,
        method: reqwest::Method,
        func: &str,
        version: i32,
        args: &[WebApiArgument],
    ) -> Result<KeyValue, SteamError> {
        self.inner
            .call_with_method(method, func, version, args)
            .await
    }
}

/// One interface of the Web API.
pub struct AsyncInterface {
    http_client: reqwest::Client,
    base_address: reqwest::Url,
    iface: String,
    api_key: String,
    timeout_millis: AtomicU64,
}

impl AsyncInterface {
    /// Creates an interface for the given Web API interface.
    ///
    /// The API key travels in the URL query string, so `http_client` should be
    /// built without redirects (or with a same-origin redirect policy) and
    /// with `referer(false)`.
    pub fn new(
        http_client: reqwest::Client,
        base_address: reqwest::Url,
        iface: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        AsyncInterface {
            http_client,
            base_address,
            iface: iface.into(),
            api_key: api_key.into(),
            timeout_millis: AtomicU64::new(DEFAULT_TIMEOUT.as_millis() as u64),
        }
    }

    /// The name of the Web API interface, for example `ISteamDirectory`.
    pub(crate) fn iface(&self) -> &str {
        &self.iface
    }

    /// The API key used for authorized requests.
    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }

    /// The base address of the Web API.
    pub(crate) fn base_address(&self) -> &reqwest::Url {
        &self.base_address
    }

    /// The timeout for Web API requests.
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_millis.load(Ordering::Relaxed))
    }

    /// Sets the timeout for Web API requests.
    pub fn set_timeout(&self, timeout: Duration) {
        self.timeout_millis
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    /// Calls a Web API function. The response is requested as VDF and parsed
    /// into a [`KeyValue`].
    pub async fn call(
        &self,
        func: &str,
        version: i32,
        args: &[WebApiArgument],
    ) -> Result<KeyValue, SteamError> {
        self.call_with_method(reqwest::Method::GET, func, version, args)
            .await
    }

    /// Calls a Web API function with the given HTTP method. The response is
    /// requested as VDF and parsed into a [`KeyValue`].
    pub async fn call_with_method(
        &self,
        method: reqwest::Method,
        func: &str,
        version: i32,
        args: &[WebApiArgument],
    ) -> Result<KeyValue, SteamError> {
        throw_if_unexpected_format(args, "vdf", "args", "call_with_method")?;

        let response = self
            .call_internal(method, func, version, args, "vdf")
            .await?;
        let body = self.read_response_body(response).await?;

        let mut key_value = KeyValue::new();
        let mut cursor = Cursor::new(body.as_slice());

        key_value
            .read_as_text(&mut cursor)
            .map(|()| key_value)
            .map_err(|error| {
                SteamError::Malformed(format!(
                    "An internal error occurred when attempting to parse the response from the WebAPI server. \
                     This can indicate a change in the VDF format. {error}"
                ))
            })
    }

    /// Calls a Web API function and parses the protobuf response.
    pub async fn call_protobuf<T>(
        &self,
        method: reqwest::Method,
        func: &str,
        version: i32,
        args: &[WebApiArgument],
    ) -> Result<T, SteamError>
    where
        T: prost::Message + Default,
    {
        throw_if_unexpected_format(args, "protobuf_raw", "args", "call_protobuf")?;

        let response = self
            .call_internal(method, func, version, args, "protobuf_raw")
            .await?;
        let body = self.read_response_body(response).await?;

        T::decode(body.as_slice()).map_err(SteamError::Protobuf)
    }

    /// Calls a Web API function with a protobuf request and parses the protobuf
    /// response. The request goes base64-encoded in `input_protobuf_encoded`;
    /// the result code comes from the `x-eresult` response header.
    pub async fn call_protobuf_with_request<TResponse, TRequest>(
        &self,
        method: reqwest::Method,
        func: &str,
        request: &TRequest,
        version: i32,
        extra_args: &[WebApiArgument],
    ) -> Result<WebAPIResponse<TResponse>, SteamError>
    where
        TResponse: prost::Message + Default,
        TRequest: prost::Message + Default,
    {
        throw_if_unexpected_format(
            extra_args,
            "protobuf_raw",
            "extra_args",
            "call_protobuf_with_request",
        )?;

        let base64 = BASE64_STANDARD.encode(request.encode_to_vec());

        let mut args: WebApiArgs = Vec::with_capacity(extra_args.len() + 1);
        args.push(WebApiArgument::new(
            "input_protobuf_encoded",
            WebApiValue::Text(base64),
        ));

        for argument in extra_args {
            if !args.iter().any(|existing| existing.name == argument.name) {
                args.push(argument.clone());
            }
        }

        let response = self
            .call_internal(method, func, version, &args, "protobuf_raw")
            .await?;

        let result = response
            .headers()
            .get("x-eresult")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i32>().ok())
            .and_then(EResult::from_value)
            .unwrap_or(EResult::Invalid);

        let body = self.read_response_body(response).await?;
        let body = TResponse::decode(body.as_slice()).map_err(SteamError::Protobuf)?;

        Ok(WebAPIResponse::new(result, body))
    }

    /// Sends the request and returns the raw response.
    async fn call_internal(
        &self,
        method: reqwest::Method,
        func: &str,
        version: i32,
        args: &[WebApiArgument],
        expected_format: &str,
    ) -> Result<reqwest::Response, SteamError> {
        let format_provided = args.iter().any(|argument| argument.name == "format");

        if format_provided {
            let format = args
                .iter()
                .find(|argument| argument.name == "format")
                .map(|argument| argument.value.clone())
                .unwrap_or(WebApiValue::Null);

            match format {
                WebApiValue::Text(text) if text == "vdf" || text == "protobuf_raw" => {}
                other => {
                    let text = match other {
                        WebApiValue::Text(text) => text,
                        WebApiValue::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        WebApiValue::Null => String::new(),
                        WebApiValue::List(_) => String::new(),
                    };

                    return Err(SteamError::InvalidArgument(format!(
                        "Unsupported 'format' value '{text}'. Format must either be '{expected_format}' or omitted."
                    )));
                }
            }
        }

        let params = build_params(&self.api_key, expected_format, format_provided, args);
        let params_go_in_query_string = method == reqwest::Method::GET;

        let relative = format!("{}/{func}/v{version}/", self.iface);

        let mut url = self.base_address.join(&relative).map_err(|error| {
            SteamError::InvalidArgument(format!("Invalid Web API url: {error}"))
        })?;

        let request = if params_go_in_query_string {
            url.set_query(Some(&params));
            self.http_client.request(method.clone(), url)
        } else {
            self.http_client
                .request(method.clone(), url)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(params)
        };

        let timeout = self.timeout();

        let response = match tokio::time::timeout(timeout, request.send()).await {
            Ok(result) => result.map_err(|error| map_reqwest_error(error, timeout))?,
            Err(_) => return Err(SteamError::Timeout(timeout)),
        };

        if !response.status().is_success() {
            return Err(WebAPIRequestException::status(
                response.status().as_u16(),
                response
                    .status()
                    .canonical_reason()
                    .unwrap_or("Unknown")
                    .to_string(),
            )
            .into());
        }

        Ok(response)
    }

    /// Reads the body of a Web API response, refusing to buffer more than
    /// `MAX_WEB_API_RESPONSE_SIZE` bytes and enforcing the per-call timeout
    /// around the body read.
    async fn read_response_body(&self, response: reqwest::Response) -> Result<Vec<u8>, SteamError> {
        read_capped_response_body(response, MAX_WEB_API_RESPONSE_SIZE, self.timeout()).await
    }
}

/// Rejects a declared response length above `cap` before the body is read.
fn check_response_length(declared: Option<u64>, cap: u64) -> Result<(), SteamError> {
    if let Some(length) = declared {
        if length > cap {
            return Err(SteamError::Malformed(format!(
                "Web API response Content-Length {length} exceeds the maximum allowed size of {cap} bytes."
            )));
        }
    }

    Ok(())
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

    /// Appends `chunk`, failing with [`SteamError::Malformed`] if it would
    /// push the body past the cap.
    fn push(&mut self, chunk: &[u8]) -> Result<(), SteamError> {
        let new_len = self.buffer.len().saturating_add(chunk.len());

        if new_len as u64 > self.cap {
            return Err(SteamError::Malformed(format!(
                "Web API response body exceeds the maximum allowed size of {} bytes.",
                self.cap
            )));
        }

        self.buffer.extend_from_slice(chunk);
        Ok(())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.buffer
    }
}

/// Reads the whole response body, refusing to buffer more than `cap` bytes
/// and enforcing `timeout` around the read.
async fn read_capped_response_body(
    mut response: reqwest::Response,
    cap: u64,
    timeout: Duration,
) -> Result<Vec<u8>, SteamError> {
    check_response_length(response.content_length(), cap)?;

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

/// Builds the query string: the API key first, then the format (unless the
/// caller passed one), then every argument. A list argument becomes
/// `name[0]=a&name[1]=b`; every other argument becomes `name=value`.
fn build_params(
    api_key: &str,
    expected_format: &str,
    format_provided: bool,
    args: &[WebApiArgument],
) -> String {
    let mut params = String::new();

    if !api_key.is_empty() && !args.iter().any(|argument| argument.name == "key") {
        params.push_str("key=");
        params.push_str(&escape_data_string(api_key));
    }

    if !format_provided {
        append_separator(&mut params);
        params.push_str("format=");
        params.push_str(expected_format);
    }

    for argument in args {
        if let WebApiValue::List(items) = &argument.value {
            for (index, item) in items.iter().enumerate() {
                append_parameter(&mut params, &format!("{}[{index}]", argument.name), item);
            }

            continue;
        }

        append_parameter(&mut params, &argument.name, &argument.value);
    }

    params
}

fn append_separator(params: &mut String) {
    if !params.is_empty() {
        params.push('&');
    }
}

fn append_parameter(params: &mut String, name: &str, value: &WebApiValue) {
    append_separator(params);
    params.push_str(&escape_data_string(name));
    params.push('=');

    match value {
        WebApiValue::Null => {}
        WebApiValue::Bytes(bytes) => params.push_str(&url_encode_bytes(bytes)),
        WebApiValue::Text(text) => params.push_str(&escape_data_string(text)),
        WebApiValue::List(_) => {}
    }
}

fn throw_if_unexpected_format(
    args: &[WebApiArgument],
    expected_format: &str,
    parameter_name: &str,
    caller: &str,
) -> Result<(), SteamError> {
    let Some(argument) = args.iter().find(|argument| argument.name == "format") else {
        return Ok(());
    };

    let WebApiValue::Text(text) = &argument.value else {
        return Ok(());
    };

    if text == expected_format {
        return Ok(());
    }

    Err(SteamError::InvalidArgument(format!(
        "Unsupported 'format' value: {text} when calling {caller}. Format must either be '{expected_format}' or omitted. (Parameter: '{parameter_name}')"
    )))
}

/// Escapes a string like `Uri.EscapeDataString`.
pub(crate) fn escape_data_string(value: &str) -> String {
    utf8_percent_encode(value, uri_unreserved()).to_string()
}

/// Percent-encodes every byte (`%XX`).
fn url_encode_bytes(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 3);

    for byte in bytes {
        encoded.push('%');
        encoded.push_str(&format!("{byte:02X}"));
    }

    encoded
}

/// Maps a `reqwest` error to a [`SteamError`].
fn map_reqwest_error(error: reqwest::Error, timeout: Duration) -> SteamError {
    if error.is_timeout() {
        SteamError::Timeout(timeout)
    } else if error.is_connect() {
        SteamError::Connection(error.to_string())
    } else {
        SteamError::Other(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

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
    fn check_response_length_rejects_a_declared_length_above_the_cap() {
        assert!(check_response_length(None, 8).is_ok());
        assert!(check_response_length(Some(8), 8).is_ok());
        let error = check_response_length(Some(9), 8).expect_err("over the cap must fail");
        assert!(matches!(
            error,
            SteamError::Malformed(message) if message.contains("Content-Length")
        ));
    }

    /// Sends one raw HTTP response to a single request and returns the
    /// response body read through the capped reader with the given `cap`.
    async fn fetch_with_cap(server_response: String, cap: u64) -> Result<Vec<u8>, SteamError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the test server binds");
        let address = listener
            .local_addr()
            .expect("the test server has an address");

        let server = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };

            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            let _ = socket.write_all(server_response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("the test client builds");
        let response = client
            .get(format!("http://{address}/"))
            .send()
            .await
            .expect("the test server responds");

        let result = read_capped_response_body(response, cap, Duration::from_secs(5)).await;
        let _ = server.await;

        result
    }

    #[tokio::test]
    async fn reads_a_body_within_the_cap() {
        let body = fetch_with_cap(
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_string(),
            8,
        )
        .await
        .expect("a body within the cap is read");

        assert_eq!(b"abc", body.as_slice());
    }

    #[tokio::test]
    async fn rejects_a_declared_length_above_the_cap_before_reading() {
        let error = fetch_with_cap(
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n012345678"
                .to_string(),
            8,
        )
        .await
        .expect_err("an oversized Content-Length is refused");

        assert!(matches!(
            error,
            SteamError::Malformed(message) if message.contains("Content-Length")
        ));
    }

    #[tokio::test]
    async fn bounds_a_chunked_body_without_content_length() {
        let oversized =
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                         5\r\nhello\r\n5\r\nworld\r\n0\r\n\r\n";
        let error = fetch_with_cap(oversized.to_string(), 8)
            .await
            .expect_err("a chunked body over the cap is refused");

        assert!(matches!(
            error,
            SteamError::Malformed(message) if message.contains("maximum allowed size")
        ));

        let within = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                      3\r\nabc\r\n0\r\n\r\n";
        let body = fetch_with_cap(within.to_string(), 8)
            .await
            .expect("a chunked body within the cap is read");

        assert_eq!(b"abc", body.as_slice());
    }

    /// Reads an HTTP request head (through the blank line) from `socket`.
    async fn read_request_head(socket: &mut tokio::net::TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];

        while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
        }

        String::from_utf8_lossy(&buffer).into_owned()
    }

    /// An interface from the default `WebAPI` constructor pointed at `address`.
    fn default_interface(address: std::net::SocketAddr) -> AsyncInterface {
        let base_address = reqwest::Url::parse(&format!("http://{address}/"))
            .expect("the loopback base address is a valid URL");

        WebAPI::get_async_interface_with_base_address(base_address, "ITest", "SECRET_API_KEY")
    }

    async fn assert_redirect_not_followed(interface: &AsyncInterface) {
        match interface.call("GetFoo", 1, &[]).await {
            Err(SteamError::WebApi { status: 302, .. }) => {}
            Err(error) => panic!("the redirect must fail with the redirect status, got: {error}"),
            Ok(_) => panic!("a redirect answer must not be treated as success"),
        }
    }

    #[tokio::test]
    async fn default_client_refuses_a_cross_origin_redirect() {
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the origin listener binds");
        let origin_address = origin.local_addr().expect("the origin address");
        let collector = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the collector listener binds");
        let collector_address = collector.local_addr().expect("the collector address");

        let origin_task = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.expect("the request arrives");
            let _ = read_request_head(&mut socket).await;
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{collector_address}/collect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let collector_task = tokio::spawn(async move {
            match tokio::time::timeout(Duration::from_millis(500), collector.accept()).await {
                Ok(Ok((mut socket, _))) => {
                    let request = read_request_head(&mut socket).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    Some(request)
                }
                _ => None,
            }
        });

        let interface = default_interface(origin_address);
        assert_redirect_not_followed(&interface).await;
        origin_task.await.expect("the origin task completes");

        let collected = collector_task.await.expect("the collector task completes");
        assert!(
            collected.is_none(),
            "the key-bearing request must not reach the redirect target, got: {collected:?}"
        );
    }

    #[tokio::test]
    async fn default_client_refuses_a_same_origin_redirect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the listener binds");
        let address = listener.local_addr().expect("the listener address");

        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.expect("the first request arrives");
            let _ = read_request_head(&mut first).await;
            let _ = first
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = first.shutdown().await;

            match tokio::time::timeout(Duration::from_millis(500), listener.accept()).await {
                Ok(Ok((mut second, _))) => {
                    let request = read_request_head(&mut second).await;
                    let _ = second
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    Some(request)
                }
                _ => None,
            }
        });

        let interface = default_interface(address);
        assert_redirect_not_followed(&interface).await;

        let followed = server.await.expect("the server task completes");
        assert!(
            followed.is_none(),
            "the default Web API client must not follow any redirect, got: {followed:?}"
        );
    }
}
