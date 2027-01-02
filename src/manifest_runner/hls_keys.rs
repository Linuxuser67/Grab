//! Per-job cache for the clear key of an encrypted HLS segment.
//!
//! An `EXT-X-KEY` tag names its key by `URI`; the download path needs the
//! sixteen key bytes to open the segments that tag protects. The key is
//! fetched through the job's guarded client — the same host policy, referer,
//! cookies and proxy a segment request uses — and kept in memory for the
//! lifetime of the job: key bytes are never written to a file and never
//! logged, and [`HlsKeyCache`]'s `Debug` output reports only how many keys it
//! holds. One URI is fetched once, however many segments it protects.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use tokio::sync::OnceCell;
use url::Url;

use super::{ManifestResourceClients, ManifestRunError, Resource, send_manifest_resource_request};
use crate::manifest::HlsKeyMethod;
use crate::manifest_keys::ContentKey;

/// Length of an AES-128 clear key: the only body a key URI may return.
pub(crate) const HLS_KEY_BYTES: usize = 16;

/// The clear key one planned HLS segment is protected with: where its bytes
/// live, which method protects the segment, and the IV that opens it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SegmentKey {
    /// Key `URI`, resolved against the playlist it was read from.
    pub(crate) url: Url,
    pub(crate) method: HlsKeyMethod,
    /// The explicit `IV` attribute, else the media-sequence derived IV.
    pub(crate) iv: [u8; HLS_KEY_BYTES],
}

/// Serves the clear key of every protected segment of one job.
#[derive(Default)]
pub(crate) struct HlsKeyCache {
    entries: Mutex<HashMap<String, Arc<OnceCell<Arc<ContentKey>>>>>,
}

impl fmt::Debug for HlsKeyCache {
    /// Key material never reaches a log: report how many keys the job holds.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = self
            .entries
            .lock()
            .map_err(|_| fmt::Error)?
            .values()
            .filter(|cell| cell.initialized())
            .count();
        write!(formatter, "HlsKeyCache({held} keys)")
    }
}

impl HlsKeyCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The 16 key bytes that live at `url`, fetched once per job.
    ///
    /// # Errors
    /// The network class when the key URI cannot be reached, and a failed run
    /// when the body is not a 16-byte AES-128 key.
    pub(crate) async fn key_for(
        &self,
        clients: ManifestResourceClients<'_>,
        url: &Url,
    ) -> Result<Arc<ContentKey>, ManifestRunError> {
        let cell = self.cell(url.as_str())?;
        let fetched = cell
            .get_or_try_init(|| async { fetch_clear_key(clients, url).await })
            .await?;
        Ok(Arc::clone(fetched))
    }

    /// The single-flight slot one key URI owns.
    fn cell(&self, uri: &str) -> Result<Arc<OnceCell<Arc<ContentKey>>>, ManifestRunError> {
        let mut entries = self.entries.lock().map_err(|_| {
            ManifestRunError::Failed("The HLS key cache lock is poisoned".to_string())
        })?;
        Ok(Arc::clone(entries.entry(uri.to_string()).or_default()))
    }
}

/// Fetch one key body into memory, validating that it is a 16-byte key.
async fn fetch_clear_key(
    clients: ManifestResourceClients<'_>,
    url: &Url,
) -> Result<Arc<ContentKey>, ManifestRunError> {
    let host = key_host(url)?;
    let resource = Resource {
        url: url.clone(),
        range: None,
        filename: "hls-key.bin".to_string(),
        key: true,
        segment_key: None,
    };
    let response = send_manifest_resource_request(
        clients,
        &resource,
        "HLS key",
        "Timed out while requesting the HLS key",
        "Could not retrieve the HLS key",
    )
    .await
    .map_err(|_| key_unreachable(host))?;
    if !response.status().is_success() {
        return Err(key_unreachable(host));
    }
    let mut body = Vec::with_capacity(HLS_KEY_BYTES + 1);
    let mut stream = response.into_body_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| key_unreachable(host))?;
        if body.len().saturating_add(chunk.len()) > HLS_KEY_BYTES {
            return Err(key_wrong_length(host));
        }
        body.extend_from_slice(&chunk);
    }
    let bytes: [u8; HLS_KEY_BYTES] = body.try_into().map_err(|_| key_wrong_length(host))?;
    Ok(Arc::new(ContentKey::from_bytes(bytes)))
}

