//! Rate parsing/pacing + progress text: limits, throttle cell, chunk pacing, status formatting.

use crate::engine_msg::EngineMsg;
use crate::file_names::fmt_bytes;
use gettextrs::{gettext, ngettext};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Parse a speed limit into bytes/sec. Bare K/M/G and KiB/MiB/GiB are binary;
/// KB/MB/GB are decimal. A trailing /s is optional; None means unlimited or invalid.
fn strip_rate_suffix<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    let start = value.len().checked_sub(suffix.len())?;
    let actual = value.get(start..)?;
    actual
        .eq_ignore_ascii_case(suffix)
        .then_some(&value[..start])
}

pub(crate) fn parse_rate(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let s = strip_rate_suffix(s, "/s").unwrap_or(s).trim_end();
    let (number, multiplier) = [
        ("gib", 1024u64.pow(3)),
        ("gb", 1_000_000_000),
        ("g", 1024u64.pow(3)),
        ("mib", 1024u64.pow(2)),
        ("mb", 1_000_000),
        ("m", 1024u64.pow(2)),
        ("kib", 1024),
        ("kb", 1_000),
        ("k", 1024),
    ]
    .into_iter()
    .find_map(|(suffix, multiplier)| {
        strip_rate_suffix(s, suffix).map(|number| (number, multiplier))
    })
    .unwrap_or((s, 1));

    let value = number.trim().parse::<f64>().ok()?;
    let bytes_per_second = value * multiplier as f64;
    if !bytes_per_second.is_finite()
        || bytes_per_second < 1.0
        || bytes_per_second >= u64::MAX as f64
    {
        return None;
    }
    Some(bytes_per_second as u64)
}

/// Live cap in bytes/sec (0 = unlimited), one atomic for all engines; `gio::Settings` is main-thread-only, hence the hop.
static LIVE_RATE_LIMIT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn publish_rate_limit(settings: &crate::settings::AppSettings) {
    LIVE_RATE_LIMIT.store(
        parse_rate(settings.speed_limit().as_str()).unwrap_or(0),
        Ordering::Relaxed,
    );
}

pub(crate) fn live_rate_limit() -> Option<u64> {
    match LIVE_RATE_LIMIT.load(Ordering::Relaxed) {
        0 => None,
        r => Some(r),
    }
}

/// Progress message for the direct engine (HTTP rows carry no upload counters).
pub(crate) fn progress_msg(downloaded: u64, total: Option<u64>) -> EngineMsg {
    EngineMsg::Progress {
        downloaded,
        total,
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    }
}

/// Upper bound on one pacing sleep so live limit changes take effect promptly.
const PACE_SLICE: Duration = Duration::from_millis(250);

/// Pacing state with a rate epoch: when the live limit changes
/// mid-download the epoch resets, so bytes sent under the old limit
/// create neither debt nor credit under the new one.
pub(crate) struct PaceState {
    paced: u64,
    start: Instant,
    rate: Option<u64>,
}

impl PaceState {
    pub(crate) fn new() -> Self {
        Self::with_rate(live_rate_limit())
    }

    fn with_rate(rate: Option<u64>) -> Self {
        Self {
            paced: 0,
            start: Instant::now(),
            rate,
        }
    }

    fn sync_rate(&mut self, rate: Option<u64>) {
        if self.rate != rate {
            self.rate = rate;
            self.paced = 0;
            self.start = Instant::now();
        }
    }

    /// Throttle one chunk against the current live limit.
    pub(crate) async fn pace(&mut self, n: usize) {
        self.pace_with_rate(n, live_rate_limit).await;
    }

    /// Pace against a supplied rate source so the timing logic can be tested
    /// without mutating the process-wide settings atomic.
    async fn pace_with_rate(&mut self, n: usize, current_rate: impl Fn() -> Option<u64>) {
        self.sync_rate(current_rate());
        let Some(rate) = self.rate else {
            return;
        };
        self.paced += n as u64;
        loop {
            let wait = self.paced as f64 / rate as f64 - self.start.elapsed().as_secs_f64();
            if wait <= 0.0 {
                return;
            }
            // Clamp in f64 space: an absurd rate/byte ratio must not overflow
            // Duration::from_secs_f64 before it is capped to the pace slice.
            let slice = Duration::from_secs_f64(wait.min(PACE_SLICE.as_secs_f64()));
            tokio::time::sleep(slice).await;
            let current = current_rate();
            if current != self.rate {
                self.sync_rate(current);
                return;
            }
        }
    }
}

/// "{downloaded} of {total}" for progress rows (Files copy-dialog convention).
/// The connector word is translatable; the byte sizes come localized from GLib.
/// An estimated total is prefixed with `~` so it is not mistaken for an exact size.
pub(crate) fn format_amounts(downloaded: u64, total: u64, estimated: bool) -> String {
    let total = if estimated {
        format!("~{}", fmt_bytes(total))
    } else {
        fmt_bytes(total)
    };
    gettext("{downloaded} of {total}")
        .replace("{downloaded}", &fmt_bytes(downloaded))
        .replace("{total}", &total)
}

/// Human ETA (longest whole unit) for the HIG's "About {eta} left" phrasing. Pure for tests.
pub(crate) fn fmt_eta(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        ngettext("1 hour", "{n} hours", h as u32).replace("{n}", &h.to_string())
    } else if m > 0 {
        ngettext("1 minute", "{n} minutes", m as u32).replace("{n}", &m.to_string())
    } else {
        ngettext("1 second", "{n} seconds", s as u32).replace("{n}", &s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{PaceState, parse_rate};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn pace_wakes_when_speed_limit_is_removed() {
        let rate_limit = Arc::new(AtomicU64::new(5));
        let rate_for_pacing = Arc::clone(&rate_limit);
        let mut pace = PaceState::with_rate(Some(5));

        let rate_for_removal = Arc::clone(&rate_limit);
        let remove_limit = async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            rate_for_removal.store(0, Ordering::Relaxed);
        };
        let outcome = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(
                remove_limit,
                pace.pace_with_rate(16 * 1024, move || {
                    match rate_for_pacing.load(Ordering::Relaxed) {
                        0 => None,
                        rate => Some(rate),
                    }
                })
            );
        })
        .await;
        assert!(
            outcome.is_ok(),
            "removing the speed limit should wake the paced download"
        );
    }

    #[test]
    fn parses_binary_and_decimal_rate_suffixes() {
        let cases = [
            ("500K", 512_000),
            ("2M", 2_097_152),
            ("1.5G", 1_610_612_736),
            ("500KB", 500_000),
            ("2MB", 2_000_000),
            ("500KiB", 512_000),
            ("1.5 MiB/s", 1_572_864),
            ("1.5 MB/s", 1_500_000),
            ("2M/s", 2_097_152),
            ("500", 500),
        ];

        for (input, expected) in cases {
            assert_eq!(parse_rate(input), Some(expected), "{input}");
        }
    }

    #[test]
    fn rejects_empty_zero_and_unknown_rate_suffixes() {
        for input in [
            "",
            " ",
            "0",
            "0K",
            "-1M",
            "500XB",
            "500KBps",
            "2.0.0M",
            "1MB/s extra",
        ] {
            assert_eq!(parse_rate(input), None, "{input}");
        }
    }
}
