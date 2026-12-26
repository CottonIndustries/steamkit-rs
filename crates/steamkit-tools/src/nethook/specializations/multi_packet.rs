//! Multi messages, which carry several Steam messages in their body.

use std::fmt;
use std::io::Read;

use flate2::read::GzDecoder;
use steamkit_protos::steam::CMsgMulti;

use crate::nethook::body::Body;
use crate::nethook::message_reading;
use crate::nethook::render::{body_node, debug_node, TreeNode};
use crate::nethook::specializations::{ExtraObject, Specialization, SpecializationContext};

/// Largest `CMsgMulti` body the analyzer inflates (mirrors NetHook2).
const MAX_MULTI_UNZIPPED: u32 = 64 * 1024 * 1024;

/// Why a compressed Multi body was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MultiInflateError {
    /// The capture declared more decompressed data than the analyzer allows.
    DeclaredTooLarge(u32),
    /// The gzip stream was corrupt or truncated.
    DecompressFailed,
    /// The stream did not inflate to exactly the declared size.
    SizeMismatch { declared: usize, inflated: usize },
}

impl fmt::Display for MultiInflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MultiInflateError::DeclaredTooLarge(declared) => write!(
                f,
                "declared decompressed size {declared} exceeds {MAX_MULTI_UNZIPPED} bytes"
            ),
            MultiInflateError::DecompressFailed => {
                write!(f, "unable to decompress the Multi message body")
            }
            MultiInflateError::SizeMismatch { declared, inflated } => write!(
                f,
                "decompressed size {inflated} does not match the declared size {declared}"
            ),
        }
    }
}

/// Inflates a compressed Multi body without ever producing more than the
/// declared size plus one byte, which is enough to detect an oversize stream.
fn inflate_multi_body(
    message_body: &[u8],
    size_unzipped: u32,
) -> Result<Vec<u8>, MultiInflateError> {
    // The declared length comes from the capture file: check it before
    // allocating anything.
    if size_unzipped > MAX_MULTI_UNZIPPED {
        return Err(MultiInflateError::DeclaredTooLarge(size_unzipped));
    }

    let decoder = GzDecoder::new(message_body);
    let mut decoder = decoder.take(u64::from(size_unzipped) + 1);
    let mut decompressed = Vec::new();
    decoder
        .read_to_end(&mut decompressed)
        .map_err(|_| MultiInflateError::DecompressFailed)?;

    if decompressed.len() != size_unzipped as usize {
        return Err(MultiInflateError::SizeMismatch {
            declared: size_unzipped as usize,
            inflated: decompressed.len(),
        });
    }

    Ok(decompressed)
}

/// Decodes the messages a multiplexed message carries.
pub struct MultiPacketSpecialization;

impl Specialization for MultiPacketSpecialization {
    fn read_extra_objects(
        &self,
        body: &Body,
        context: &SpecializationContext<'_>,
    ) -> Vec<ExtraObject> {
        let multi = match body.decode_as::<CMsgMulti>() {
            Some(multi) => multi,
            None => return Vec::new(),
        };

        let message_body = multi.message_body.clone().unwrap_or_default();
        let size_unzipped = multi.size_unzipped.unwrap_or_default();

        let data = if size_unzipped > 0 {
            match inflate_multi_body(&message_body, size_unzipped) {
                Ok(decompressed) => decompressed,
                Err(error) => {
                    return vec![ExtraObject::new(
                        "Multi",
                        TreeNode::new(
                            format!("NetHookError encountered whilst parsing item: {error}"),
                            None,
                        ),
                    )];
                }
            }
        } else {
            message_body
        };

        let mut objects = Vec::new();
        let mut offset = 0usize;

        while offset + 4 <= data.len() {
            let length = i32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]);

            offset += 4;

            if length < 0 {
                break;
            }

            let length = (length as usize).min(data.len() - offset);
            let inner = &data[offset..offset + length];
            offset += length;

