//! `ClientMsg` tests.

use prost::Message;
use steamkit::base::client_msg::{ClientMsg, ClientMsgProtobuf, IClientMsg};
use steamkit::base::gc::client_msg_gc::ClientGCMsgProtobuf;
use steamkit::base::gc::msg_base_gc::IClientGCMsg;
use steamkit::base::gc::packet_base_gc::{IPacketGCMsg, PacketClientGCMsgProtobuf};
use steamkit::base::generated::steam_language::EMsg;
use steamkit::base::generated::steam_language_internal::{
    MsgClientChatEnter, MsgGCHdr, SteamSerializable,
};
use steamkit::base::packet_base::{IPacketMsg, PacketClientMsgProtobuf};
use steamkit::steam::handlers::steam_game_coordinator::callbacks::MessageCallback;
use steamkit::steam::steam_client::steam_client::SteamClient;
use steamkit::types::job_id::JobID;
use steamkit::util::msg_util::make_gc_msg;
use steamkit::SteamError;
use steamkit_protos::steam::{CMsgClientHello, CMsgGcClient};

/// Unwraps a library `Result`, or fails the test with a descriptive message.
fn or_fail<T>(result: Result<T, SteamError>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{what}: {error}"),
    }
}

/// This test vector is a packet meant for a `ClientMsg<MsgClientChatEnter>`.
static STRUCT_MSG_DATA: &[u8] = &[
    0x27, 0x03, 0x00, 0x00, 0x24, 0x02, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF, 0xAC, 0x15, 0x89, 0x00, 0x01, 0x00, 0x10, 0x01,
    0x8E, 0x56, 0x11, 0x00, 0xBC, 0x4E, 0x2A, 0x00, 0x00, 0x00, 0x88, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0xBC, 0x4E, 0x2A, 0x00, 0x00, 0x00, 0x70, 0x01,
    0xBC, 0x4E, 0x2A, 0x00, 0x00, 0x00, 0x70, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00,
    0x00, 0x53, 0x61, 0x78, 0x74, 0x6F, 0x6E, 0x20, 0x48, 0x65, 0x6C, 0x6C, 0x00, 0x00, 0x4D, 0x65,
    0x73, 0x73, 0x61, 0x67, 0x65, 0x4F, 0x62, 0x6A, 0x65, 0x63, 0x74, 0x00, 0x07, 0x73, 0x74, 0x65,
    0x61, 0x6D, 0x69, 0x64, 0x00, 0xAC, 0x15, 0x89, 0x00, 0x01, 0x00, 0x10, 0x01, 0x02, 0x70, 0x65,
    0x72, 0x6D, 0x69, 0x73, 0x73, 0x69, 0x6F, 0x6E, 0x73, 0x00, 0x7B, 0x03, 0x00, 0x00, 0x02, 0x44,
    0x65, 0x74, 0x61, 0x69, 0x6C, 0x73, 0x00, 0x01, 0x00, 0x00, 0x00, 0x08, 0x08, 0x00, 0x4D, 0x65,
    0x73, 0x73, 0x61, 0x67, 0x65, 0x4F, 0x62, 0x6A, 0x65, 0x63, 0x74, 0x00, 0x07, 0x73, 0x74, 0x65,
    0x61, 0x6D, 0x69, 0x64, 0x00, 0x00, 0x28, 0x90, 0x00, 0x01, 0x00, 0x10, 0x01, 0x02, 0x70, 0x65,
    0x72, 0x6D, 0x69, 0x73, 0x73, 0x69, 0x6F, 0x6E, 0x73, 0x00, 0x08, 0x00, 0x00, 0x00, 0x02, 0x44,
    0x65, 0x74, 0x61, 0x69, 0x6C, 0x73, 0x00, 0x04, 0x00, 0x00, 0x00, 0x08, 0x08, 0x00, 0x4D, 0x65,
    0x73, 0x73, 0x61, 0x67, 0x65, 0x4F, 0x62, 0x6A, 0x65, 0x63, 0x74, 0x00, 0x07, 0x73, 0x74, 0x65,
    0x61, 0x6D, 0x69, 0x64, 0x00, 0xB0, 0xDC, 0x5B, 0x04, 0x01, 0x00, 0x10, 0x01, 0x02, 0x70, 0x65,
    0x72, 0x6D, 0x69, 0x73, 0x73, 0x69, 0x6F, 0x6E, 0x73, 0x00, 0x08, 0x00, 0x00, 0x00, 0x02, 0x44,
    0x65, 0x74, 0x61, 0x69, 0x6C, 0x73, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x08, 0x00, 0x4D, 0x65,
    0x73, 0x73, 0x61, 0x67, 0x65, 0x4F, 0x62, 0x6A, 0x65, 0x63, 0x74, 0x00, 0x07, 0x73, 0x74, 0x65,
    0x61, 0x6D, 0x69, 0x64, 0x00, 0x39, 0xCB, 0x77, 0x05, 0x01, 0x00, 0x10, 0x01, 0x02, 0x70, 0x65,
    0x72, 0x6D, 0x69, 0x73, 0x73, 0x69, 0x6F, 0x6E, 0x73, 0x00, 0x1A, 0x03, 0x00, 0x00, 0x02, 0x44,
    0x65, 0x74, 0x61, 0x69, 0x6C, 0x73, 0x00, 0x02, 0x00, 0x00, 0x00, 0x08, 0x08, 0xE8, 0x03, 0x00,
    0x00,
];

