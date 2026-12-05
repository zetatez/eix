//! The attachment shape the daemon actually puts on the wire.
//!
//! Mirrors `eix_core::event::ImageAttachment` field for field, with `serde`
//! defaults so an older event that omits `blob`/`bytes` still parses. Parsing
//! is deliberately tolerant per entry: one malformed attachment must not throw
//! away a transcript row, and it never reaches the network.

use super::{Limits, Placeholder};
use serde::Deserialize;
use serde_json::Value;

/// One image attachment from `user_message.payload.images[]`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Attachment {
    /// Path as the user typed it. Display only: it names a file on the
    /// computer, which this device cannot open.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub mime: String,
    /// Base64 without a `data:` prefix. Empty on modern prompts.
    #[serde(default)]
    pub data: String,
    /// Content-addressed blob id (64 lowercase hex digits).
    #[serde(default)]
    pub blob: Option<String>,
    /// Original size in bytes, when the daemon recorded it.
    #[serde(default)]
    pub bytes: Option<u64>,
}

/// Images attached to one transcript event payload.
///
/// Returns an empty list for an assistant message, a malformed `images` field,
/// or a payload without one; a broken entry is skipped rather than failing the
/// row.
pub fn transcript_images(payload: &Value) -> Vec<Attachment> {
    let Some(images) = payload.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };
    images
        .iter()
        .filter_map(|image| serde_json::from_value(image.clone()).ok())
        .collect()
}

/// Where the bytes for one attachment would come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Base64 text from the event. Decoding is the worker's job, so this stays
    /// a `String` and the caller never allocates the decoded payload.
    Inline(String),
    /// A blob id, resolvable only through [`super::BlobFetch`].
    Blob(String),
    /// `http(s)://` reference: never fetched by this client.
    RemoteUrl(String),
    /// A path on the computer: never opened on the handheld.
    LocalPath(String),
    /// Nothing usable in the event.
    Empty,
}

impl Attachment {
    /// Classify the attachment without decoding it.
    ///
    /// The base64 length is checked against the byte limit, so an oversized
    /// payload is refused before anything allocates. A `blob` wins over `path`,
    /// matching the daemon's precedence (a modern prompt sets `blob` and keeps
    /// the display path).
    pub fn source(&self, limits: Limits) -> Result<Source, Placeholder> {
        if !self.data.is_empty() {
            // base64 expands 3 bytes to 4 chars; this check needs no allocation.
            let estimated = (self.data.len() as u64).saturating_mul(3) / 4;
            if estimated > limits.max_bytes as u64 {
                return Err(Placeholder::TooLarge {
                    bytes: estimated,
                    limit: limits.max_bytes as u64,
                });
            }
            return Ok(Source::Inline(self.data.clone()));
        }
        if let Some(blob) = self
            .blob
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            return if is_blob_id(blob) {
                Ok(Source::Blob(blob.to_string()))
            } else {
                Err(Placeholder::BadReference)
            };
        }
        let path = self.path.trim();
        if path.is_empty() {
            return Ok(Source::Empty);
        }
        if path.starts_with("http://") || path.starts_with("https://") {
            return Ok(Source::RemoteUrl(path.to_string()));
        }
        Ok(Source::LocalPath(path.to_string()))
    }
}

/// Base64 with optional whitespace, as JSON encoders and hand-edited fixtures
/// emit it. Rejects anything the standard alphabet cannot produce. Called on the
/// worker thread, never on the caller's.
pub(super) fn decode_inline(data: &str) -> Result<Vec<u8>, Placeholder> {
    let compact: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    decode_base64(compact.as_bytes()).ok_or(Placeholder::DecodeFailed)
}

