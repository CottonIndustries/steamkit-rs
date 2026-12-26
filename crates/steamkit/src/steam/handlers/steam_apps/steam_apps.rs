//! Interacting with apps and packages: licenses, PICS, depot keys and so on.
//!
//! Requests are `async fn`s returning the response callback.
//! [`SteamApps::pics_get_product_info`] can get several responses, so it
//! returns a [`ResultSet`].

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use steamkit_protos::steam::{
    c_msg_client_pics_product_info_request, CMsgClientCheckAppBetaPassword,
    CMsgClientGetAppOwnershipTicket, CMsgClientGetDepotDecryptionKey,
    CMsgClientPicsAccessTokenRequest, CMsgClientPicsChangesSinceRequest,
    CMsgClientPicsPrivateBetaRequest, CMsgClientPicsProductInfoRequest,
    CMsgClientRequestFreeLicense,
};

use crate::base::client_msg::{ClientMsg, ClientMsgProtobuf, IClientMsg};
use crate::base::generated::steam_language::internal::MsgClientGetLegacyGameKey;
use crate::base::generated::steam_language::EMsg;
use crate::base::packet_base::IPacketMsg;
use crate::error::{SteamError, SteamResult};
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::steam_client::async_job_manager::MAX_RESULTS_PER_JOB;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::steam::steam_client::steam_client::SteamClient;
use crate::types::job_id::ResultSet;

use super::callbacks::{
    AppOwnershipTicketCallback, CheckAppBetaPasswordCallback, DepotKeyCallback,
    FreeLicenseCallback, GameConnectTokensCallback, GuestPassListCallback, LegacyGameKeyCallback,
    LicenseListCallback, PICSChangesCallback, PICSProductInfoCallback, PICSTokensCallback,
    PrivateBetaCallback, PurchaseResponseCallback, RedeemGuestPassResponseCallback,
    VACStatusCallback,
};

/// The most app and package entries one PICS request may accumulate across
/// all of its responses. Steam answers with one response per requested
/// product, so this matches the job manager's per-job result cap; this covers
/// library-wide requests while bounding what a hostile CM can retain for one
/// job. Exceeding it (or receiving a response truncated because a single list,
/// including the unknown app/package id lists, had more than 16,384 entries)
/// ends the request with `SteamError::Malformed` and drops the partial results.
pub(crate) const MAX_PICS_PRODUCTS_PER_REQUEST: usize = MAX_RESULTS_PER_JOB;

/// The most decoded PICS product bytes one request may accumulate across all
/// of its responses. A wire frame is capped at 16 MiB, but a decoded
/// key-value tree can be larger than its frame and a request may receive many
/// responses, so the product count cap alone does not bound memory. 64 MiB
/// matches the crate's decompressed-payload caps and allows four max-size wire
/// frames' worth of *estimated* retained bytes. Exceeding it ends the request
/// with `SteamError::Malformed` and drops the partial results.
pub(crate) const MAX_PICS_BYTES_PER_REQUEST: usize = 64 * 1024 * 1024;

/// Records the product count and retained bytes of one PICS response against
/// the request's budgets. Returns `true` when the response finishes the job:
/// either the peer said no more responses are pending, or a budget was
/// exceeded (in which case `exceeded` is set and the caller fails the request).
fn record_pics_response(
    accumulated: &AtomicUsize,
    accumulated_bytes: &AtomicUsize,
    exceeded: &AtomicBool,
    apps: usize,
    packages: usize,
    bytes: usize,
    response_pending: bool,
) -> bool {
    let entries = apps.saturating_add(packages);
    let total = accumulated
        .fetch_add(entries, Ordering::Relaxed)
        .saturating_add(entries);
    let mut current_bytes = accumulated_bytes.load(Ordering::Relaxed);
    let total_bytes = loop {
        let next_bytes = current_bytes.saturating_add(bytes);
        match accumulated_bytes.compare_exchange_weak(
            current_bytes,
            next_bytes,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break next_bytes,
            Err(observed) => current_bytes = observed,
        }
    };

    if total > MAX_PICS_PRODUCTS_PER_REQUEST || total_bytes > MAX_PICS_BYTES_PER_REQUEST {
        exceeded.store(true, Ordering::Relaxed);
        return true;
    }

    !response_pending
}