/// Parses the raw test vector into a packet message.
fn build_struct_msg() -> Box<dyn IPacketMsg> {
    let client = SteamClient::new();

    match client.cm_client().get_packet_msg(STRUCT_MSG_DATA.to_vec()) {
        Some(packet) => packet,
        None => panic!("the struct message test vector must parse as a packet message"),
    }
}

#[test]
fn payload_reader_reads_null_term_string() {
    let packet = build_struct_msg();
    let mut msg = or_fail(
        ClientMsg::<MsgClientChatEnter>::from_packet(packet.as_ref()),
        "the struct message test vector must parse as a ClientMsg<MsgClientChatEnter>",
    );

    let chat_name = or_fail(
        msg.payload_mut().read_null_term_string(),
        "reading the null terminated chat name must succeed",
    );

    assert_eq!("Saxton Hell", chat_name);
}

#[test]
fn payload_reader_does_not_overflow_past_null_term_string() {
    let packet = build_struct_msg();
    let mut msg = or_fail(
        ClientMsg::<MsgClientChatEnter>::from_packet(packet.as_ref()),
        "the struct message test vector must parse as a ClientMsg<MsgClientChatEnter>",
    );

    let chat_name = or_fail(
        msg.payload_mut().read_null_term_string(),
        "reading the null terminated chat name must succeed",
    );

    assert_eq!("Saxton Hell", chat_name);

    let next_byte = or_fail(
        msg.payload_mut().read_byte(),
        "reading the next byte must succeed",
    );
    let m_byte = or_fail(
        msg.payload_mut().read_byte(),
        "reading the byte after the null terminator must succeed",
    );

    // next byte should be a null
    assert_eq!(0, next_byte);
    // and the one after should be the beginning of a MessageObject
    assert_eq!(b'M', m_byte);
}

/// The app id used for crafted `ClientFromGC` messages.
const APP_ID: u32 = 570;
/// A game coordinator message type, with no protobuf flag.
const GC_MSG_TYPE: u32 = 4_242;

/// Serialises a `ClientMsgProtobuf` into a packet with the same message type.
fn proto_packet<TBody>(e_msg: EMsg, message: &ClientMsgProtobuf<TBody>) -> PacketClientMsgProtobuf
where
    TBody: prost::Message + Default,
{
    PacketClientMsgProtobuf::new(e_msg, message.serialize())
        .expect("the crafted protobuf message must serialize into a valid packet")
}

/// Wraps a GC message payload in a `ClientFromGC` packet.
fn client_from_gc_packet(msg_type: u32, payload: Vec<u8>) -> PacketClientMsgProtobuf {
    let mut message = ClientMsgProtobuf::<CMsgGcClient>::new(EMsg::ClientFromGC);
    message.proto_header_mut().jobid_target = Some(11);
    message.proto_header_mut().jobid_source = Some(12);
    message.body = CMsgGcClient {
        appid: Some(APP_ID),
        msgtype: Some(msg_type),
        payload: Some(payload),
        ..Default::default()
    };
    proto_packet(EMsg::ClientFromGC, &message)
}

