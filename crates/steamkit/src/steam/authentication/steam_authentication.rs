//! Authenticating with Steam: the credentials and QR code flows.
//!
//! These go through the `Authentication` unified service. prost doesn't
//! generate service clients, so `SteamAuthentication::call_service` sends the
//! request itself and `AuthenticationServiceHandler` matches the response to
//! it by job id.
//!
//! The CM protocol does not authenticate the server during these calls: the
//! checks here (job-name binding, session binding and token claim checks)
//! make a confused reply detectable, but authentication should still only run
//! over an authenticated transport (TLS WebSocket) or with a trusted server
//! list.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use parking_lot::Mutex;
use rsa::{BoxedUint, PublicKey};
use steamkit_protos::steam::{
    CAuthenticationAccessTokenGenerateForAppRequest,
    CAuthenticationAccessTokenGenerateForAppResponse,
    CAuthenticationBeginAuthSessionViaCredentialsRequest,
    CAuthenticationBeginAuthSessionViaCredentialsResponse,
    CAuthenticationBeginAuthSessionViaQrRequest, CAuthenticationBeginAuthSessionViaQrResponse,
    CAuthenticationDeviceDetails, CAuthenticationGetPasswordRsaPublicKeyRequest,
    CAuthenticationGetPasswordRsaPublicKeyResponse, CAuthenticationPollAuthSessionStatusRequest,
    CAuthenticationPollAuthSessionStatusResponse,
    CAuthenticationUpdateAuthSessionWithSteamGuardCodeRequest,
    CAuthenticationUpdateAuthSessionWithSteamGuardCodeResponse, EAuthSessionGuardType,
    EAuthTokenPlatformType, ESessionPersistence, ETokenRenewalType,
};
use tokio::sync::oneshot;

use crate::base::client_msg::{ClientMsgProtobuf, IClientMsg};
use crate::base::generated::steam_language::{EMsg, EResult};
use crate::base::packet_base::{IPacketMsg, PacketClientMsgProtobuf};
use crate::error::SteamError;
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::steam_client::steam_client::SteamClient;
use crate::types::job_id::JobID;
use crate::types::steam_id::SteamID;

use super::access_token_generate_result::AccessTokenGenerateResult;
use super::auth_session::{AuthSession, SessionKind};
use super::auth_session_details::AuthSessionDetails;
use super::authentication_exception::AuthenticationException;
use super::credentials_auth_session::CredentialsAuthSession;
use super::qr_auth_session::{QrAuthSession, QrAuthSessionState};

/// The unified service that handles authentication.
const AUTHENTICATION_SERVICE: &str = "Authentication";

/// The version of the service methods we call.
const AUTHENTICATION_SERVICE_VERSION: u32 = 1;

/// How long a service call waits for its response (the usual 10 second job
/// timeout). It has to give up at some point: if the CM connection is replaced
/// while a request is in flight, the answer never arrives.
const SERVICE_METHOD_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest refresh token accepted, in bytes. Real Steam refresh tokens
/// are a few kilobytes at most.
const MAX_REFRESH_TOKEN_LEN: usize = 8192;

/// The most audience entries read from a refresh token.
const MAX_REFRESH_TOKEN_AUDIENCES: usize = 64;

/// The audience entry every Steam refresh token carries; access tokens don't.
const REFRESH_TOKEN_DERIVE_AUDIENCE: &str = "derive";

/// The refresh-token audience entry for each client platform.
const CLIENT_AUDIENCE: &str = "client";
const WEB_AUDIENCE: &str = "web";
const MOBILE_AUDIENCE: &str = "mobile";

/// Bounds for the RSA public key returned by `GetPasswordRSAPublicKey`.
/// Steam uses 2048-bit keys with a small public exponent; these limits reject
/// weak or oversized peer-supplied keys while leaving headroom.
const MIN_RSA_MODULUS_BITS: usize = 1024;
const MAX_RSA_MODULUS_HEX_LEN: usize = 1024;
const MAX_RSA_EXPONENT_BYTES: usize = 8;

/// The account a started authentication session is expected to end up on,
/// remembered so a poll reply can be checked against it.
#[derive(Clone, Debug)]
struct SessionBinding {
    request_id: Vec<u8>,
    steam_id: Option<u64>,
    account_name: Option<String>,
    platform_audience: Option<&'static str>,
}

/// Remembers the bindings of locally started authentication sessions until
/// the session ends. Bindings are never evicted while a session is active:
/// the poll that ends the session removes its binding, and a poll for an
/// unknown binding is rejected rather than checked without one.
#[derive(Default)]
struct SessionBindings {
    bindings: HashMap<Vec<u8>, SessionBinding>,
}

impl SessionBindings {
    fn remember(&mut self, binding: SessionBinding) {
        self.bindings.insert(binding.request_id.clone(), binding);
    }

    fn find(&self, request_id: &[u8]) -> Option<SessionBinding> {
        self.bindings.get(request_id).cloned()
    }

    fn remove(&mut self, request_id: &[u8]) {
        self.bindings.remove(request_id);
    }
}

/// The refresh-token audience entry for a platform type.
fn platform_audience(platform_type: EAuthTokenPlatformType) -> Option<&'static str> {
    match platform_type {
        EAuthTokenPlatformType::KEAuthTokenPlatformTypeSteamClient => Some(CLIENT_AUDIENCE),
        EAuthTokenPlatformType::KEAuthTokenPlatformTypeWebBrowser => Some(WEB_AUDIENCE),
        EAuthTokenPlatformType::KEAuthTokenPlatformTypeMobileApp => Some(MOBILE_AUDIENCE),
        _ => None,
    }
}

