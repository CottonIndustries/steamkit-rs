//! Game coordinator messaging: sends GC messages to an app's game coordinator
//! and posts the replies as callbacks.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use parking_lot::Mutex;
use steamkit_protos::steam::CMsgGcClient;

use crate::base::client_msg::ClientMsgProtobuf;
use crate::base::gc::msg_base_gc::IClientGCMsg;
use crate::base::gc::packet_base_gc::IPacketGCMsg;
use crate::base::generated::steam_language::EMsg;
use crate::base::packet_base::IPacketMsg;
use crate::error::{SteamError, SteamResult};
use crate::steam::handlers::client_msg_handler::ClientMsgHandler;
use crate::steam::steam_client::steam_client::SteamClient;
use crate::types::job_id::JobID;
use crate::util::msg_util::make_gc_msg;

use super::callbacks::{MessageCallback, MAX_GC_PAYLOAD_SIZE};

/// Handles game coordinator messaging.
pub struct SteamGameCoordinator {
    client: Weak<SteamClient>,
    registered_apps: Mutex<HashSet<u32>>,
}

impl fmt::Debug for SteamGameCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteamGameCoordinator")
            .finish_non_exhaustive()
    }
}

impl SteamGameCoordinator {
    /// Creates the handler and stores a weak back-reference to the client.
    pub fn new(client: &Arc<SteamClient>) -> Self {
        Self {
            client: Arc::downgrade(client),
            registered_apps: Mutex::new(HashSet::new()),
        }
    }

    /// Upgrades the weak client reference.
    fn client(&self) -> SteamResult<Arc<SteamClient>> {
        self.client
            .upgrade()
            .ok_or_else(|| SteamError::Connection("SteamClient has been dropped".to_string()))
    }

    /// Registers interest in unsolicited GC pushes for `app_id`. Sending a GC
    /// message to the app also registers it.
    pub fn register_app(&self, app_id: u32) {
        self.registered_apps.lock().insert(app_id);
    }

    fn is_app_registered(&self, app_id: u32) -> bool {
        self.registered_apps.lock().contains(&app_id)
    }

    /// Sends a game coordinator message to the GC of `app_id`.
    pub fn send(&self, msg: &dyn IClientGCMsg, app_id: u32) -> SteamResult<()> {
        let client = self.client()?;

        let mut client_msg = ClientMsgProtobuf::<CMsgGcClient>::new(EMsg::ClientToGC);

        client_msg.proto_header_mut().routing_appid = Some(app_id);
        client_msg.body.msgtype = Some(make_gc_msg(msg.msg_type(), msg.is_proto()));
        client_msg.body.appid = Some(app_id);
        client_msg.body.payload = Some(msg.serialize());

        let result = client.send(&client_msg);
        if result.is_ok() {
            self.register_app(app_id);
        }
        result
    }
}

#[async_trait]
impl ClientMsgHandler for SteamGameCoordinator {
    async fn handle_msg(
        &self,
        client: &SteamClient,
        packet_msg: &dyn IPacketMsg,
    ) -> SteamResult<()> {
        if packet_msg.msg_type() == EMsg::ClientFromGC {
            let callback =
                match MessageCallback::from_packet_with_limit(packet_msg, MAX_GC_PAYLOAD_SIZE) {
                    Ok(Some(callback)) => callback,
                    Ok(None) => {
                        tracing::debug!("dropping oversized ClientFromGC payload");
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
            let job_id = callback.message().target_job_id();
            // Only a live CM session has a job/registration context. Direct
            // test-packet injection on a disconnected client keeps legacy
            // delivery for handler unit tests.
            if client.is_connected() {
                // A job-addressed reply to a job we never started is peer noise.
                if job_id != JobID::INVALID && !client.job_manager().is_job_pending(job_id) {
                    tracing::debug!(
                        job_id = job_id.value(),
                        "dropping orphan ClientFromGC job reply"
                    );
                    return Ok(());
                }
                // Job-less GC pushes are legitimate, but only for an app the
                // application has sent a GC message to or registered interest in.
                if job_id == JobID::INVALID
                    && !self.is_app_registered(callback.app_id())
                    && !callback
                        .routing_app_id()
                        .is_some_and(|app_id| self.is_app_registered(app_id))
                {
                    tracing::debug!(
                        app_id = callback.app_id(),
                        "dropping unsolicited ClientFromGC for an unregistered app"
                    );
                    return Ok(());
                }
            }
            client.post_callback(Box::new(callback));
        }

        Ok(())
    }
}