/// Applies one PICS response to the request's state. Returns `true` when the
/// response finishes the job: a truncated response, the end of the response
/// stream (`response_pending == false`), or a budget being exceeded (in which
/// case `exceeded` is set and the caller fails the request).
fn pics_response_finishes_job(
    accumulated: &AtomicUsize,
    accumulated_bytes: &AtomicUsize,
    exceeded: &AtomicBool,
    callback: &PICSProductInfoCallback,
) -> bool {
    if callback.is_truncated() {
        exceeded.store(true, Ordering::Relaxed);
        return true;
    }

    record_pics_response(
        accumulated,
        accumulated_bytes,
        exceeded,
        callback.apps().len(),
        callback.packages().len(),
        callback.retained_bytes(),
        callback.response_pending(),
    )
}

/// Builds the error returned when a PICS request exceeds a product or byte
/// budget or receives a list truncated at the per-list entry cap.
fn pics_budget_error() -> SteamError {
    SteamError::Malformed(format!(
        "PICS product info exceeded its product/byte budget or was truncated (limits: {MAX_PICS_PRODUCTS_PER_REQUEST} products, {MAX_PICS_BYTES_PER_REQUEST} bytes)"
    ))
}

/// A PICS request, for [`SteamApps::pics_get_product_info`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PICSRequest {
    id: u32,
    access_token: u64,
}

impl PICSRequest {
    /// Creates a product info request for an app or package id and its access token.
    pub fn new(id: u32, access_token: u64) -> Self {
        Self { id, access_token }
    }

    /// The id of the app or package being requested.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Sets the id of the app or package being requested.
    pub fn set_id(&mut self, id: u32) {
        self.id = id;
    }

    /// The access token associated with the request.
    pub fn access_token(&self) -> u64 {
        self.access_token
    }

    /// Sets the access token associated with the request.
    pub fn set_access_token(&mut self, access_token: u64) {
        self.access_token = access_token;
    }
}

/// Interacts with apps and packages on the Steam network.
pub struct SteamApps {
    client: Weak<SteamClient>,
}

impl std::fmt::Debug for SteamApps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteamApps").finish()
    }
}

impl SteamApps {
    /// Creates the handler and stores a weak back-reference to the client.
    pub fn new(client: &Arc<SteamClient>) -> Self {
        Self {
            client: Arc::downgrade(client),
        }
    }

    /// Upgrades the weak client reference.
    fn client(&self) -> SteamResult<Arc<SteamClient>> {
        self.client
            .upgrade()
            .ok_or_else(|| SteamError::Connection("SteamClient has been dropped".to_string()))
    }

    /// Requests an app ownership ticket for the specified app id.
    ///
    /// Results are returned in an [`AppOwnershipTicketCallback`].
    pub async fn get_app_ownership_ticket(
        &self,
        appid: u32,
    ) -> SteamResult<AppOwnershipTicketCallback> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientGetAppOwnershipTicket>::new(
            EMsg::ClientGetAppOwnershipTicket,
        );