/// The unverified claims of a Steam refresh token needed to bind it to the
/// session it answers.
struct RefreshTokenClaims {
    steam_id: u64,
    audiences: Vec<String>,
}

impl RefreshTokenClaims {
    fn has_audience(&self, audience: &str) -> bool {
        self.audiences.iter().any(|value| value == audience)
    }
}

/// Parses the payload of a refresh token JWT without verifying its signature
/// (the client has no signing key); its claims are only used to check that
/// the token belongs to the session it answers.
fn parse_refresh_token_claims(token: &str) -> Result<RefreshTokenClaims, AuthenticationException> {
    if token.len() > MAX_REFRESH_TOKEN_LEN {
        return Err(AuthenticationException::other(
            "The refresh token is too long.",
        ));
    }

    let mut segments = token.split('.');
    let (Some(_header), Some(payload), Some(_signature), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return Err(AuthenticationException::other(
            "The refresh token is not a JSON web token.",
        ));
    };

    let payload = payload.trim_end_matches('=');
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|error| {
        AuthenticationException::other(format!("Failed to decode the refresh token: {error}"))
    })?;
    let claims: serde_json::Value = serde_json::from_slice(&payload_bytes).map_err(|error| {
        AuthenticationException::other(format!("Failed to parse the refresh token: {error}"))
    })?;

    let subject = match claims.get("sub") {
        Some(serde_json::Value::String(subject)) => subject.clone(),
        Some(serde_json::Value::Number(subject)) => subject.to_string(),
        _ => {
            return Err(AuthenticationException::other(
                "The refresh token has no subject.",
            ))
        }
    };
    let steam_id = subject.parse::<u64>().map_err(|error| {
        AuthenticationException::other(format!(
            "The refresh token subject is not a SteamID: {error}"
        ))
    })?;
    if steam_id == 0 {
        return Err(AuthenticationException::other(
            "The refresh token subject is not a SteamID.",
        ));
    }

    let audiences = match claims.get("aud") {
        Some(serde_json::Value::String(audience)) => vec![audience.clone()],
        Some(serde_json::Value::Array(values)) => {
            if values.len() > MAX_REFRESH_TOKEN_AUDIENCES {
                return Err(AuthenticationException::other(
                    "The refresh token has too many audiences.",
                ));
            }

            let mut audiences = Vec::with_capacity(values.len());
            for value in values {
                let Some(audience) = value.as_str() else {
                    return Err(AuthenticationException::other(
                        "The refresh token has a non-string audience.",
                    ));
                };
                audiences.push(audience.to_string());
            }
            audiences
        }
        _ => {
            return Err(AuthenticationException::other(
                "The refresh token has no audience.",
            ))
        }
    };

    Ok(RefreshTokenClaims {
        steam_id,
        audiences,
    })
}

/// Checks a successful poll reply against the binding of the session it
/// answers. A reply without a refresh token is only a pending status and is
/// accepted as is.
fn validate_poll_response(
    binding: &SessionBinding,
    response: &CAuthenticationPollAuthSessionStatusResponse,
) -> Result<(), AuthenticationException> {
    let refresh_token = response.refresh_token.as_deref().unwrap_or_default();
    if refresh_token.is_empty() {
        return Ok(());
    }

    let claims = parse_refresh_token_claims(refresh_token)?;

    if !claims.has_audience(REFRESH_TOKEN_DERIVE_AUDIENCE) {
        return Err(AuthenticationException::failed(
            "The refresh token is not a Steam refresh token.",
            EResult::Fail,
        ));
    }

    if let Some(expected_steam_id) = binding.steam_id {
        if claims.steam_id != expected_steam_id {
            return Err(AuthenticationException::failed(
                "The refresh token belongs to a different account.",
                EResult::Fail,
            ));
        }
    }

    if let Some(expected_account_name) = &binding.account_name {
        // Steam accepts an email address as the login name, but the poll reply
        // carries the canonical account name, so the two cannot be compared.
        // Steam account names never contain '@', and the bound SteamID plus the
        // token subject and audience still tie the reply to the account.
        if !expected_account_name.contains('@') {
            let Some(account_name) = response.account_name.as_deref() else {
                return Err(AuthenticationException::failed(
                    "The authentication response has no account name.",
                    EResult::Fail,
                ));
            };

            if !account_name.eq_ignore_ascii_case(expected_account_name) {
                return Err(AuthenticationException::failed(
                    "The authentication response belongs to a different account.",
                    EResult::Fail,
                ));
            }
        }
    }

    if let Some(audience) = binding.platform_audience {
        if !claims.has_audience(audience) {
            return Err(AuthenticationException::failed(
                format!("The refresh token is not valid for the requested platform (missing audience \"{audience}\")."),
                EResult::Fail,
            ));
        }
    }

    Ok(())
}

/// Whether a validated poll response completes the session by handing out a
/// refresh token, so the session's binding can be forgotten.
fn poll_response_completes(response: &CAuthenticationPollAuthSessionStatusResponse) -> bool {
    response
        .refresh_token
        .as_deref()
        .is_some_and(|token| !token.is_empty())
}