/// The host of a key URI: the only part of it an error message may carry.
pub(crate) fn key_host(url: &Url) -> Result<&str, ManifestRunError> {
    url.host_str()
        .ok_or_else(|| ManifestRunError::Failed("The HLS key URI does not name a host".to_string()))
}

/// The network class: the key URI could not be reached. The message names the
/// key's host only — never its path, and never a query that may carry a token.
pub(crate) fn key_unreachable(host: &str) -> ManifestRunError {
    ManifestRunError::Retryable(format!(
        "Could not retrieve the HLS key from {host}, which this download needs to open its segments"
    ))
}

/// A key URI that answered with something other than one 16-byte key.
pub(crate) fn key_wrong_length(host: &str) -> ManifestRunError {
    ManifestRunError::Failed(format!(
        "The HLS key from {host} is not a 16-byte AES-128 key"
    ))
}

/// The wrong-key class: the key was fetched, but it does not open the
/// segment. A padding or pattern mismatch means the key — or its IV — is
/// wrong rather than the transfer, so the run retires instead of retrying.
pub(crate) fn wrong_key(host: &str, segment: &str, detail: &str) -> ManifestRunError {
    ManifestRunError::Failed(format!(
        "The HLS key from {host} is the wrong key for segment {segment}: {detail}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Key bytes that must never appear in any diagnostic output.
    const SECRET_KEY: [u8; HLS_KEY_BYTES] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];

    #[test]
    fn key_cache_debug_reports_no_key_material() {
        let cache = HlsKeyCache::new();
        let cell = cache
            .cell("https://cdn.example.test/key.bin")
            .expect("cache slot");
        assert!(
            cell.set(Arc::new(ContentKey::from_bytes(SECRET_KEY)))
                .is_ok()
        );
        let text = format!("{cache:?}");
        assert_eq!(text, "HlsKeyCache(1 keys)");
        assert!(
            !text.contains("0001020304050607"),
            "key bytes leaked: {text}"
        );
    }

    #[test]
    fn a_key_uri_without_a_host_is_rejected() {
        let url = Url::parse("data:application/octet-stream;base64,AAAA")
            .expect("data URI parses as a URL");
        assert!(key_host(&url).is_err());
    }

    #[test]
    fn the_network_class_names_only_the_host() {
        let url = Url::parse("https://cdn.example.test/key.bin?token=abc").expect("key URI");
        let host = key_host(&url).expect("key URI has a host");
        let error = key_unreachable(host);
        let message = error.to_string();
        assert!(matches!(error, ManifestRunError::Retryable(_)));
        assert!(message.contains("cdn.example.test"), "{message}");
        assert!(!message.contains("token"), "{message}");
        assert!(!message.contains("/key.bin"), "{message}");
    }

    #[test]
    fn the_wrong_key_class_names_the_host_and_the_segment() {
        let error = wrong_key("cdn.example.test", "segment-000.ts", "padding mismatch");
        let message = error.to_string();
        assert!(matches!(error, ManifestRunError::Failed(_)));
        assert!(message.contains("wrong key"), "{message}");
        assert!(message.contains("cdn.example.test"), "{message}");
        assert!(message.contains("segment-000.ts"), "{message}");
    }

    #[test]
    fn a_short_key_body_is_rejected() {
        let message = key_wrong_length("cdn.example.test").to_string();
        assert!(message.contains("16-byte"), "{message}");
        assert!(message.contains("cdn.example.test"), "{message}");
    }
}