        request.body_mut().app_id = Some(appid);

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<AppOwnershipTicketCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }

    /// Requests the depot decryption key for a specified depot id.
    ///
    /// Results are returned in a [`DepotKeyCallback`].
    pub async fn get_depot_decryption_key(
        &self,
        depot_id: u32,
        app_id: u32,
    ) -> SteamResult<DepotKeyCallback> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientGetDepotDecryptionKey>::new(
            EMsg::ClientGetDepotDecryptionKey,
        );

        request.body_mut().depot_id = Some(depot_id);
        request.body_mut().app_id = Some(app_id);

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<DepotKeyCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }

    /// Requests PICS access tokens for an app or a package.
    ///
    /// Results are returned in a [`PICSTokensCallback`].
    pub async fn pics_get_access_tokens(
        &self,
        app: Option<u32>,
        package: Option<u32>,
    ) -> SteamResult<PICSTokensCallback> {
        let apps: Vec<u32> = app.into_iter().collect();
        let packages: Vec<u32> = package.into_iter().collect();

        self.pics_get_access_tokens_for_ids(&apps, &packages).await
    }

    /// Requests PICS access tokens for a list of app ids and package ids.
    ///
    /// Results are returned in a [`PICSTokensCallback`].
    pub async fn pics_get_access_tokens_for_ids(
        &self,
        app_ids: &[u32],
        package_ids: &[u32],
    ) -> SteamResult<PICSTokensCallback> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientPicsAccessTokenRequest>::new(
            EMsg::ClientPICSAccessTokenRequest,
        );

        request.body_mut().appids = app_ids.to_vec();
        request.body_mut().packageids = package_ids.to_vec();

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<PICSTokensCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }

    /// Requests the changes for apps and packages since a given change number.
    ///
    /// Results are returned in a [`PICSChangesCallback`].
    pub async fn pics_get_changes_since(
        &self,
        last_change_number: u32,
        send_app_changelist: bool,
        send_package_changelist: bool,
    ) -> SteamResult<PICSChangesCallback> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientPicsChangesSinceRequest>::new(
            EMsg::ClientPICSChangesSinceRequest,
        );

        request.body_mut().since_change_number = Some(last_change_number);
        request.body_mut().send_app_info_changes = Some(send_app_changelist);
        request.body_mut().send_package_info_changes = Some(send_package_changelist);

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<PICSChangesCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }

    /// Requests the product information of an app or a package.
    ///
    /// Results are returned in a [`ResultSet`] of [`PICSProductInfoCallback`].
    ///
    /// # Errors
    ///
    /// Returns [`SteamError::Malformed`] when the responses retain more than
    /// 16,384 products or more than 64 MiB (`MAX_PICS_BYTES_PER_REQUEST`) of
    /// estimated decoded product data across the request, when any single list
    /// in a response has more than 16,384 entries (including the unknown
    /// app/package id lists), or when a response is otherwise truncated; the
    /// partial result set is dropped.
    pub async fn pics_get_product_info(
        &self,
        app: Option<&PICSRequest>,
        package: Option<&PICSRequest>,
        meta_data_only: bool,
    ) -> SteamResult<ResultSet<PICSProductInfoCallback>> {
        let apps: Vec<PICSRequest> = app.into_iter().copied().collect();
        let packages: Vec<PICSRequest> = package.into_iter().copied().collect();

        self.pics_get_product_info_for_ids(&apps, &packages, meta_data_only)
            .await
    }

    /// Requests the product information of a list of apps or packages.
    ///
    /// Results are returned in a [`ResultSet`] of [`PICSProductInfoCallback`].
    ///
    /// # Errors
    ///
    /// Returns [`SteamError::Malformed`] when the responses retain more than
    /// 16,384 products or more than 64 MiB (`MAX_PICS_BYTES_PER_REQUEST`) of
    /// estimated decoded product data across the request, when any single list
    /// in a response has more than 16,384 entries (including the unknown
    /// app/package id lists), or when a response is otherwise truncated; the
    /// partial result set is dropped.
    pub async fn pics_get_product_info_for_ids(
        &self,
        apps: &[PICSRequest],
        packages: &[PICSRequest],
        meta_data_only: bool,
    ) -> SteamResult<ResultSet<PICSProductInfoCallback>> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientPicsProductInfoRequest>::new(
            EMsg::ClientPICSProductInfoRequest,
        );

        {
            let body = request.body_mut();

            for app in apps {
                body.apps
                    .push(c_msg_client_pics_product_info_request::AppInfo {
                        appid: Some(app.id()),
                        access_token: Some(app.access_token()),
                        only_public_obsolete: Some(false),
                    });
            }

            for package in packages {
                body.packages
                    .push(c_msg_client_pics_product_info_request::PackageInfo {
                        packageid: Some(package.id()),
                        access_token: Some(package.access_token()),
                    });
            }

            body.meta_data_only = Some(meta_data_only);
        }

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let accumulated_products = Arc::new(AtomicUsize::new(0));
        let accumulated_bytes = Arc::new(AtomicUsize::new(0));
        let product_limit_exceeded = Arc::new(AtomicBool::new(false));

        let handle = client
            .job_manager()
            .start_job_multiple::<PICSProductInfoCallback>(job_id, {
                let accumulated_products = Arc::clone(&accumulated_products);
                let accumulated_bytes = Arc::clone(&accumulated_bytes);
                let product_limit_exceeded = Arc::clone(&product_limit_exceeded);

                move |callback| {
                    pics_response_finishes_job(
                        &accumulated_products,
                        &accumulated_bytes,
                        &product_limit_exceeded,
                        callback,
                    )
                }
            });

        if !client.is_connected() {
            client.job_manager().fail_job(job_id);
        }

        client.send(&request)?;

        let result = handle.wait().await?;

        if product_limit_exceeded.load(Ordering::Relaxed) {
            return Err(pics_budget_error());
        }

        Ok(result)
    }

    /// Requests a free license for the given app id.
    ///
    /// Results are returned in a [`FreeLicenseCallback`].
    pub async fn request_free_license(&self, app: u32) -> SteamResult<FreeLicenseCallback> {
        self.request_free_licenses(&[app]).await
    }

    /// Requests a free license for the given app ids.
    ///
    /// Results are returned in a [`FreeLicenseCallback`].
    pub async fn request_free_licenses(&self, apps: &[u32]) -> SteamResult<FreeLicenseCallback> {
        let client = self.client()?;

        let mut request =
            ClientMsgProtobuf::<CMsgClientRequestFreeLicense>::new(EMsg::ClientRequestFreeLicense);

        request.body_mut().appids = apps.to_vec();

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<FreeLicenseCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }

    /// Submits a beta password for a given app to retrieve its betas and encryption keys.
    ///
    /// Results are returned in a [`CheckAppBetaPasswordCallback`].
    pub async fn check_app_beta_password(
        &self,
        app: u32,
        password: &str,
    ) -> SteamResult<CheckAppBetaPasswordCallback> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientCheckAppBetaPassword>::new(
            EMsg::ClientCheckAppBetaPassword,
        );

        request.body_mut().app_id = Some(app);
        request.body_mut().betapassword = Some(password.to_string());

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<CheckAppBetaPasswordCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }

    /// Requests the legacy CD game keys of the requested app id.
    ///
    /// Results are returned in a [`LegacyGameKeyCallback`].
    pub async fn get_legacy_game_key(&self, appid: u32) -> SteamResult<LegacyGameKeyCallback> {
        let client = self.client()?;

        let mut request = ClientMsg::<MsgClientGetLegacyGameKey>::new(EMsg::ClientGetLegacyGameKey);

        request.body_mut().app_id = appid;

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<LegacyGameKeyCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }

    /// Requests the private beta section of a given app.
    ///
    /// Results are returned in a [`PrivateBetaCallback`].
    pub async fn pics_get_private_beta(
        &self,
        app: u32,
        access_token: u64,
        branch: &str,
        branch_password_hash: &[u8],
    ) -> SteamResult<PrivateBetaCallback> {
        let client = self.client()?;

        let mut request = ClientMsgProtobuf::<CMsgClientPicsPrivateBetaRequest>::new(
            EMsg::ClientPICSPrivateBetaRequest,
        );

        request.body_mut().appid = Some(app);
        request.body_mut().access_token = Some(access_token);
        request.body_mut().beta_name = Some(branch.to_string());
        request.body_mut().password_hash = Some(branch_password_hash.to_vec());

        let job_id = client.get_next_job_id();
        request.set_source_job_id(job_id);

        let job = client.start_job::<PrivateBetaCallback>(job_id);

        client.send(&request)?;

        job.wait().await
    }
}