/// The raw response of a unified service call.
struct RawServiceResponse {
    result: EResult,
    body: Vec<u8>,
}

/// A call waiting for its response, and the job name its response must carry.
struct PendingRequest {
    job_name: String,
    sender: oneshot::Sender<RawServiceResponse>,
}

/// Unified service calls waiting for their response.
#[derive(Clone, Default)]
struct PendingRequests {
    requests: Arc<Mutex<HashMap<JobID, PendingRequest>>>,
}

impl PendingRequests {
    /// Registers a call that's waiting for its response.
    fn insert(&self, job_id: JobID, job_name: String, sender: oneshot::Sender<RawServiceResponse>) {
        self.requests
            .lock()
            .insert(job_id, PendingRequest { job_name, sender });
    }

    /// Removes a call that won't be answered anymore.
    fn remove(&self, job_id: JobID) {
        self.requests.lock().remove(&job_id);
    }

    /// Hands a response to the caller waiting for it.
    fn complete(&self, job_id: JobID, job_name: &str, response: RawServiceResponse) {
        let mut requests = self.requests.lock();

        let Some(request) = requests.remove(&job_id) else {
            return;
        };

        // The response must name the method the call was made to: a reply for
        // any other service or method is not an answer to this call. Keep the
        // pending call so the legitimate response can still complete it.
        if request.job_name != job_name {
            requests.insert(job_id, request);
            return;
        }

        drop(requests);

        // Fails only if the caller already gave up; nothing to do then.
        let _ = request.sender.send(response);
    }
}

/// Receives the responses of the authentication service.
struct AuthenticationServiceHandler {
    pending: PendingRequests,
}

#[async_trait]
impl ClientMsgHandler for AuthenticationServiceHandler {
    /// Hands the response of a service call to the waiting caller.
    async fn handle_msg(
        &self,
        _client: &SteamClient,
        packet: &dyn IPacketMsg,
    ) -> crate::error::SteamResult<()> {
        if packet.msg_type() != EMsg::ServiceMethodResponse {
            return Ok(());
        }

        if !packet.is_proto() {
            return Ok(());
        }

        let Ok(proto_packet) =
            PacketClientMsgProtobuf::new(packet.msg_type(), packet.get_data().to_vec())
        else {
            return Ok(());
        };

        let header = proto_packet.header();

        let job_id = JobID::from_value(header.proto.jobid_target.unwrap_or(u64::MAX));
        let job_name = header.proto.target_job_name.clone().unwrap_or_default();
        let result = header
            .proto
            .eresult
            .and_then(EResult::from_value)
            .unwrap_or(EResult::Invalid);

        let data = proto_packet.get_data();
        let offset = proto_packet.body_offset() as usize;
        let body = data
            .get(offset..)
            .map(|bytes| bytes.to_vec())
            .unwrap_or_default();

        self.pending
            .complete(job_id, &job_name, RawServiceResponse { result, body });

        Ok(())
    }
}

/// Authenticates with Steam.
pub struct SteamAuthentication {
    client: Weak<SteamClient>,
    pending: PendingRequests,
    session_bindings: Mutex<SessionBindings>,
}

impl std::fmt::Debug for SteamAuthentication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteamAuthentication").finish()
    }
}

impl SteamAuthentication {
    /// Creates the handler and registers the response handler with the client.
    pub fn new(client: Weak<SteamClient>) -> Self {
        let pending = PendingRequests::default();

        if let Some(client) = client.upgrade() {
            let _ = client.add_handler(AuthenticationServiceHandler {
                pending: pending.clone(),
            });
        }

        SteamAuthentication {
            client,
            pending,
            session_bindings: Mutex::new(SessionBindings::default()),
        }
    }

    /// Gets the RSA public key for an account name, used to encrypt the
    /// password.
    pub(crate) async fn get_password_rsa_public_key(
        &self,
        account_name: &str,
    ) -> Result<CAuthenticationGetPasswordRsaPublicKeyResponse, AuthenticationException> {
        let request = CAuthenticationGetPasswordRsaPublicKeyRequest {
            account_name: Some(account_name.to_string()),
        };

        let (result, body) = self
            .call_service("GetPasswordRSAPublicKey", request)
            .await?;

        if result != EResult::OK {
            return Err(AuthenticationException::failed(
                "Failed to get password public key",
                result,
            ));
        }

        Ok(body)
    }

    /// Generates an access token from a refresh token for a client app audience
    /// (desktop or mobile client). `allow_renewal` lets Steam renew the refresh
    /// token too.
    pub async fn generate_access_token_for_app(
        &self,
        steam_id: SteamID,
        refresh_token: &str,
        allow_renewal: bool,
    ) -> Result<AccessTokenGenerateResult, SteamError> {
        let mut request = CAuthenticationAccessTokenGenerateForAppRequest {
            refresh_token: Some(refresh_token.to_string()),
            steamid: Some(steam_id.convert_to_u64()),
            renewal_type: None,
        };

        if allow_renewal {
            request.renewal_type = Some(ETokenRenewalType::KETokenRenewalTypeAllow as i32);
        }

        let (result, body): (EResult, CAuthenticationAccessTokenGenerateForAppResponse) = self
            .call_service("GenerateAccessTokenForApp", request)
            .await
            .map_err(SteamError::from)?;

        if result != EResult::OK {
            return Err(AuthenticationException::failed("Failed to generate token", result).into());
        }

        Ok(AccessTokenGenerateResult::from_response(&body))
    }

