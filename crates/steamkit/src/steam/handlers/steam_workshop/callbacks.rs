//! Callbacks posted by [`SteamWorkshop`](super::steam_workshop::SteamWorkshop).

use std::any::Any;

use chrono::{DateTime, NaiveDateTime, Utc};
use steamkit_protos::steam::{
    c_msg_client_ucm_enumerate_published_files_by_user_action_response,
    CMsgClientUcmEnumeratePublishedFilesByUserActionResponse,
};

use crate::base::client_msg::ClientMsgProtobuf;
use crate::base::generated::steam_language::EResult;
use crate::base::packet_base::IPacketMsg;
use crate::error::SteamResult;
use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsg;
use crate::types::job_id::JobID;
use crate::types::pub_file::PublishedFileID;

/// The most published files a callback copies from one response. Steam
/// returns one page of files per request; this is far above any page size.
const MAX_PUBLISHED_FILES: usize = 1024;

/// The response to
/// [`SteamWorkshop::enumerate_published_files_by_user_action`](crate::steam::handlers::steam_workshop::steam_workshop::SteamWorkshop::enumerate_published_files_by_user_action).
#[derive(Clone, Debug)]
pub struct UserActionPublishedFilesCallback {
    job_id: JobID,
    result: EResult,
    files: Vec<File>,
    total_results: i32,
}

/// A single published file.
#[derive(Clone, Debug)]
pub struct File {
    file_id: PublishedFileID,
    timestamp: DateTime<Utc>,
}

impl File {
    /// Builds the file from its protobuf form.
    fn from_file(
        file: &c_msg_client_ucm_enumerate_published_files_by_user_action_response::PublishedFileId,
    ) -> Self {
        let timestamp = u64::from(file.rtime_time_stamp.unwrap_or_default());

        Self {
            file_id: PublishedFileID::from_value(file.published_file_id.unwrap_or_default()),
            timestamp: DateTime::<Utc>::from_timestamp(timestamp as i64, 0)
                .or_else(|| DateTime::<Utc>::from_timestamp(0, 0))
                .unwrap_or_else(|| {
                    DateTime::<Utc>::from_naive_utc_and_offset(NaiveDateTime::default(), Utc)
                }),
        }
    }

    /// The file ID.
    pub fn file_id(&self) -> PublishedFileID {
        self.file_id
    }

    /// The timestamp of this file.
    pub fn timestamp(&self) -> DateTime<Utc> {
        self.timestamp
    }
}

impl UserActionPublishedFilesCallback {
    /// Builds the callback from a `ClientUCMEnumeratePublishedFilesByUserAction`
    /// response.
    pub(crate) fn from_packet(packet_msg: &dyn IPacketMsg) -> SteamResult<Self> {
        let response =
            ClientMsgProtobuf::<CMsgClientUcmEnumeratePublishedFilesByUserActionResponse>::from_packet(
                packet_msg,
            )?;

        let files = response
            .body
            .published_files
            .iter()
            .take(MAX_PUBLISHED_FILES)
            .map(File::from_file)
            .collect();

        Ok(Self {
            job_id: packet_msg.target_job_id(),
            result: EResult::from_value(response.body.eresult.unwrap_or_default())
                .unwrap_or(EResult::Invalid),
            files,
            total_results: response.body.total_results.unwrap_or_default() as i32,
        })
    }

    /// The result.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The list of enumerated files.
    pub fn files(&self) -> &[File] {
        &self.files
    }

    /// The total number of results.
    pub fn total_results(&self) -> i32 {
        self.total_results
    }
}

impl CallbackMsg for UserActionPublishedFilesCallback {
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

    fn proto_packet(
        e_msg: EMsg,
        body: CMsgClientUcmEnumeratePublishedFilesByUserActionResponse,
    ) -> PacketClientMsgProtobuf {
        let mut message = ClientMsgProtobuf::<
            CMsgClientUcmEnumeratePublishedFilesByUserActionResponse,
        >::new(e_msg);
        message.set_body(body);
        PacketClientMsgProtobuf::new(e_msg, message.serialize())
            .expect("the crafted message serializes to a valid packet")
    }

    fn file(
        index: u64,
    ) -> c_msg_client_ucm_enumerate_published_files_by_user_action_response::PublishedFileId {
        c_msg_client_ucm_enumerate_published_files_by_user_action_response::PublishedFileId {
            published_file_id: Some(index),
            rtime_time_stamp: Some(index as u32),
        }
    }

    #[test]
    fn published_file_list_is_truncated_to_the_cap() {
        let body = CMsgClientUcmEnumeratePublishedFilesByUserActionResponse {
            eresult: Some(1),
            published_files: (0..(MAX_PUBLISHED_FILES as u64 + 5)).map(file).collect(),
            total_results: Some(9000),
        };
        let packet = proto_packet(
            EMsg::ClientUCMEnumeratePublishedFilesByUserActionResponse,
            body,
        );

        let callback =
            UserActionPublishedFilesCallback::from_packet(&packet).expect("the response decodes");

        assert_eq!(MAX_PUBLISHED_FILES, callback.files().len());
        assert_eq!(9000, callback.total_results());
        assert_eq!(0, callback.files()[0].file_id().value());
        assert_eq!(
            (MAX_PUBLISHED_FILES - 1) as u64,
            callback.files()[MAX_PUBLISHED_FILES - 1].file_id().value()
        );
    }

    #[test]
    fn normal_published_file_list_is_unchanged() {
        let body = CMsgClientUcmEnumeratePublishedFilesByUserActionResponse {
            eresult: Some(1),
            published_files: vec![file(10), file(20)],
            total_results: Some(2),
        };
        let packet = proto_packet(
            EMsg::ClientUCMEnumeratePublishedFilesByUserActionResponse,
            body,
        );

        let callback =
            UserActionPublishedFilesCallback::from_packet(&packet).expect("the response decodes");

        let files = callback.files();
        assert_eq!(2, files.len());
        assert_eq!(10, files[0].file_id().value());
        assert_eq!(20, files[1].file_id().value());
        assert_eq!(2, callback.total_results());
    }
}