#[async_trait]
impl ClientMsgHandler for SteamApps {
    async fn handle_msg(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        let callback: Option<Box<dyn CallbackMsg>> = match packet_msg.msg_type() {
            EMsg::ClientLicenseList => {
                Some(Box::new(LicenseListCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientRequestFreeLicenseResponse => {
                Some(Box::new(FreeLicenseCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientPurchaseResponse => {
                Some(Box::new(PurchaseResponseCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientRedeemGuestPassResponse => Some(Box::new(
                RedeemGuestPassResponseCallback::from_packet(packet_msg)?,
            )),
            EMsg::ClientGameConnectTokens => Some(Box::new(
                GameConnectTokensCallback::from_packet(packet_msg)?,
            )),
            EMsg::ClientVACBanStatus => Some(Box::new(VACStatusCallback::from_packet(packet_msg)?)),
            EMsg::ClientGetAppOwnershipTicketResponse => Some(Box::new(
                AppOwnershipTicketCallback::from_packet(packet_msg)?,
            )),
            EMsg::ClientGetDepotDecryptionKeyResponse => {
                Some(Box::new(DepotKeyCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientGetLegacyGameKeyResponse => {
                Some(Box::new(LegacyGameKeyCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientPICSAccessTokenResponse => {
                Some(Box::new(PICSTokensCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientPICSChangesSinceResponse => {
                Some(Box::new(PICSChangesCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientPICSProductInfoResponse => {
                Some(Box::new(PICSProductInfoCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientUpdateGuestPassesList => {
                Some(Box::new(GuestPassListCallback::from_packet(packet_msg)?))
            }
            EMsg::ClientCheckAppBetaPasswordResponse => Some(Box::new(
                CheckAppBetaPasswordCallback::from_packet(packet_msg)?,
            )),
            EMsg::ClientPICSPrivateBetaResponse => {
                Some(Box::new(PrivateBetaCallback::from_packet(packet_msg)?))
            }
            // Not a message we handle.
            _ => None,
        };

        if let Some(callback) = callback {
            client.post_callback(callback);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pics_product_info_packet(
        apps: Vec<steamkit_protos::steam::c_msg_client_pics_product_info_response::AppInfo>,
        response_pending: bool,
    ) -> crate::base::packet_base::PacketClientMsgProtobuf {
        let body = steamkit_protos::steam::CMsgClientPicsProductInfoResponse {
            apps,
            response_pending: Some(response_pending),
            ..Default::default()
        };
        let mut message = ClientMsgProtobuf::<
            steamkit_protos::steam::CMsgClientPicsProductInfoResponse,
        >::new(EMsg::ClientPICSProductInfoResponse);
        message.set_body(body);
        crate::base::packet_base::PacketClientMsgProtobuf::new(
            EMsg::ClientPICSProductInfoResponse,
            message.serialize(),
        )
        .expect("the crafted message serializes to a valid packet")
    }

    #[test]
    fn pics_budget_finishes_on_the_final_response() {
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(0);
        let exceeded = AtomicBool::new(false);

        assert!(!record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            2,
            1,
            128,
            true
        ));
        assert!(!exceeded.load(Ordering::Relaxed));
        assert!(record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            1,
            0,
            64,
            false
        ));
        assert!(!exceeded.load(Ordering::Relaxed));
        assert_eq!(4, accumulated.load(Ordering::Relaxed));
        assert_eq!(192, accumulated_bytes.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_budget_finishes_early_and_flags_when_exceeded() {
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(0);
        let exceeded = AtomicBool::new(false);

        assert!(!record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            MAX_PICS_PRODUCTS_PER_REQUEST,
            0,
            0,
            true
        ));
        assert!(!exceeded.load(Ordering::Relaxed));

        // One more entry pushes the request over its total budget; the job is
        // finished early and the caller turns it into a Malformed error.
        assert!(record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            1,
            0,
            0,
            true
        ));
        assert!(exceeded.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_budget_counts_apps_and_packages_together() {
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(0);
        let exceeded = AtomicBool::new(false);

        assert!(!record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            MAX_PICS_PRODUCTS_PER_REQUEST - 10,
            5,
            0,
            true
        ));
        assert!(!exceeded.load(Ordering::Relaxed));

        assert!(record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            3,
            3,
            0,
            true
        ));
        assert!(exceeded.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_budget_allows_more_than_1024_products() {
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(0);
        let exceeded = AtomicBool::new(false);

        for _ in 0..1024 {
            assert!(!record_pics_response(
                &accumulated,
                &accumulated_bytes,
                &exceeded,
                1,
                0,
                1,
                true
            ));
        }
        assert!(!exceeded.load(Ordering::Relaxed));

        assert!(record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            1,
            0,
            1,
            false
        ));
        assert!(!exceeded.load(Ordering::Relaxed));
        assert_eq!(1025, accumulated.load(Ordering::Relaxed));
        assert_eq!(1025, accumulated_bytes.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_byte_budget_finishes_early_and_flags_when_exceeded() {
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(0);
        let exceeded = AtomicBool::new(false);

        assert!(!record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            1,
            0,
            MAX_PICS_BYTES_PER_REQUEST,
            true
        ));
        assert!(!exceeded.load(Ordering::Relaxed));

        // One more byte pushes the request over its byte budget; the job is
        // finished early and the caller turns it into a Malformed error.
        assert!(record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            1,
            0,
            1,
            true
        ));
        assert!(exceeded.load(Ordering::Relaxed));
        assert_eq!(
            MAX_PICS_BYTES_PER_REQUEST + 1,
            accumulated_bytes.load(Ordering::Relaxed)
        );
        assert_eq!(2, accumulated.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_byte_budget_accepts_four_max_wire_frames_of_estimated_bytes() {
        // Pins the budget arithmetic: four 16 MiB wire frames' worth of
        // *estimated* retained bytes equals the 64 MiB budget. Real decoded
        // data can be larger than its frame, so this does not claim four real
        // max-size responses fit.
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(0);
        let exceeded = AtomicBool::new(false);
        let frame = 16 * 1024 * 1024;

        for _ in 0..4 {
            assert!(!record_pics_response(
                &accumulated,
                &accumulated_bytes,
                &exceeded,
                1,
                0,
                frame,
                true
            ));
        }
        assert!(!exceeded.load(Ordering::Relaxed));
        assert_eq!(4, accumulated.load(Ordering::Relaxed));
        assert_eq!(
            MAX_PICS_BYTES_PER_REQUEST,
            accumulated_bytes.load(Ordering::Relaxed)
        );

        assert!(record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            1,
            0,
            frame,
            true
        ));
        assert!(exceeded.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_byte_budget_saturates_instead_of_wrapping() {
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(usize::MAX - 10);
        let exceeded = AtomicBool::new(false);

        assert!(record_pics_response(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            1,
            0,
            100,
            true
        ));
        assert!(exceeded.load(Ordering::Relaxed));
        assert_eq!(usize::MAX, accumulated_bytes.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_budget_error_is_malformed() {
        match pics_budget_error() {
            SteamError::Malformed(message) => {
                assert!(message.contains("truncated"), "unexpected error: {message}");
                assert!(
                    message.contains(&MAX_PICS_PRODUCTS_PER_REQUEST.to_string()),
                    "unexpected error: {message}"
                );
                assert!(
                    message.contains(&MAX_PICS_BYTES_PER_REQUEST.to_string()),
                    "unexpected error: {message}"
                );
            }
            other => panic!("expected Malformed, got: {other:?}"),
        }
    }

    #[test]
    fn pics_truncated_response_finishes_the_job_and_flags_the_request() {
        let apps = (0..=(MAX_PICS_PRODUCTS_PER_REQUEST as u32))
            .map(
                |appid| steamkit_protos::steam::c_msg_client_pics_product_info_response::AppInfo {
                    appid: Some(appid),
                    sha: Some(vec![1]),
                    buffer: Some(vec![0]),
                    size: Some(1),
                    missing_token: Some(false),
                    ..Default::default()
                },
            )
            .collect();
        let packet = pics_product_info_packet(apps, false);

        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");
        assert!(callback.is_truncated());

        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(0);
        let exceeded = AtomicBool::new(false);
        assert!(pics_response_finishes_job(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            &callback
        ));
        assert!(exceeded.load(Ordering::Relaxed));
    }

    #[test]
    fn pics_callback_bytes_are_counted_against_the_request_budget() {
        let value = "x".repeat(64 * 1024);
        let buffer = format!("\"root\" {{ \"changelist\" \"{value}\" }}").into_bytes();
        let apps = vec![
            steamkit_protos::steam::c_msg_client_pics_product_info_response::AppInfo {
                appid: Some(7),
                sha: Some(vec![1]),
                buffer: Some(buffer),
                size: Some(1),
                missing_token: Some(false),
                ..Default::default()
            },
        ];
        let packet = pics_product_info_packet(apps, true);
        let callback = PICSProductInfoCallback::from_packet(&packet).expect("the response decodes");
        let bytes = callback.retained_bytes();
        assert!(
            bytes >= value.len(),
            "the large changelist must be charged: {bytes} < {}",
            value.len()
        );

        // Reaching the byte budget exactly is still allowed.
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(MAX_PICS_BYTES_PER_REQUEST - bytes);
        let exceeded = AtomicBool::new(false);
        assert!(!pics_response_finishes_job(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            &callback
        ));
        assert!(!exceeded.load(Ordering::Relaxed));

        // One more byte ends the job and flags the request.
        let accumulated = AtomicUsize::new(0);
        let accumulated_bytes = AtomicUsize::new(MAX_PICS_BYTES_PER_REQUEST - bytes + 1);
        let exceeded = AtomicBool::new(false);
        assert!(pics_response_finishes_job(
            &accumulated,
            &accumulated_bytes,
            &exceeded,
            &callback
        ));
        assert!(exceeded.load(Ordering::Relaxed));
        assert!(matches!(pics_budget_error(), SteamError::Malformed(_)));
    }
}
