//! Callbacks posted by [`SteamGameCoordinator`](super::steam_game_coordinator::SteamGameCoordinator).

use std::any::Any;
use std::fmt;

use steamkit_protos::steam::CMsgGcClient;

use crate::base::client_msg::ClientMsgProtobuf;
use crate::base::gc::packet_base_gc::{IPacketGCMsg, PacketClientGCMsg, PacketClientGCMsgProtobuf};
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamResult;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::types::job_id::JobID;
use crate::util::msg_util::{get_gc_msg, is_proto_buf};

/// A game coordinator message received from the network, either protobuf-backed
/// or with a plain header.
pub enum PacketGCMsg {
    /// A protobuf-backed GC message.
    Protobuf(PacketClientGCMsgProtobuf),
    /// A game coordinator message with a plain header.
    Plain(PacketClientGCMsg),
}

impl fmt::Debug for PacketGCMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PacketGCMsg::Protobuf(msg) => f
                .debug_struct("Protobuf")
                .field("msg_type", &msg.msg_type())
                .finish(),
            PacketGCMsg::Plain(msg) => f
                .debug_struct("Plain")
                .field("msg_type", &msg.msg_type())
                .finish(),
        }
    }
}

impl IPacketGCMsg for PacketGCMsg {
    fn is_proto(&self) -> bool {
        match self {
            PacketGCMsg::Protobuf(msg) => msg.is_proto(),
            PacketGCMsg::Plain(msg) => msg.is_proto(),
        }
    }

    fn msg_type(&self) -> u32 {
        match self {
            PacketGCMsg::Protobuf(msg) => msg.msg_type(),
            PacketGCMsg::Plain(msg) => msg.msg_type(),
        }
    }

    fn target_job_id(&self) -> JobID {
        match self {
            PacketGCMsg::Protobuf(msg) => msg.target_job_id(),
            PacketGCMsg::Plain(msg) => msg.target_job_id(),
        }
    }

    fn source_job_id(&self) -> JobID {
        match self {
            PacketGCMsg::Protobuf(msg) => msg.source_job_id(),
            PacketGCMsg::Plain(msg) => msg.source_job_id(),
        }
    }

    fn get_data(&self) -> &[u8] {
        match self {
            PacketGCMsg::Protobuf(msg) => msg.get_data(),
            PacketGCMsg::Plain(msg) => msg.get_data(),
        }
    }
}

/// Parses the packet of a game coordinator message, taking ownership of the
/// payload bytes so they are moved into the packet instead of copied.
fn get_packet_gc_msg(e_msg: u32, data: Vec<u8>) -> SteamResult<PacketGCMsg> {
    // Strip the protobuf flag.
    let real_e_msg = get_gc_msg(e_msg);

    if is_proto_buf(e_msg) {
        Ok(PacketGCMsg::Protobuf(PacketClientGCMsgProtobuf::new(
            real_e_msg, data,
        )?))
    } else {
        Ok(PacketGCMsg::Plain(PacketClientGCMsg::new(
            real_e_msg, data,
        )?))
    }
}

/// No real GC message approaches this; it bounds what an unsolicited
/// `ClientFromGC` can make the callback queue retain.
pub(crate) const MAX_GC_PAYLOAD_SIZE: usize = 1024 * 1024;

/// Posted when a game coordinator message arrives.
#[derive(Debug)]
pub struct MessageCallback {
    job_id: JobID,
    /// The raw message type, with the protobuf flag if there is one.
    e_msg: u32,
    app_id: u32,
    routing_app_id: Option<u32>,
    message: PacketGCMsg,
}