    /// Binds a started QR session to its request id. A response without a
    /// request id is rejected: without a binding, every poll of the returned
    /// session would fail as unknown.
    fn bind_qr_session(
        &self,
        request_id: Vec<u8>,
        platform_type: EAuthTokenPlatformType,
    ) -> Result<(), AuthenticationException> {
        if request_id.is_empty() {
            return Err(AuthenticationException::other(
                "The authentication response is missing the request id.",
            ));
        }

        self.session_bindings.lock().remember(SessionBinding {
            request_id,
            steam_id: None,
            account_name: None,
            platform_audience: platform_audience(platform_type),
        });

        Ok(())
    }

    /// Starts authenticating with a QR code.
    pub async fn begin_auth_session_via_qr(
        &self,
        details: &AuthSessionDetails,
    ) -> Result<QrAuthSession, SteamError> {
        let client = self.client.upgrade().ok_or_else(|| {
            SteamError::Connection("The SteamClient instance has been dropped.".to_string())
        })?;

        if !client.is_connected() {
            return Err(SteamError::InvalidArgument(
                "The SteamClient instance must be connected.".to_string(),
            ));
        }

        let request = CAuthenticationBeginAuthSessionViaQrRequest {
            website_id: details.website_id.clone(),
            device_details: Some(device_details(details)),
            ..Default::default()
        };

        let (result, body): (EResult, CAuthenticationBeginAuthSessionViaQrResponse) = self
            .call_service("BeginAuthSessionViaQR", request)
            .await
            .map_err(SteamError::from)?;

        if result != EResult::OK {
            return Err(
                AuthenticationException::failed("Failed to begin QR auth session", result).into(),
            );
        }

        let request_id = body.request_id.clone().unwrap_or_default();
        self.bind_qr_session(request_id, details.platform_type)
            .map_err(SteamError::from)?;

        let state = Arc::new(QrAuthSessionState::new(
            body.challenge_url.clone().unwrap_or_default(),
        ));

        let session = AuthSession::new(
            Arc::downgrade(&client),
            details.authenticator.clone(),
            body.client_id.unwrap_or_default(),
            body.request_id.clone().unwrap_or_default(),
            body.allowed_confirmations.clone(),
            body.interval.unwrap_or_default(),
            SessionKind::Qr {
                state: state.clone(),
            },
        );

        Ok(QrAuthSession::new(session, state))
    }

    /// Starts authenticating with a username and password.
    pub async fn begin_auth_session_via_credentials(
        &self,
        details: &AuthSessionDetails,
    ) -> Result<CredentialsAuthSession, SteamError> {
        let client = self.client.upgrade().ok_or_else(|| {
            SteamError::Connection("The SteamClient instance has been dropped.".to_string())
        })?;

        let (Some(username), Some(password)) = (&details.username, &details.password) else {
            return Err(SteamError::InvalidArgument(
                "BeginAuthSessionViaCredentials requires a username and password to be set in 'details'.".to_string(),
            ));
        };

        if username.is_empty() || password.is_empty() {
            return Err(SteamError::InvalidArgument(
                "BeginAuthSessionViaCredentials requires a username and password to be set in 'details'.".to_string(),
            ));
        }

        if !client.is_connected() {
            return Err(SteamError::InvalidArgument(
                "The SteamClient instance must be connected.".to_string(),
            ));
        }

        // Encrypt the password.
        let public_key = self
            .get_password_rsa_public_key(username)
            .await
            .map_err(SteamError::from)?;

        let encrypted_password =
            encrypt_password(&public_key, password).map_err(SteamError::from)?;

        let request = CAuthenticationBeginAuthSessionViaCredentialsRequest {
            account_name: Some(username.clone()),
            persistence: Some(if details.is_persistent_session {
                ESessionPersistence::KESessionPersistencePersistent as i32
            } else {
                ESessionPersistence::KESessionPersistenceEphemeral as i32
            }),
            website_id: details.website_id.clone(),
            guard_data: details.guard_data.clone(),
            encrypted_password: Some(BASE64_STANDARD.encode(&encrypted_password)),
            encryption_timestamp: public_key.timestamp,
            device_details: Some(device_details(details)),
            ..Default::default()
        };

        let (result, body): (
            EResult,
            CAuthenticationBeginAuthSessionViaCredentialsResponse,
        ) = self
            .call_service("BeginAuthSessionViaCredentials", request)
            .await
            .map_err(SteamError::from)?;

        // InvalidPassword, ServiceUnavailable, InvalidParam or RateLimitExceeded.
        if result != EResult::OK {
            return Err(AuthenticationException::failed("Authentication failed", result).into());
        }

        let steam_id = body.steamid.unwrap_or_default();
        let request_id = body.request_id.clone().unwrap_or_default();

        if steam_id == 0 || request_id.is_empty() {
            return Err(AuthenticationException::other(
                "The authentication response is missing the account or request id.",
            )
            .into());
        }

        // Bind the rest of the login to the account and name this session was
        // started for, so a later poll reply can be checked against them.
        self.session_bindings.lock().remember(SessionBinding {
            request_id,
            steam_id: Some(steam_id),
            account_name: Some(username.clone()),
            platform_audience: platform_audience(details.platform_type),
        });

        let session = AuthSession::new(
            Arc::downgrade(&client),
            details.authenticator.clone(),
            body.client_id.unwrap_or_default(),
            body.request_id.clone().unwrap_or_default(),
            body.allowed_confirmations.clone(),
            body.interval.unwrap_or_default(),
            SessionKind::Credentials {
                steam_id: SteamID::from_id(steam_id),
            },
        );

        Ok(CredentialsAuthSession::new(session))
    }

