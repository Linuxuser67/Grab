//! Cache for upstream "latest release" lookups, used by the Check for Updates
//! button.
//!
//! Upstream release endpoints may rate-limit repeated checks, so cache the
//! result across manual clicks. Gallery-dl's stable Codeberg lookup also reads
//! its release checksum file. Network lookups run on Grab's Tokio runtime;
//! this module is awaited from GLib tasks, and reqwest panics without a runtime.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Freshness for a "Check for Updates" click.
pub const MANUAL_MAX_AGE_SECS: u64 = 15 * 60;

/// Latest upstream release tags, plus the SHA-256 of the gallery-dl asset the
/// installer would fetch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latest {
    pub ytdlp: Option<String>,
    pub deno: Option<String>,
    pub gallerydl: Option<String>,
    pub gallerydl_digest: Option<String>,
}

impl Latest {
    /// Only a complete answer is cached. A partial one (rate limit, outage) is
    /// retried on the next check instead of being pinned for 15 minutes.
    fn is_complete(&self) -> bool {
        self.ytdlp.is_some()
            && self.deno.is_some()
            && self.gallerydl.is_some()
            && self.gallerydl_digest.is_some()
    }
}

#[derive(Serialize, Deserialize)]
struct Stored {
    checked_at: u64,
    latest: Latest,
}

