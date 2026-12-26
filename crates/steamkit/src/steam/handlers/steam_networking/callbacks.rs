//! Callbacks posted by [`SteamNetworking`](super::steam_networking::SteamNetworking).

use std::any::Any;

use steamkit_protos::steam::CMsgClientNetworkingCertReply;

use crate::base::client_msg::ClientMsgProtobuf;
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamResult;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::types::job_id::JobID;

/// The most bytes kept from each peer-supplied certificate blob. A signed
/// datagram certificate is a few hundred bytes and the CA signature is well
/// under a kilobyte, so these caps are far above any legitimate reply.
const MAX_CERTIFICATE_LEN: usize = 8192;
const MAX_CA_SIGNATURE_LEN: usize = 4096;

/// Copies at most `max` bytes of a peer-supplied field.
fn copy_bounded(bytes: &[u8], max: usize) -> Vec<u8> {
    bytes.get(..max).unwrap_or(bytes).to_vec()
}

/// The response to
/// [`SteamNetworking::request_networking_certificate`](crate::steam::handlers::steam_networking::steam_networking::SteamNetworking::request_networking_certificate).
/// Use it to fill in a `CMsgSteamDatagramCertificateSigned` for socket
/// communication.
#[derive(Clone, Debug)]
pub struct NetworkingCertificateCallback {
    job_id: JobID,
    certificate: Vec<u8>,
    ca_key_id: u64,
    ca_signature: Vec<u8>,
}

impl NetworkingCertificateCallback {
    /// Builds the callback from a `ClientNetworkingCertRequest` response.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let resp = ClientMsgProtobuf::<CMsgClientNetworkingCertReply>::from_packet(packet_msg)?;

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            certificate: copy_bounded(
                resp.body.cert.as_deref().unwrap_or_default(),
                MAX_CERTIFICATE_LEN,
            ),
            ca_key_id: resp.body.ca_key_id.unwrap_or_default(),
            ca_signature: copy_bounded(
                resp.body.ca_signature.as_deref().unwrap_or_default(),
                MAX_CA_SIGNATURE_LEN,
            ),
        })
    }

    /// The certificate signed by the Steam CA. Contains a
    /// `CMsgSteamDatagramCertificate` with the public key you sent.
    pub fn certificate(&self) -> &[u8] {
        &self.certificate
    }

    /// The ID of the CA used to sign this certificate.
    pub fn ca_key_id(&self) -> u64 {
        self.ca_key_id
    }

    /// The signature used to verify the certificate.
    pub fn ca_signature(&self) -> &[u8] {
        &self.ca_signature
    }
}

impl CallbackMsg for NetworkingCertificateCallback {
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

    fn proto_packet(e_msg: EMsg, body: CMsgClientNetworkingCertReply) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgClientNetworkingCertReply>::new(e_msg);
        message.set_body(body);
        PacketClientMsgProtobuf::new(e_msg, message.serialize())
            .expect("the crafted message serializes to a valid packet")
    }

    #[test]
    fn certificate_and_signature_are_truncated_to_the_caps() {
        let body = CMsgClientNetworkingCertReply {
            cert: Some(vec![0x11; MAX_CERTIFICATE_LEN + 100]),
            ca_key_id: Some(7),
            ca_signature: Some(vec![0x22; MAX_CA_SIGNATURE_LEN + 100]),
        };
        let packet = proto_packet(EMsg::ClientNetworkingCertRequestResponse, body);

        let callback =
            NetworkingCertificateCallback::from_packet(&packet).expect("the reply decodes");

        assert_eq!(MAX_CERTIFICATE_LEN, callback.certificate().len());
        assert_eq!(MAX_CA_SIGNATURE_LEN, callback.ca_signature().len());
        assert_eq!(7, callback.ca_key_id());
        assert!(callback.certificate().iter().all(|byte| *byte == 0x11));
    }

    #[test]
    fn normal_certificate_reply_is_unchanged() {
        let body = CMsgClientNetworkingCertReply {
            cert: Some(vec![1, 2, 3]),
            ca_key_id: Some(42),
            ca_signature: Some(vec![4, 5]),
        };
        let packet = proto_packet(EMsg::ClientNetworkingCertRequestResponse, body);

        let callback =
            NetworkingCertificateCallback::from_packet(&packet).expect("the reply decodes");

        assert_eq!(&[1u8, 2, 3][..], callback.certificate());
        assert_eq!(42, callback.ca_key_id());
        assert_eq!(&[4u8, 5][..], callback.ca_signature());
    }
}