    /// Polls the status of an authentication session.
    pub(crate) async fn poll_auth_session_status(
        &self,
        client_id: u64,
        request_id: Vec<u8>,
    ) -> Result<CAuthenticationPollAuthSessionStatusResponse, AuthenticationException> {
        let Some(binding) = self.session_bindings.lock().find(&request_id) else {
            return Err(AuthenticationException::failed(
                "The authentication session is not known.",
                EResult::Fail,
            ));
        };

        let request = CAuthenticationPollAuthSessionStatusRequest {
            client_id: Some(client_id),
            request_id: Some(request_id.clone()),
            ..Default::default()
        };

        let (result, body) = self.call_service("PollAuthSessionStatus", request).await?;

        // Expired, FileNotFound or Fail.
        if result != EResult::OK {
            self.session_bindings.lock().remove(&request_id);
            return Err(AuthenticationException::failed(
                "Failed to poll status",
                result,
            ));
        }

        if let Err(error) = validate_poll_response(&binding, &body) {
            self.session_bindings.lock().remove(&request_id);
            return Err(error);
        }

        if poll_response_completes(&body) {
            self.session_bindings.lock().remove(&request_id);
        }

        Ok(body)
    }

    /// Sends a Steam Guard code for an authentication session.
    pub(crate) async fn send_steam_guard_code(
        &self,
        client_id: u64,
        steam_id: SteamID,
        code: &str,
        code_type: EAuthSessionGuardType,
    ) -> Result<(), AuthenticationException> {
        let request = CAuthenticationUpdateAuthSessionWithSteamGuardCodeRequest {
            client_id: Some(client_id),
            steamid: Some(steam_id.convert_to_u64()),
            code: Some(code.to_string()),
            code_type: Some(code_type as i32),
        };

        let (result, _body): (
            EResult,
            CAuthenticationUpdateAuthSessionWithSteamGuardCodeResponse,
        ) = self
            .call_service("UpdateAuthSessionWithSteamGuardCode", request)
            .await?;

        // Seen: InvalidLoginAuthCode, TwoFactorCodeMismatch, Expired and
        // DuplicateRequest. DuplicateRequest happens when the prompt was already
        // accepted in the mobile app; the next poll succeeds, so it's not an error.
        if result != EResult::OK && result != EResult::DuplicateRequest {
            return Err(AuthenticationException::failed(
                "Failed to send steam guard code",
                result,
            ));
        }

        Ok(())
    }

    /// Calls a method of the `Authentication` unified service.
    async fn call_service<Req, Resp>(
        &self,
        method: &str,
        request: Req,
    ) -> Result<(EResult, Resp), AuthenticationException>
    where
        Req: prost::Message + Default,
        Resp: prost::Message + Default,
    {
        let client = self.client.upgrade().ok_or_else(|| {
            AuthenticationException::other("The SteamClient instance has been dropped.")
        })?;

        let job_id = client.get_next_job_id();
        let (sender, receiver) = oneshot::channel();
        let job_name =
            format!("{AUTHENTICATION_SERVICE}.{method}#{AUTHENTICATION_SERVICE_VERSION}");
        self.pending.insert(job_id, job_name.clone(), sender);

        let e_msg = if client.steam_id().is_some() {
            EMsg::ServiceMethodCallFromClient
        } else {
            EMsg::ServiceMethodCallFromClientNonAuthed
        };

        let mut msg = ClientMsgProtobuf::<Req>::with_payload_reserve(e_msg, 64);
        msg.set_source_job_id(job_id);
        msg.header_mut().proto.target_job_name = Some(job_name);
        msg.set_body(request);

        if let Err(error) = client.send(&msg) {
            self.pending.remove(job_id);

            return Err(AuthenticationException::other(format!(
                "Failed to send the authentication request: {error}"
            )));
        }

        let response = match tokio::time::timeout(SERVICE_METHOD_TIMEOUT, receiver).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => {
                self.pending.remove(job_id);

                return Err(AuthenticationException::other(
                    "The authentication request was cancelled.",
                ));
            }
            Err(_) => {
                self.pending.remove(job_id);

                return Err(AuthenticationException::other(format!(
                    "The authentication request timed out after {} seconds.",
                    SERVICE_METHOD_TIMEOUT.as_secs()
                )));
            }
        };

        let body = Resp::decode(response.body.as_slice()).map_err(|error| {
            AuthenticationException::other(format!(
                "Failed to decode the authentication response: {error}"
            ))
        })?;

        Ok((response.result, body))
    }
}

/// The device details sent with a login request.
fn device_details(details: &AuthSessionDetails) -> CAuthenticationDeviceDetails {
    CAuthenticationDeviceDetails {
        device_friendly_name: details.device_friendly_name.clone(),
        platform_type: Some(details.platform_type as i32),
        os_type: Some(i32::from(details.client_os_type)),
        ..Default::default()
    }
}