fn cache_path() -> PathBuf {
    crate::video_tools::user_lib_dir().join("update-check.json")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A stored check is usable while it is younger than `max_age`. A stamp from
/// the future (the clock moved back) is never trusted.
pub(crate) fn is_fresh(checked_at: u64, now: u64, max_age: u64) -> bool {
    checked_at <= now && now - checked_at < max_age
}

/// Maximum accepted cache size; legitimate entries are a few hundred bytes.
const CACHE_MAX_BYTES: usize = 256 * 1024;

/// Whether a stored entry may be trusted: the lib dir must pass the same
/// secure-dir check used for executables from it, the answer must be
/// complete, and every cached field must be a well-formed tag/digest.
fn cached_latest_trusted(stored: &Stored, dir_ok: bool) -> bool {
    if !dir_ok || !stored.latest.is_complete() {
        return false;
    }
    let latest = &stored.latest;
    let tag_ok = |tag: &Option<String>| {
        tag.as_deref()
            .is_some_and(crate::video_tools::valid_release_tag)
    };
    tag_ok(&latest.ytdlp)
        && tag_ok(&latest.deno)
        && tag_ok(&latest.gallerydl)
        && latest
            .gallerydl_digest
            .as_deref()
            .is_some_and(crate::video_tools::valid_sha256_digest)
}

fn read_cache(path: &Path) -> Option<Stored> {
    let bytes = crate::bounded_file::read_regular_file_bounded(path, CACHE_MAX_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn write_cache(path: &Path, stored: &Stored) {
    if let Ok(text) = serde_json::to_string(stored) {
        // Best effort: a failed write only means the next check fetches again.
        // write_private writes a create_new 0600 temp and renames, so a
        // planted symlink at the cache path is never followed/truncated.
        let _ = crate::video_staging::write_private(path, text.as_bytes()).await;
    }
}

/// The three upstream lookups, awaited together. Each one already runs on the
/// Tokio runtime, and [`latest`] calls this from inside that runtime.
async fn fetch_all() -> Latest {
    let (ytdlp, deno, gallery) = tokio::join!(
        crate::video::latest_ytdlp_tag(),
        crate::video::latest_deno_tag(),
        crate::gallery_tools::latest_gallerydl_release(),
    );
    let (gallerydl, gallerydl_digest) = match gallery {
        Some((tag, digest)) => (Some(tag), digest),
        None => (None, None),
    };
    Latest {
        ytdlp,
        deno,
        gallerydl,
        gallerydl_digest,
    }
}

/// Latest upstream releases, from the cache while it is younger than
/// `max_age` seconds. The work always runs on Grab's Tokio runtime, whatever
/// context the caller is in.
pub async fn latest(max_age: u64) -> Latest {
    let handle = crate::runtime::tokio_rt().spawn(async move {
        let path = cache_path();
        let dir_ok =
            crate::video_tools::secure_lib_dir(&crate::video_tools::user_lib_dir(), false);
        if let Some(stored) = read_cache(&path)
            && cached_latest_trusted(&stored, dir_ok)
            && is_fresh(stored.checked_at, now_secs(), max_age)
        {
            return stored.latest;
        }
        let latest = fetch_all().await;
        if latest.is_complete() {
            let stored = Stored {
                checked_at: now_secs(),
                latest: latest.clone(),
            };
            write_cache(&path, &stored).await;
        }
        latest
    });
    // A panicked lookup reads as "no answer" rather than taking the caller down.
    handle.await.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_cache_with_ffmpeg_field_is_accepted() {
        let old = r#"{
            "ytdlp":"2026.10.15",
            "ffmpeg":"n8.0",
            "quickjs":"0.17.0",
            "gallerydl":"2026.10.15",
            "gallerydl_digest":null
        }"#;
        let parsed: Latest = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.ytdlp.as_deref(), Some("2026.10.15"));
        assert_eq!(
            parsed.deno, None,
            "legacy QuickJS cache cannot stand in for Deno"
        );
        assert!(!parsed.is_complete());
        assert_eq!(parsed.gallerydl.as_deref(), Some("2026.10.15"));
    }

    #[test]
    fn cache_round_trip_uses_async_filesystem_operations() {
        let path = std::env::temp_dir().join(format!(
            "grab-update-cache-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos()),
        ));
        let latest = Latest {
            ytdlp: Some("2026.10.15".into()),
            deno: Some("v2.9.8".into()),
            gallerydl: Some("v1.32.17".into()),
            gallerydl_digest: Some("a".repeat(64)),
        };
        let expected = Stored {
            checked_at: 1_234,
            latest,
        };

        let actual = crate::runtime::tokio_rt().block_on(async {
            write_cache(&path, &expected).await;
            read_cache(&path)
        });

        let _ = std::fs::remove_file(&path);
        let actual = actual.expect("cache file should round-trip");
        assert_eq!(actual.checked_at, expected.checked_at);
        assert_eq!(actual.latest, expected.latest);
    }

    #[test]
    fn freshness_respects_age_and_clock_skew() {
        assert!(is_fresh(1_000, 1_500, 600));
        assert!(!is_fresh(1_000, 1_700, 600));
        // Stamped in the future: a moved-back clock must not pin an answer.
        assert!(!is_fresh(2_000, 1_500, 600));
    }

    #[test]
    fn only_a_complete_answer_is_cached() {
        let mut latest = Latest {
            ytdlp: Some("2026.10.15".into()),
            deno: Some("v2.9.8".into()),
            gallerydl: Some("v1.32.17".into()),
            gallerydl_digest: Some("a".repeat(64)),
        };
        assert!(latest.is_complete());
        latest.gallerydl_digest = None;
        assert!(!latest.is_complete());
        latest.gallerydl_digest = Some("a".repeat(64));
        latest.deno = None;
        assert!(!latest.is_complete());
    }

    #[test]
    fn cache_entry_with_malformed_fields_is_not_trusted() {
        let stored = Stored {
            checked_at: 1_234,
            latest: Latest {
                ytdlp: Some("../../evil".into()),
                deno: Some("v2.9.8".into()),
                gallerydl: Some("v1.32.17".into()),
                gallerydl_digest: Some("not-a-digest".into()),
            },
        };
        assert!(
            !cached_latest_trusted(&stored, true),
            "planted cache entries with malformed tags/digests must not be trusted"
        );
    }

    #[test]
    fn oversized_cache_file_is_rejected() {
        let path = std::env::temp_dir().join(format!(
            "grab-update-cache-oversized-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos()),
        ));
        let oversized = Stored {
            checked_at: 1_234,
            latest: Latest {
                ytdlp: Some("a".repeat(CACHE_MAX_BYTES + 1)),
                deno: Some("v2.9.8".into()),
                gallerydl: Some("v1.32.17".into()),
                gallerydl_digest: Some("a".repeat(64)),
            },
        };
        std::fs::write(
            &path,
            serde_json::to_string(&oversized).expect("encode oversized cache"),
        )
        .expect("write oversized cache");
        let actual = read_cache(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            actual.is_none(),
            "a cache file beyond the size bound must be rejected, not loaded whole"
        );
    }
}