            if let Ok(message) = message_reading::read_message(inner) {
                let name = message_reading::emsg_to_string_name(message.raw_emsg);

                let mut node = TreeNode::new(name.clone(), None);
                node.children.push(debug_node(
                    "Header",
                    &format!("{:?}", message.header),
                    context.show_unset_fields,
                ));
                node.children.push(body_node(&message.body, context.show_unset_fields));

                if !message.payload.is_empty() {
                    node.children.push(TreeNode::new(
                        "Payload",
                        Some(hex::encode(&message.payload).to_uppercase()),
                    ));
                }

                objects.push(ExtraObject::new(name, node));
            }
        }

        objects
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::GzEncoder;
    use flate2::Compression;
    use prost::Message as _;
    use steamkit::base::generated::steam_language::EMsg;
    use steamkit::util::msg_util::make_msg;

    use super::*;
    use crate::nethook::dump::NetHookDump;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn gzip_zeros(len: usize) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        let chunk = [0u8; 8192];
        let mut remaining = len;

        while remaining > 0 {
            let count = remaining.min(chunk.len());
            encoder.write_all(&chunk[..count]).unwrap();
            remaining -= count;
        }

        encoder.finish().unwrap()
    }

    fn multi_body(multi: CMsgMulti) -> Body {
        let bytes = multi.encode_to_vec();

        Body::Protobuf {
            type_name: "CMsgMulti".to_owned(),
            bytes,
            message: Box::new(multi),
        }
    }

    #[test]
    fn inflates_a_valid_stream_and_rejects_mismatched_or_corrupt_ones() {
        let body = vec![1, 2, 3];

        assert_eq!(Ok(body.clone()), inflate_multi_body(&gzip(&body), 3));
        assert_eq!(
            Err(MultiInflateError::SizeMismatch {
                declared: 4,
                inflated: 3,
            }),
            inflate_multi_body(&gzip(&body), 4)
        );
        assert_eq!(
            Err(MultiInflateError::DecompressFailed),
            inflate_multi_body(b"not gzip", 3)
        );
    }

    #[test]
    fn rejects_a_declared_size_above_the_cap_before_decompressing() {
        assert_eq!(
            Err(MultiInflateError::DeclaredTooLarge(MAX_MULTI_UNZIPPED + 1)),
            inflate_multi_body(&[], MAX_MULTI_UNZIPPED + 1)
        );
        assert_eq!(
            Err(MultiInflateError::DeclaredTooLarge(u32::MAX)),
            inflate_multi_body(&gzip(&[1, 2, 3]), u32::MAX)
        );
    }

    #[test]
    fn rejects_a_stream_that_inflates_past_the_declared_size() {
        let compressed = gzip_zeros(128 * 1024);

        assert_eq!(
            Err(MultiInflateError::SizeMismatch {
                declared: 1024,
                inflated: 1025,
            }),
            inflate_multi_body(&compressed, 1024)
        );
    }

    #[test]
    fn rejects_a_gzip_bomb_that_expands_past_the_cap() {
        let compressed = gzip_zeros(MAX_MULTI_UNZIPPED as usize + 1);

        assert_eq!(
            Err(MultiInflateError::SizeMismatch {
                declared: MAX_MULTI_UNZIPPED as usize,
                inflated: MAX_MULTI_UNZIPPED as usize + 1,
            }),
            inflate_multi_body(&compressed, MAX_MULTI_UNZIPPED)
        );
    }

    #[test]
    fn parses_a_legitimate_multi_message() {
        let mut inner = Vec::new();
        inner.extend_from_slice(&make_msg(EMsg::Multi, true).to_le_bytes());
        inner.extend_from_slice(&0i32.to_le_bytes());

        let mut payload = Vec::new();
        payload.extend_from_slice(&(inner.len() as u32).to_le_bytes());
        payload.extend_from_slice(&inner);

        let body = multi_body(CMsgMulti {
            size_unzipped: Some(payload.len() as u32),
            message_body: Some(gzip(&payload)),
        });
        let dump = NetHookDump::new();
        let context = SpecializationContext {
            dump: &dump,
            show_unset_fields: false,
        };

        let objects = MultiPacketSpecialization.read_extra_objects(&body, &context);

        assert_eq!(1, objects.len());
        assert!(!objects[0].node.name.contains("NetHookError"));
    }

    #[test]
    fn reports_an_error_node_for_an_oversized_multi_message() {
        let body = multi_body(CMsgMulti {
            size_unzipped: Some(MAX_MULTI_UNZIPPED + 1),
            message_body: Some(Vec::new()),
        });
        let dump = NetHookDump::new();
        let context = SpecializationContext {
            dump: &dump,
            show_unset_fields: false,
        };

        let objects = MultiPacketSpecialization.read_extra_objects(&body, &context);

        assert_eq!(1, objects.len());
        assert!(objects[0].node.name.contains("NetHookError"));
    }
}