#[test]
fn proto_client_msg_decodes_body_without_duplicating_it_into_payload() {
    let body = CMsgGcClient {
        appid: Some(APP_ID),
        msgtype: Some(make_gc_msg(GC_MSG_TYPE, true)),
        payload: Some(vec![0xAB; 256]),
        ..Default::default()
    };
    let mut message = ClientMsgProtobuf::<CMsgGcClient>::new(EMsg::ClientFromGC);
    message.proto_header_mut().jobid_target = Some(77);
    message.proto_header_mut().jobid_source = Some(88);
    message.body = body.clone();
    let packet = proto_packet(EMsg::ClientFromGC, &message);

    let parsed = or_fail(
        ClientMsgProtobuf::<CMsgGcClient>::from_packet(&packet),
        "the crafted protobuf message must decode",
    );

    assert_eq!(EMsg::ClientFromGC, parsed.header.msg);
    assert_eq!(
        message.header.proto.encoded_len() as i32,
        parsed.header.header_length,
        "the header length field must round-trip"
    );
    assert_eq!(Some(77), parsed.header.proto.jobid_target);
    assert_eq!(Some(88), parsed.header.proto.jobid_source);
    assert_eq!(body, parsed.body);
    assert!(
        parsed.payload().is_empty(),
        "the decoded body must not also be kept as a raw payload copy"
    );
    assert_eq!(0, parsed.payload().position);
    assert_eq!(
        packet.get_data(),
        parsed.serialize().as_slice(),
        "serialising a parsed message must not append a second copy of the body"
    );

    let reparsed = or_fail(
        ClientMsgProtobuf::<CMsgGcClient>::from_packet(
            &PacketClientMsgProtobuf::new(EMsg::ClientFromGC, parsed.serialize())
                .expect("the reserialised message must parse as a packet"),
        ),
        "the reserialised message must decode",
    );
    assert_eq!(parsed.header, reparsed.header);
    assert_eq!(parsed.body, reparsed.body);
    assert!(reparsed.payload().is_empty());
}

#[test]
fn proto_client_msg_with_malformed_body_is_rejected() {
    let mut message = ClientMsgProtobuf::<CMsgGcClient>::new(EMsg::ClientFromGC);
    message.body.appid = Some(APP_ID);
    let mut bytes = message.serialize();
    // A truncated varint: the protobuf body cannot decode.
    bytes.push(0xFF);
    let packet = PacketClientMsgProtobuf::new(EMsg::ClientFromGC, bytes)
        .expect("the header alone is a valid packet");

    assert!(
        ClientMsgProtobuf::<CMsgGcClient>::from_packet(&packet).is_err(),
        "a malformed protobuf body must return an error"
    );
}

#[test]
fn gc_protobuf_msg_decodes_without_duplicating_body_and_round_trips() {
    let mut message = ClientGCMsgProtobuf::<CMsgClientHello>::new(GC_MSG_TYPE);
    message.proto_header_mut().job_id_target = Some(5);
    message.proto_header_mut().job_id_source = Some(6);
    message.body.protocol_version = Some(65_580);
    let packet = PacketClientGCMsgProtobuf::new(GC_MSG_TYPE, message.serialize())
        .expect("the crafted GC message must serialize into a valid packet");

    let parsed = or_fail(
        ClientGCMsgProtobuf::<CMsgClientHello>::from_packet(&packet),
        "the crafted GC protobuf message must decode",
    );

    assert_eq!(GC_MSG_TYPE, parsed.msg_type());
    assert_eq!(GC_MSG_TYPE, parsed.header().msg);
    assert_eq!(Some(5), parsed.header().proto.job_id_target);
    assert_eq!(Some(6), parsed.header().proto.job_id_source);
    assert_eq!(JobID::from_value(5), parsed.target_job_id());
    assert_eq!(JobID::from_value(6), parsed.source_job_id());
    assert_eq!(Some(65_580), parsed.body().protocol_version);
    assert!(
        parsed.payload().is_empty(),
        "the decoded GC body must not also be kept as a raw payload copy"
    );
    assert_eq!(0, parsed.payload().position);
    assert_eq!(
        packet.get_data(),
        parsed.serialize().as_slice(),
        "serialising a parsed GC message must not append a second copy of the body"
    );
}

