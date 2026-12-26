//! Results of the [`SteamCloud`](crate::steam::handlers::steam_cloud::steam_cloud::SteamCloud)
//! requests. These are returned directly, not posted as callbacks.

use chrono::{DateTime, Utc};
use steamkit_protos::steam::{
    CCloudGetFileDetailsResponse, CCloudGetSingleFileInfoResponse, CCloudShareFileResponse,
};

use crate::base::generated::steam_language::EResult;
use crate::types::steam_id::SteamID;

/// The most bytes kept from peer-supplied cloud metadata strings and hashes.
const MAX_CLOUD_FILE_NAME_LEN: usize = 1024;
const MAX_CLOUD_URL_LEN: usize = 2048;
const MAX_CLOUD_HOST_LEN: usize = 256;
const MAX_CLOUD_SHA_TEXT_LEN: usize = 128;
const MAX_CLOUD_SHA_HASH_LEN: usize = 64;

/// Copies at most `max` bytes of a peer-supplied field.
fn copy_bounded(bytes: &[u8], max: usize) -> Vec<u8> {
    bytes.get(..max).unwrap_or(bytes).to_vec()
}

/// Truncates a peer-supplied string to `max` bytes on a character boundary.
fn truncate_str(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }

    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }

    value[..end].to_string()
}

/// Converts a Unix timestamp to a UTC date time.
fn date_time_from_unix_time(seconds: u64) -> DateTime<Utc> {
    crate::util::date_utils::date_time_from_unix_time(seconds)
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| DateTime::<Utc>::from(std::time::UNIX_EPOCH))
}

/// Details of a piece of user generated content.
#[derive(Clone, Debug)]
pub struct UGCDetailsCallback {
    result: EResult,
    app_id: u32,
    ugc_id: u64,
    creator: SteamID,
    url: String,
    file_name: String,
    file_size: u32,
    timestamp: DateTime<Utc>,
    file_sha: String,
    compressed_file_size: u32,
    rangecheck_host: String,
}

impl UGCDetailsCallback {
    /// Builds the result from a `Cloud.GetFileDetails` response.
    pub(crate) fn from_response(result: EResult, response: CCloudGetFileDetailsResponse) -> Self {
        let details = response.details.unwrap_or_default();

        Self {
            result,
            app_id: details.appid.unwrap_or_default(),
            ugc_id: details.ugcid.unwrap_or_default(),
            creator: SteamID::from_id(details.steamid_creator.unwrap_or_default()),
            url: truncate_str(
                details.url.as_deref().unwrap_or_default(),
                MAX_CLOUD_URL_LEN,
            ),
            file_name: truncate_str(
                details.filename.as_deref().unwrap_or_default(),
                MAX_CLOUD_FILE_NAME_LEN,
            ),
            file_size: details.file_size.unwrap_or_default(),
            timestamp: date_time_from_unix_time(details.timestamp.unwrap_or_default()),
            file_sha: truncate_str(
                details.file_sha.as_deref().unwrap_or_default(),
                MAX_CLOUD_SHA_TEXT_LEN,
            ),
            compressed_file_size: details.compressed_file_size.unwrap_or_default(),
            rangecheck_host: truncate_str(
                response.rangecheck_host.as_deref().unwrap_or_default(),
                MAX_CLOUD_HOST_LEN,
            ),
        }
    }

    /// The result of the request.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The app id the UGC is for.
    pub fn app_id(&self) -> u32 {
        self.app_id
    }

    /// The UGC id.
    pub fn ugc_id(&self) -> u64 {
        self.ugc_id
    }

    /// The SteamID of the creator of the UGC.
    pub fn creator(&self) -> SteamID {
        self.creator
    }

    /// The URL the content is located at.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The name of the file.
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// The size of the file.
    pub fn file_size(&self) -> u32 {
        self.file_size
    }

    /// The timestamp of the file.
    pub fn timestamp(&self) -> DateTime<Utc> {
        self.timestamp
    }

    /// The SHA hash of the file.
    pub fn file_sha(&self) -> &str {
        &self.file_sha
    }

    /// The compressed size of the file.
    pub fn compressed_file_size(&self) -> u32 {
        self.compressed_file_size
    }

    /// The rangecheck host.
    pub fn rangecheck_host(&self) -> &str {
        &self.rangecheck_host
    }
}

/// Info about a single file in the user's cloud storage.
#[derive(Clone, Debug)]
pub struct SingleFileInfoCallback {
    result: EResult,
    app_id: u32,
    file_name: String,
    sha_hash: Vec<u8>,
    timestamp: DateTime<Utc>,
    file_size: u32,
    is_explicit_delete: bool,
}