impl MessageCallback {
    /// Builds the callback from a received `ClientFromGC` message.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        Self::from_packet_with_limit(packet_msg, usize::MAX)?.ok_or_else(|| {
            crate::error::SteamError::Malformed(
                "the game coordinator payload exceeds the size limit".to_string(),
            )
        })
    }

    /// Builds the callback from a received `ClientFromGC` message, dropping a
    /// payload larger than `max_payload` before constructing the GC packet.
    pub(crate) fn from_packet_with_limit(
        packet_msg: &dyn IPacketMsg,
        max_payload: usize,
    ) -> SteamResult<Option<Self>> {
        let msg = ClientMsgProtobuf::<CMsgGcClient>::from_packet(packet_msg)?;
        let routing_app_id = msg.header.proto.routing_appid;
        let gc_msg = msg.body;

        let e_msg = gc_msg.msgtype.unwrap_or_default();
        let app_id = gc_msg.appid.unwrap_or_default();
        let payload = gc_msg.payload.unwrap_or_default();
        if payload.len() > max_payload {
            return Ok(None);
        }

        // The payload is moved into the packet; there is no second copy.
        let message = get_packet_gc_msg(e_msg, payload)?;
        let job_id = message.target_job_id();

        Ok(Some(Self {
            job_id,
            e_msg,
            app_id,
            routing_app_id,
            message,
        }))
    }

    /// The game coordinator message type.
    pub fn e_msg(&self) -> u32 {
        get_gc_msg(self.e_msg)
    }

    /// The app id of the game coordinator the message is from.
    pub fn app_id(&self) -> u32 {
        self.app_id
    }

    /// The outer routing app id, when the CM header set one.
    pub fn routing_app_id(&self) -> Option<u32> {
        self.routing_app_id
    }

    /// Whether the message is protobuf-backed.
    pub fn is_proto(&self) -> bool {
        is_proto_buf(self.e_msg)
    }

    /// The actual message.
    pub fn message(&self) -> &PacketGCMsg {
        &self.message
    }
}

impl CallbackMsg for MessageCallback {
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
    use crate::base::gc::client_msg_gc::ClientGCMsgProtobuf;
    use crate::base::gc::msg_base_gc::IClientGCMsg;
    use crate::base::generated::steam_language::EMsg;
    use crate::base::generated::steam_language_internal::{MsgGCHdr, SteamSerializable};
    use crate::base::packet_base::PacketClientMsgProtobuf;
    use crate::util::msg_util::make_gc_msg;
    use steamkit_protos::steam::CMsgClientHello;

    fn client_from_gc_packet(msg_type: u32, payload: Vec<u8>) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<CMsgGcClient>::new(EMsg::ClientFromGC);
        message.body = CMsgGcClient {
            appid: Some(570),
            msgtype: Some(msg_type),
            payload: Some(payload),
            ..Default::default()
        };
        PacketClientMsgProtobuf::new(EMsg::ClientFromGC, message.serialize())
            .expect("the crafted ClientFromGC message must serialize into a packet")
    }

    #[test]
    fn proto_callback_hands_the_inner_payload_over_unchanged() {
        let mut inner = ClientGCMsgProtobuf::<CMsgClientHello>::new(77);
        inner.body.protocol_version = Some(1234);
        let payload = inner.serialize();
        let packet = client_from_gc_packet(make_gc_msg(77, true), payload.clone());

        let callback = MessageCallback::from_packet(&packet).expect("the callback parses");

        assert_eq!(570, callback.app_id());
        assert!(callback.is_proto());
        assert_eq!(77, callback.e_msg());
        assert_eq!(payload.as_slice(), callback.message().get_data());
        let reparsed = ClientGCMsgProtobuf::<CMsgClientHello>::from_packet(callback.message())
            .expect("the inner GC message decodes");
        assert_eq!(Some(1234), reparsed.body().protocol_version);
    }

    #[test]
    fn truncated_or_missing_gc_payload_is_rejected() {
        let packet = client_from_gc_packet(make_gc_msg(77, true), vec![0xFF, 0xFF]);
        assert!(MessageCallback::from_packet(&packet).is_err());

        let packet = client_from_gc_packet(make_gc_msg(77, true), Vec::new());
        assert!(MessageCallback::from_packet(&packet).is_err());

        let packet = client_from_gc_packet(make_gc_msg(77, false), vec![0x01, 0x02]);
        assert!(MessageCallback::from_packet(&packet).is_err());
    }

    #[test]
    fn plain_gc_callback_keeps_the_inner_bytes_unchanged() {
        let mut header = MsgGCHdr::default();
        header.target_job_id = 9;
        let mut payload = Vec::new();
        header.write(&mut payload);
        payload.extend_from_slice(&[0xAA, 0xBB]);
        let packet = client_from_gc_packet(make_gc_msg(88, false), payload.clone());

        let callback = MessageCallback::from_packet(&packet).expect("the callback parses");

        assert!(!callback.is_proto());
        assert_eq!(88, callback.e_msg());
        assert_eq!(payload.as_slice(), callback.message().get_data());
        assert_eq!(JobID::from_value(9), callback.message().target_job_id());
    }
}