/// Strict RFC 4648 decoder for the standard alphabet, padding optional.
fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let value = |byte: u8| -> Option<u8> {
        Some(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut chunk = [0u8; 4];
    let mut filled = 0;
    for &byte in input {
        if byte == b'=' {
            break;
        }
        chunk[filled] = value(byte)?;
        filled += 1;
        if filled == 4 {
            out.push((chunk[0] << 2) | (chunk[1] >> 4));
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
            out.push((chunk[2] << 6) | chunk[3]);
            filled = 0;
        }
    }
    match filled {
        0 => {}
        2 => out.push((chunk[0] << 2) | (chunk[1] >> 4)),
        3 => {
            out.push((chunk[0] << 2) | (chunk[1] >> 4));
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
        }
        // A single trailing sextet cannot encode a byte.
        _ => return None,
    }
    Some(out)
}

/// The daemon's rule for a content id: 64 hex digits, or it is not a blob.
fn is_blob_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> super::super::Limits {
        super::super::Limits::default()
    }

    /// Padding is optional on the wire, so the decoder must handle each
    /// remainder class and reject an impossible single trailing sextet.
    #[test]
    fn base64_decoding_covers_every_remainder_class() {
        assert_eq!(decode_base64(b"TWFu").as_deref(), Some(&b"Man"[..]));
        assert_eq!(decode_base64(b"TWE=").as_deref(), Some(&b"Ma"[..]));
        assert_eq!(decode_base64(b"TWE").as_deref(), Some(&b"Ma"[..]));
        assert_eq!(decode_base64(b"TQ==").as_deref(), Some(&b"M"[..]));
        assert_eq!(decode_base64(b"TQ").as_deref(), Some(&b"M"[..]));
        assert!(decode_base64(b"T").is_none(), "one sextet is not a byte");
        assert!(decode_base64(b"T!").is_none(), "alphabet is strict");
        assert_eq!(decode_base64(b"").as_deref(), Some(&b""[..]));
    }

    #[test]
    fn whitespace_in_inline_data_is_tolerated_but_garbage_is_not() {
        let spaced = Attachment {
            data: "TW\nFu ".to_string(),
            ..Attachment::default()
        };
        // Classification keeps the text; the worker compacts and decodes it.
        assert_eq!(
            spaced.source(limits()),
            Ok(Source::Inline("TW\nFu ".to_string()))
        );
        assert_eq!(decode_inline("TW\nFu ").as_deref(), Ok(&b"Man"[..]));
        let broken = Attachment {
            data: "not base64!".to_string(),
            ..Attachment::default()
        };
        assert_eq!(
            broken.source(limits()),
            Ok(Source::Inline("not base64!".to_string())),
            "length passes; the alphabet is checked when the worker decodes"
        );
        assert_eq!(decode_inline("not base64!"), Err(Placeholder::DecodeFailed));
    }

    #[test]
    fn blob_precedes_path_and_paths_are_classified() {
        let blob = Attachment {
            path: "/home/user/a.png".to_string(),
            blob: Some("d".repeat(64)),
            ..Attachment::default()
        };
        assert_eq!(blob.source(limits()), Ok(Source::Blob("d".repeat(64))));
        let url = Attachment {
            path: "https://example.com/a.png".to_string(),
            ..Attachment::default()
        };
        assert_eq!(
            url.source(limits()),
            Ok(Source::RemoteUrl("https://example.com/a.png".into()))
        );
        // A short or non-hex "blob" is a bad reference, not a path.
        let bad = Attachment {
            blob: Some("deadbeef".to_string()),
            ..Attachment::default()
        };
        assert_eq!(bad.source(limits()), Err(Placeholder::BadReference));
        assert_eq!(Attachment::default().source(limits()), Ok(Source::Empty));
    }

    #[test]
    fn oversized_inline_data_is_refused_from_its_length_alone() {
        let small = super::super::Limits {
            max_bytes: 8,
            ..limits()
        };
        // 4000 chars would decode to ~3000 bytes; refuse without decoding.
        let attachment = Attachment {
            data: "A".repeat(4000),
            ..Attachment::default()
        };
        match attachment.source(small) {
            Err(Placeholder::TooLarge { bytes, limit }) => {
                assert_eq!(limit, 8);
                assert!(bytes >= 3000, "estimate names the real size: {bytes}");
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn malformed_entries_are_skipped_and_a_missing_field_is_empty() {
        let payload = serde_json::json!({
            "images": [
                {"data": "TWFu", "mime": "image/png"},
                "not an object",
                {"path": 7}
            ]
        });
        let images = transcript_images(&payload);
        assert_eq!(images.len(), 1, "only the readable entry survives");
        assert_eq!(images[0].data, "TWFu");
        assert!(transcript_images(&serde_json::json!({"text": "hi"})).is_empty());
        assert!(transcript_images(&serde_json::json!({"images": "nope"})).is_empty());
    }
}