/// Returns `bytes` without leading zero bytes.
fn trim_leading_zero_bytes(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len());
    &bytes[start..]
}

/// Encrypts the password with the account's RSA public key (PKCS#1 v1.5).
fn encrypt_password(
    public_key: &CAuthenticationGetPasswordRsaPublicKeyResponse,
    password: &str,
) -> Result<Vec<u8>, AuthenticationException> {
    let modulus_hex = public_key.publickey_mod.as_deref().unwrap_or_default();
    let exponent_hex = public_key.publickey_exp.as_deref().unwrap_or_default();

    if modulus_hex.is_empty() || modulus_hex.len() > MAX_RSA_MODULUS_HEX_LEN {
        return Err(AuthenticationException::other(
            "The RSA public key modulus is missing or too large.",
        ));
    }

    if exponent_hex.is_empty() || exponent_hex.len() > MAX_RSA_EXPONENT_BYTES * 2 {
        return Err(AuthenticationException::other(
            "The RSA public key exponent is missing or too large.",
        ));
    }

    let modulus = hex::decode(modulus_hex).map_err(|error| {
        AuthenticationException::other(format!("Failed to decode the RSA modulus: {error}"))
    })?;

    let exponent = hex::decode(exponent_hex).map_err(|error| {
        AuthenticationException::other(format!("Failed to decode the RSA exponent: {error}"))
    })?;

    let modulus = trim_leading_zero_bytes(&modulus);
    let exponent = trim_leading_zero_bytes(&exponent);

    if modulus.len() * 8 < MIN_RSA_MODULUS_BITS
        || modulus[0] & 0x80 == 0
        || modulus[modulus.len() - 1] & 1 == 0
    {
        return Err(AuthenticationException::other(
            "The RSA public key modulus is not a valid RSA modulus.",
        ));
    }

    if exponent.is_empty()
        || exponent.len() > MAX_RSA_EXPONENT_BYTES
        || exponent[exponent.len() - 1] & 1 == 0
        || (exponent.len() == 1 && exponent[0] < 3)
    {
        return Err(AuthenticationException::other(
            "The RSA public key exponent is not a valid RSA exponent.",
        ));
    }

    let key = PublicKey::new(
        BoxedUint::from_be_slice_vartime(modulus),
        BoxedUint::from_be_slice_vartime(exponent),
    )
    .map_err(|error| {
        AuthenticationException::other(format!("Failed to import the RSA public key: {error}"))
    })?;

    key.pkcs1v15_encrypt(password.as_bytes()).map_err(|error| {
        AuthenticationException::other(format!("Failed to encrypt the password: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOB_NAME: &str = "Authentication.PollAuthSessionStatus#1";

    fn pending_call() -> (PendingRequests, oneshot::Receiver<RawServiceResponse>) {
        let pending = PendingRequests::default();
        let (sender, receiver) = oneshot::channel();
        pending.insert(JobID::from_value(7), JOB_NAME.to_string(), sender);
        (pending, receiver)
    }

    fn response() -> RawServiceResponse {
        RawServiceResponse {
            result: EResult::OK,
            body: vec![1, 2, 3],
        }
    }

    #[test]
    fn a_response_with_the_expected_job_name_completes_the_call() {
        let (pending, mut receiver) = pending_call();
        pending.complete(JobID::from_value(7), JOB_NAME, response());

        let received = receiver.try_recv().expect("the response is delivered");
        assert_eq!(EResult::OK, received.result);
        assert_eq!(vec![1, 2, 3], received.body);
    }

    #[test]
    fn a_response_with_a_foreign_job_name_is_dropped_and_the_call_survives() {
        let (pending, mut receiver) = pending_call();

        pending.complete(
            JobID::from_value(7),
            "Player.GetGamePlayStats#1",
            response(),
        );
        assert!(
            receiver.try_recv().is_err(),
            "the forged response is not delivered"
        );

        pending.complete(JobID::from_value(7), JOB_NAME, response());
        assert!(
            receiver.try_recv().is_ok(),
            "the real response still completes"
        );
    }

    #[test]
    fn a_response_for_an_unknown_job_is_ignored() {
        let (pending, mut receiver) = pending_call();
        pending.complete(JobID::from_value(8), JOB_NAME, response());
        assert!(receiver.try_recv().is_err());
    }

    const ACCOUNT_STEAM_ID: u64 = 76_561_198_000_000_000;

    fn refresh_token(steam_id: u64, audiences: &[&str]) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","typ":"JWT"}"#);
        let claims = serde_json::json!({
            "iss": "steam",
            "sub": steam_id.to_string(),
            "aud": audiences,
        });
        let payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("the claims serialize"));
        format!("{header}.{payload}.signature")
    }

    fn credentials_binding_for(username: &str) -> SessionBinding {
        SessionBinding {
            request_id: vec![1, 2, 3],
            steam_id: Some(ACCOUNT_STEAM_ID),
            account_name: Some(username.to_string()),
            platform_audience: Some(CLIENT_AUDIENCE),
        }
    }

    fn credentials_binding() -> SessionBinding {
        credentials_binding_for("AccountName")
    }

    fn poll_response(
        refresh_token: Option<&str>,
        account_name: Option<&str>,
    ) -> CAuthenticationPollAuthSessionStatusResponse {
        CAuthenticationPollAuthSessionStatusResponse {
            refresh_token: refresh_token.map(str::to_string),
            account_name: account_name.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn a_refresh_token_matching_the_bound_session_is_accepted() {
        let binding = credentials_binding();
        let token = refresh_token(ACCOUNT_STEAM_ID, &["derive", CLIENT_AUDIENCE]);
        let response = poll_response(Some(&token), Some("accountname"));

        assert!(validate_poll_response(&binding, &response).is_ok());
    }

    #[test]
    fn a_poll_response_without_tokens_is_accepted_as_pending() {
        let binding = credentials_binding();
        let response = poll_response(None, None);

        assert!(validate_poll_response(&binding, &response).is_ok());
    }

    #[test]
    fn a_refresh_token_for_another_account_is_rejected() {
        let binding = credentials_binding();
        let token = refresh_token(ACCOUNT_STEAM_ID + 1, &["derive", CLIENT_AUDIENCE]);
        let response = poll_response(Some(&token), Some("AccountName"));

        let error = validate_poll_response(&binding, &response)
            .expect_err("a token for another account must be rejected");
        assert!(
            error.result().is_some(),
            "the rejection must end the poll loop"
        );
    }

    #[test]
    fn a_poll_response_with_another_or_missing_account_name_is_rejected() {
        let binding = credentials_binding();
        let token = refresh_token(ACCOUNT_STEAM_ID, &["derive", CLIENT_AUDIENCE]);

        for account_name in [Some("OtherAccount"), None] {
            let response = poll_response(Some(&token), account_name);
            assert!(
                validate_poll_response(&binding, &response).is_err(),
                "account name {account_name:?} must be rejected"
            );
        }
    }

    #[test]
    fn a_credentials_login_started_with_an_email_accepts_the_canonical_account_name() {
        let binding = credentials_binding_for("player@example.com");
        let token = refresh_token(ACCOUNT_STEAM_ID, &["derive", CLIENT_AUDIENCE]);
        let response = poll_response(Some(&token), Some("CanonicalAccount"));

        assert!(validate_poll_response(&binding, &response).is_ok());
    }

    #[test]
    fn an_email_login_still_requires_the_token_to_match_the_bound_account() {
        let binding = credentials_binding_for("player@example.com");
        let token = refresh_token(ACCOUNT_STEAM_ID + 1, &["derive", CLIENT_AUDIENCE]);
        let response = poll_response(Some(&token), Some("CanonicalAccount"));

        let error = validate_poll_response(&binding, &response)
            .expect_err("a token for another account must still be rejected");
        assert!(error.result().is_some());
    }

    #[test]
    fn an_access_token_is_not_accepted_as_a_refresh_token() {
        let binding = credentials_binding();
        let token = refresh_token(ACCOUNT_STEAM_ID, &[CLIENT_AUDIENCE]);
        let response = poll_response(Some(&token), Some("AccountName"));

        assert!(validate_poll_response(&binding, &response).is_err());
    }

    #[test]
    fn a_refresh_token_for_another_platform_is_rejected() {
        let binding = credentials_binding();
        let token = refresh_token(ACCOUNT_STEAM_ID, &["derive", WEB_AUDIENCE]);
        let response = poll_response(Some(&token), Some("AccountName"));

        assert!(validate_poll_response(&binding, &response).is_err());
    }

    #[test]
    fn a_qr_binding_checks_the_audience_but_has_no_account_to_compare() {
        let binding = SessionBinding {
            request_id: vec![4, 5, 6],
            steam_id: None,
            account_name: None,
            platform_audience: Some(MOBILE_AUDIENCE),
        };
        let token = refresh_token(ACCOUNT_STEAM_ID, &["derive", MOBILE_AUDIENCE]);
        let response = poll_response(Some(&token), None);

        assert!(validate_poll_response(&binding, &response).is_ok());

        let wrong_platform = refresh_token(ACCOUNT_STEAM_ID, &["derive", CLIENT_AUDIENCE]);
        let response = poll_response(Some(&wrong_platform), None);
        assert!(validate_poll_response(&binding, &response).is_err());
    }

    #[test]
    fn malformed_refresh_tokens_are_rejected() {
        let binding = credentials_binding();
        let oversized = format!("{}.{}.sig", "a", "b".repeat(MAX_REFRESH_TOKEN_LEN));

        for token in [
            "not-a-jwt".to_string(),
            "a.b".to_string(),
            "a.b.c.d".to_string(),
            "a.!!!.c".to_string(),
            "a.b.sig".to_string(),
            oversized,
        ] {
            let response = poll_response(Some(&token), Some("AccountName"));
            assert!(
                validate_poll_response(&binding, &response).is_err(),
                "token {token:?} must be rejected"
            );
        }
    }

    #[test]
    fn session_bindings_are_not_evicted_when_many_sessions_start() {
        let mut bindings = SessionBindings::default();
        bindings.remember(credentials_binding());

        for index in 0..256u32 {
            bindings.remember(SessionBinding {
                request_id: index.to_be_bytes().to_vec(),
                steam_id: Some(ACCOUNT_STEAM_ID + u64::from(index) + 1),
                account_name: Some(format!("Account{index}")),
                platform_audience: Some(CLIENT_AUDIENCE),
            });
        }

        let found = bindings
            .find(&[1, 2, 3])
            .expect("the first binding must not be evicted");
        assert_eq!(Some(ACCOUNT_STEAM_ID), found.steam_id);
        assert_eq!(Some("AccountName"), found.account_name.as_deref());
    }

    #[test]
    fn session_bindings_are_removed_for_a_terminal_poll() {
        let mut bindings = SessionBindings::default();
        bindings.remember(credentials_binding());

        bindings.remove(&[1, 2, 3]);

        assert!(bindings.find(&[1, 2, 3]).is_none());
        assert!(bindings.find(&[9, 9, 9]).is_none());
    }

    #[test]
    fn poll_response_completes_only_when_it_carries_a_refresh_token() {
        let token = refresh_token(ACCOUNT_STEAM_ID, &["derive", CLIENT_AUDIENCE]);

        assert!(poll_response_completes(&poll_response(
            Some(&token),
            Some("AccountName")
        )));
        assert!(!poll_response_completes(&poll_response(None, None)));
        assert!(!poll_response_completes(&poll_response(Some(""), None)));
    }

    #[test]
    fn a_qr_response_without_a_request_id_is_rejected_without_a_binding() {
        let client = SteamClient::new();
        let authentication = SteamAuthentication::new(Arc::downgrade(&client));

        let error = match authentication.bind_qr_session(
            Vec::new(),
            EAuthTokenPlatformType::KEAuthTokenPlatformTypeMobileApp,
        ) {
            Err(error) => error,
            Ok(()) => panic!("a QR response without a request id must be rejected"),
        };

        assert!(error.result().is_none());
        assert!(authentication.session_bindings.lock().find(&[]).is_none());
    }

    #[test]
    fn a_qr_response_with_a_request_id_is_bound_for_polling() {
        let client = SteamClient::new();
        let authentication = SteamAuthentication::new(Arc::downgrade(&client));
        let request_id = vec![4, 5, 6];

        authentication
            .bind_qr_session(
                request_id.clone(),
                EAuthTokenPlatformType::KEAuthTokenPlatformTypeMobileApp,
            )
            .expect("a QR response with a request id must be accepted");

        let binding = authentication
            .session_bindings
            .lock()
            .find(&request_id)
            .expect("the QR binding must be remembered");
        assert_eq!(None, binding.steam_id);
        assert_eq!(None, binding.account_name);
        assert_eq!(Some(MOBILE_AUDIENCE), binding.platform_audience);
    }

    #[tokio::test]
    async fn a_poll_for_an_unknown_request_id_is_rejected() {
        let client = SteamClient::new();
        let authentication = SteamAuthentication::new(Arc::downgrade(&client));

        let error = match authentication
            .poll_auth_session_status(1, vec![9, 9, 9])
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("an unknown session must be rejected"),
        };

        assert_eq!(
            Some(EResult::Fail),
            error.result(),
            "the rejection must end the poll loop"
        );
    }

    fn rsa_response(
        modulus_hex: &str,
        exponent_hex: &str,
    ) -> CAuthenticationGetPasswordRsaPublicKeyResponse {
        CAuthenticationGetPasswordRsaPublicKeyResponse {
            publickey_mod: Some(modulus_hex.to_string()),
            publickey_exp: Some(exponent_hex.to_string()),
            timestamp: None,
        }
    }

    /// A 256-byte odd modulus with the top bit set, in hex.
    fn valid_modulus_hex() -> String {
        format!("c{}1", "0".repeat(510))
    }

    #[test]
    fn a_well_formed_rsa_key_encrypts_the_password() {
        let key = rsa_response(&valid_modulus_hex(), "010001");

        let encrypted = encrypt_password(&key, "password").expect("the key is accepted");

        assert_eq!(256, encrypted.len());
        assert_ne!(b"password".as_slice(), encrypted.as_slice());
    }

    #[test]
    fn a_leading_zero_byte_in_the_modulus_is_tolerated() {
        let key = rsa_response(&format!("00{}", valid_modulus_hex()), "010001");

        let encrypted = encrypt_password(&key, "password").expect("the key is accepted");

        assert_eq!(256, encrypted.len());
    }

    #[test]
    fn malformed_rsa_moduli_are_rejected() {
        let short = format!("c{}1", "0".repeat(62)); // 32 bytes, below the minimum
        let no_top_bit = format!("4{}1", "0".repeat(510));
        let even = format!("c{}0", "0".repeat(510));
        let even_with_leading_zero = format!("00c{}0", "0".repeat(510));
        let too_large = valid_modulus_hex().repeat(3);
        let zeros = "0".repeat(512);

        for modulus in [
            String::new(),
            short,
            no_top_bit,
            even,
            even_with_leading_zero,
            too_large,
            zeros,
            "zz".to_string(),
        ] {
            let key = rsa_response(&modulus, "010001");
            assert!(
                encrypt_password(&key, "password").is_err(),
                "modulus {modulus:?} must be rejected"
            );
        }
    }

    #[test]
    fn malformed_rsa_exponents_are_rejected() {
        let modulus = valid_modulus_hex();

        for exponent in [
            String::new(),
            "0".to_string(),
            "01".to_string(),                 // exponent 1
            "02".to_string(),                 // even
            "010000".to_string(),             // even
            "010001000000000000".to_string(), // too long
            "zz".to_string(),
        ] {
            let key = rsa_response(&modulus, &exponent);
            assert!(
                encrypt_password(&key, "password").is_err(),
                "exponent {exponent:?} must be rejected"
            );
        }
    }
}