#[tokio::test]
async fn from_gc_callback_hands_over_the_inner_gc_message_and_reparses_it() {
    let mut inner = ClientGCMsgProtobuf::<CMsgClientHello>::new(GC_MSG_TYPE);
    inner.proto_header_mut().job_id_target = Some(424_242);
    inner.proto_header_mut().job_id_source = Some(424_243);
    inner.body.protocol_version = Some(65_580);
    let inner_bytes = inner.serialize();

    let packet = client_from_gc_packet(make_gc_msg(GC_MSG_TYPE, true), inner_bytes.clone());
    let client = SteamClient::new();
    client.receive_test_packet_msg(&packet).await;

    let callback = client
        .get_callback()
        .expect("the game coordinator handler must post a MessageCallback");
    let callback = callback
        .as_any()
        .downcast_ref::<MessageCallback>()
        .expect("the posted callback must be a MessageCallback");

    assert_eq!(APP_ID, callback.app_id());
    assert!(callback.is_proto());
    assert_eq!(GC_MSG_TYPE, callback.e_msg());
    assert_eq!(GC_MSG_TYPE, callback.message().msg_type());
    assert_eq!(
        inner_bytes.as_slice(),
        callback.message().get_data(),
        "the callback must hand over the inner GC message unchanged"
    );
    assert_eq!(
        JobID::from_value(424_242),
        callback.message().target_job_id()
    );

    let reparsed = or_fail(
        ClientGCMsgProtobuf::<CMsgClientHello>::from_packet(callback.message()),
        "the callback's inner GC message must reparse",
    );
    assert_eq!(GC_MSG_TYPE, reparsed.header().msg);
    assert_eq!(Some(424_242), reparsed.header().proto.job_id_target);
    assert_eq!(Some(424_243), reparsed.header().proto.job_id_source);
    assert_eq!(Some(65_580), reparsed.body().protocol_version);
    assert!(reparsed.payload().is_empty());
    assert_eq!(
        inner_bytes.as_slice(),
        reparsed.serialize().as_slice(),
        "reparsing and serialising the inner GC message must reproduce its bytes"
    );
}

#[tokio::test]
async fn from_gc_callback_hands_over_a_plain_gc_message() {
    let mut header = MsgGCHdr::default();
    header.target_job_id = 21;
    header.source_job_id = 22;
    let mut inner_bytes = Vec::new();
    header.write(&mut inner_bytes);
    inner_bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

    let packet = client_from_gc_packet(make_gc_msg(GC_MSG_TYPE, false), inner_bytes.clone());
    let client = SteamClient::new();
    client.receive_test_packet_msg(&packet).await;

    let callback = client
        .get_callback()
        .expect("the game coordinator handler must post a MessageCallback");
    let callback = callback
        .as_any()
        .downcast_ref::<MessageCallback>()
        .expect("the posted callback must be a MessageCallback");

    assert_eq!(APP_ID, callback.app_id());
    assert!(!callback.is_proto());
    assert_eq!(GC_MSG_TYPE, callback.e_msg());
    assert_eq!(GC_MSG_TYPE, callback.message().msg_type());
    assert_eq!(inner_bytes.as_slice(), callback.message().get_data());
    assert_eq!(JobID::from_value(21), callback.message().target_job_id());
    assert_eq!(JobID::from_value(22), callback.message().source_job_id());
}

#[tokio::test]
async fn from_gc_with_malformed_inner_message_is_rejected() {
    let packet = client_from_gc_packet(make_gc_msg(GC_MSG_TYPE, true), vec![0xFF, 0xFF]);
    let client = SteamClient::new();

    // A handler error makes the client drop the message (and disconnect)
    // instead of posting a callback.
    let handled = client.receive_test_packet_msg(&packet).await;

    assert!(!handled);
    assert!(client.get_callback().is_none());
}