impl SingleFileInfoCallback {
    /// Builds the result from a `Cloud.GetSingleFileInfo` response.
    pub(crate) fn from_response(
        result: EResult,
        response: CCloudGetSingleFileInfoResponse,
    ) -> Self {
        Self {
            result,
            app_id: response.app_id.unwrap_or_default(),
            file_name: truncate_str(
                response.file_name.as_deref().unwrap_or_default(),
                MAX_CLOUD_FILE_NAME_LEN,
            ),
            sha_hash: copy_bounded(
                response.sha_file.as_deref().unwrap_or_default(),
                MAX_CLOUD_SHA_HASH_LEN,
            ),
            timestamp: date_time_from_unix_time(response.time_stamp.unwrap_or_default()),
            file_size: response.raw_file_size.unwrap_or_default(),
            is_explicit_delete: response.is_explicit_delete.unwrap_or_default(),
        }
    }

    /// The result of the request.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The app id the file is for.
    pub fn app_id(&self) -> u32 {
        self.app_id
    }

    /// The name of the file that was requested.
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// The SHA hash of the file.
    pub fn sha_hash(&self) -> &[u8] {
        &self.sha_hash
    }

    /// The timestamp of the file.
    pub fn timestamp(&self) -> DateTime<Utc> {
        self.timestamp
    }

    /// The size of the file.
    pub fn file_size(&self) -> u32 {
        self.file_size
    }

    /// Whether the file was explicitly deleted by the user.
    pub fn is_explicit_delete(&self) -> bool {
        self.is_explicit_delete
    }
}

/// The result of sharing a cloud file.
#[derive(Clone, Debug)]
pub struct ShareFileCallback {
    result: EResult,
    ugc_id: u64,
}

impl ShareFileCallback {
    /// Builds the result from a `Cloud.ShareFile` response.
    pub(crate) fn from_response(result: EResult, response: CCloudShareFileResponse) -> Self {
        Self {
            result,
            ugc_id: response.hcontent.unwrap_or_default(),
        }
    }

    /// The result of the request.
    pub fn result(&self) -> EResult {
        self.result
    }

    /// The resulting UGC handle.
    pub fn ugc_id(&self) -> u64 {
        self.ugc_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ugc_details_are_truncated_to_the_caps() {
        let mut response = CCloudGetFileDetailsResponse::default();
        response.rangecheck_host = Some("h".repeat(MAX_CLOUD_HOST_LEN + 10));
        let details = response.details.get_or_insert_with(Default::default);
        details.url = Some("u".repeat(MAX_CLOUD_URL_LEN + 10));
        details.filename = Some("f".repeat(MAX_CLOUD_FILE_NAME_LEN + 10));
        details.file_sha = Some("s".repeat(MAX_CLOUD_SHA_TEXT_LEN + 10));

        let callback = UGCDetailsCallback::from_response(EResult::OK, response);

        assert_eq!(MAX_CLOUD_URL_LEN, callback.url().len());
        assert_eq!(MAX_CLOUD_FILE_NAME_LEN, callback.file_name().len());
        assert_eq!(MAX_CLOUD_SHA_TEXT_LEN, callback.file_sha().len());
        assert_eq!(MAX_CLOUD_HOST_LEN, callback.rangecheck_host().len());
    }

    #[test]
    fn normal_ugc_details_are_unchanged() {
        let mut response = CCloudGetFileDetailsResponse::default();
        response.rangecheck_host = Some("cdn.example.com".to_string());
        let details = response.details.get_or_insert_with(Default::default);
        details.appid = Some(10);
        details.ugcid = Some(99);
        details.url = Some("https://example.com/file".to_string());
        details.filename = Some("save.dat".to_string());
        details.file_sha = Some("abc123".to_string());

        let callback = UGCDetailsCallback::from_response(EResult::OK, response);

        assert_eq!(10, callback.app_id());
        assert_eq!(99, callback.ugc_id());
        assert_eq!("https://example.com/file", callback.url());
        assert_eq!("save.dat", callback.file_name());
        assert_eq!("abc123", callback.file_sha());
        assert_eq!("cdn.example.com", callback.rangecheck_host());
    }

    #[test]
    fn single_file_info_is_truncated_to_the_caps() {
        let mut response = CCloudGetSingleFileInfoResponse::default();
        response.file_name = Some("f".repeat(MAX_CLOUD_FILE_NAME_LEN + 10));
        response.sha_file = Some(vec![0xAA; MAX_CLOUD_SHA_HASH_LEN + 10]);

        let callback = SingleFileInfoCallback::from_response(EResult::OK, response);

        assert_eq!(MAX_CLOUD_FILE_NAME_LEN, callback.file_name().len());
        assert_eq!(MAX_CLOUD_SHA_HASH_LEN, callback.sha_hash().len());
    }

    #[test]
    fn normal_single_file_info_is_unchanged() {
        let mut response = CCloudGetSingleFileInfoResponse::default();
        response.app_id = Some(10);
        response.file_name = Some("save.dat".to_string());
        response.sha_file = Some(vec![1, 2, 3, 4]);

        let callback = SingleFileInfoCallback::from_response(EResult::OK, response);

        assert_eq!(10, callback.app_id());
        assert_eq!("save.dat", callback.file_name());
        assert_eq!(&[1u8, 2, 3, 4][..], callback.sha_hash());
    }
}
