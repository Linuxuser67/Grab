//! Progress-line parsing: the `[Grab];` template model, merge/leg detectors
//! and pump helpers. Leaf module (no crate deps).

/// Progress reports are throttled to this many bytes between row updates, so
/// the bar stays live on slow links without churning the UI.
pub(crate) const PROGRESS_GRANULARITY: u64 = 16384;

/// One parsed template line: absolute byte counts (never percents), so callers
/// accumulate instead of re-deriving. `total` folds the estimate fallback;
/// `None` means unknown (live/unsized), not zero. `speed`/`eta` are parsed but
/// not consumed (the pump recomputes both from ticks) — they document the line
/// shape. `finished` marks a leg boundary: yt-dlp prints one per completed
/// format and `downloaded_bytes` resets for the next leg.
#[derive(Debug, PartialEq)]
pub(crate) struct YtProgress {
    pub downloaded: Option<u64>,
    pub total: Option<u64>,
    pub speed: Option<f64>,
    pub eta: Option<u64>,
    pub finished: bool,
}

pub(crate) fn parse_ytdlp_template(line: &str) -> Option<YtProgress> {
    let rest = line.strip_prefix("[Grab];")?;
    let mut f = rest.split(';');
    let status = f.next()?;
    // "error" lines carry no usable counts; finished lines do.
    if status == "error" {
        return None;
    }
    let num = |s: Option<&str>| {
        s.filter(|v| *v != "NA")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    let downloaded = num(f.next()).map(|v| v as u64);
    let total = num(f.next()).map(|v| v as u64);
    let estimate = num(f.next()).map(|v| v as u64);
    let speed = num(f.next());
    let eta = f
        .next()
        .filter(|v| *v != "NA" && *v != "Unknown")
        .and_then(|v| v.parse::<u64>().ok());
    Some(YtProgress {
        downloaded,
        total: total.or(estimate),
        speed,
        eta,
        finished: status == "finished",
    })
}

/// One tagged per-file event from the parent-owned yt-dlp playlist runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum YtdlpPlaylistEvent {
    Started {
        file_id: String,
        playlist_index: usize,
        filename: String,
    },
    Progress {
        file_id: String,
        playlist_index: usize,
        downloaded: Option<u64>,
        total: Option<u64>,
    },
    Finished {
        file_id: String,
        playlist_index: usize,
        path: String,
    },
}

/// Decode one JSON string field.
fn parse_event_string(raw: &str) -> Option<String> {
    serde_json::from_str::<String>(raw).ok()
}

/// Decode a nonnegative JSON number, including floats, or a JSON string containing one.
fn parse_event_u64(raw: &str) -> Option<u64> {
    if let Ok(value) = serde_json::from_str::<u64>(raw) {
        return Some(value);
    }
    let value = serde_json::from_str::<f64>(raw).ok().or_else(|| {
        serde_json::from_str::<String>(raw)
            .ok()?
            .parse::<f64>()
            .ok()
    })?;
    (value.is_finite() && value >= 0.0).then_some(value as u64)
}

fn parse_event_index(raw: &str) -> Option<usize> {
    usize::try_from(parse_event_u64(raw)?).ok()
}

/// Parse one invocation-tagged playlist event. The marker is built once by
/// the runner; yt-dlp JSON-encodes values so tabs/newlines cannot split fields.
pub(crate) fn parse_ytdlp_playlist_event(
    line: &str,
    event_marker: &str,
) -> Option<YtdlpPlaylistEvent> {
    let line = line.trim_end_matches(['\r', '\n']);
    let mut fields = line.strip_prefix(event_marker)?.split('\t');

    match fields.next()? {
        "START" => {
            let file_id = parse_event_string(fields.next()?)?;
            let playlist_index = parse_event_index(fields.next()?)?;
            let filename = parse_event_string(fields.next()?)?;
            if file_id.is_empty() || fields.next().is_some() {
                return None;
            }
            Some(YtdlpPlaylistEvent::Started {
                file_id,
                playlist_index,
                filename,
            })
        }
        "DONE" => {
            let file_id = parse_event_string(fields.next()?)?;
            let playlist_index = parse_event_index(fields.next()?)?;
            let path = parse_event_string(fields.next()?)?;
            if file_id.is_empty() || path.is_empty() || fields.next().is_some() {
                return None;
            }
            Some(YtdlpPlaylistEvent::Finished {
                file_id,
                playlist_index,
                path,
            })
        }
        "PROGRESS" => {
            let file_id = parse_event_string(fields.next()?)?;
            let playlist_index = parse_event_index(fields.next()?)?;
            let status = parse_event_string(fields.next()?)?;
            let downloaded = parse_event_u64(fields.next()?);
            let raw_total = fields.next()?;
            let raw_estimate = fields.next()?;
            if file_id.is_empty() || status == "error" || fields.next().is_some() {
                return None;
            }
            Some(YtdlpPlaylistEvent::Progress {
                file_id,
                playlist_index,
                downloaded,
                total: parse_event_u64(raw_total).or_else(|| parse_event_u64(raw_estimate)),
            })
        }
        _ => None,
    }
}

/// Whether a `--newline` line announces a merge/extract phase.
pub(crate) fn is_ytdlp_merge_line(line: &str) -> bool {
    line.starts_with("[Merger]") || line.starts_with("[ExtractAudio]")
}

/// Final path from `--print after_move:filepath`: a bare absolute
/// path line (every other stdout line carries a `[tag]` prefix).
pub(crate) fn parse_ytdlp_after_move(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    (!trimmed.is_empty() && !trimmed.starts_with('[') && trimmed.starts_with('/'))
        .then_some(trimmed)
}

/// Whether a refined-up total must move the current leg's denominator. A stale
/// smaller denominator saturates early: once downloaded passes it every cell
/// reads done while the bar still shows partial. Any growth adopts the bigger
/// denominator; growth adoptions only ever raise it, so rebuilds are bounded
/// by new high-water marks and can never oscillate. Downward wobble never
/// adopts here: the bar keeps the bigger denominator, so bar and grid stay
/// consistent on a stale larger total (sharp drops go through
/// `estimate_collapsed` below).
pub(crate) fn grid_needs_rebuild(grid_total: Option<u64>, total: u64) -> bool {
    total > 0 && grid_total.is_none_or(|g| total > g)
}

/// Whether a collapsed HLS estimate invalidates the current denominator.
/// `total_bytes_estimate` can spike to ~2x the true total then revise sharply
/// down; keeping the spike sizes the bar for a phantom total it can never
/// fill. A downward revision beyond wobble adopts the correction.
/// Within-leg wobble only; leg transitions come from `finished`.
pub(crate) fn estimate_collapsed(max_total: Option<u64>, total: u64) -> bool {
    match max_total {
        Some(m) if m > 0 => total > 0 && total.saturating_mul(4) < m.saturating_mul(3),
        _ => false,
    }
}

/// Progress state for one HLS attempt across format legs.
///
/// yt-dlp reports leg-local byte counts, which freeze a sticky-max bar when a
/// small leg starts. Instead each finished leg's bytes are banked once and the
/// bar/grid both render from cumulative `(completed + leg)` numbers — one
/// value, two views. Leg boundaries come only from yt-dlp's `finished` status
/// and fire exactly once via `leg_seen`; duplicate `finished` lines are no-ops.
#[derive(Default)]
pub(crate) struct HlsProgress {
    /// Actual bytes banked from finished legs (capped per leg, see `update`).
    completed: u64,
    /// Max bytes seen in the current leg, capped at its total.
    leg_have: u64,
    /// Current leg's denominator (`None` = unknown: indeterminate, as before).
    leg_total: Option<u64>,
    /// Whether the current leg has seen a progress line. A `finished` with
    /// no prior progress is a duplicate/stray, not a new leg to bank.
    leg_seen: bool,
}

/// Cumulative progress for one template line: the pump renders the bar from
/// exactly these two numbers, and the HLS grid derives its cells from the
/// same fraction. No `SegmentsInit`/`PieceDone` needed for HLS rows.
/// (`fraction` itself is intentionally NOT precomputed: the pump owns the
/// single downloaded/total→fraction formula, so there is only one place
/// that can drift.)
pub(crate) struct DisplayProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

impl HlsProgress {
    /// Fold one parsed template line into canonical cumulative progress.
    /// Returns `None` on `finished` lines: the leg is banked internally and
    /// the next `downloading` line publishes the new cumulative denominator.
    /// This avoids emitting a transient 100% frame at every leg boundary.
    /// Pure for tests.
    pub(crate) fn update(
        &mut self,
        downloaded: Option<u64>,
        total: Option<u64>,
        finished: bool,
    ) -> Option<DisplayProgress> {
        // Authoritative leg boundary: yt-dlp prints `finished` once per
        // completed format leg. Bank the leg's actual bytes (capped at its
        // estimate — estimates overshoot) and reset for the next leg.
        // One `finished` event banks at most one active leg.
        if finished {
            // Fold the finished line's counts first: it may carry final bytes
            // not seen on any downloading line. Suppression stays flag-keyed
            // (leg_seen), so a stray finished still can't bank.
            if let Some(d) = downloaded {
                let cap = self
                    .leg_total
                    .or(total.filter(|&t| t > 0))
                    .unwrap_or(u64::MAX);
                self.leg_have = self.leg_have.max(d.min(cap));
            }
            if self.leg_seen {
                let bank = self.leg_have.min(self.leg_total.unwrap_or(self.leg_have));
                self.completed += bank;
            }
            self.leg_have = 0;
            self.leg_total = None;
            self.leg_seen = false;
            return None;
        }

        if let Some(t) = total.filter(|&t| t > 0) {
            match self.leg_total {
                // First known total starts the first leg.
                None => {
                    self.leg_total = Some(t);
                }
                Some(_) => {
                    if grid_needs_rebuild(self.leg_total, t) {
                        // Refined-up estimate: adopt the bigger denominator.
                        self.leg_total = Some(t);
                    } else if estimate_collapsed(self.leg_total, t)
                        && downloaded.is_some_and(|d| t >= d)
                    {
                        // Sharp downward revision that still contains what we
                        // have: adopt it rather than sizing for a phantom peak.
                        self.leg_total = Some(t);
                        // Tripwire: if no `finished` line ever arrives for this
                        // leg, `leg_have` stays pinned above the adopted total
                        // and the bar freezes. Log so the next frozen-bar
                        // report points at the missing signal, not the math.
                        if self.leg_have > t {
                            tracing::debug!(
                                "HlsProgress: collapse-adopted total {} below leg_have {}; \
                                 bar may freeze without a finished line",
                                t,
                                self.leg_have
                            );
                        }
                    }
                    // Otherwise: ordinary wobble, keep the denominator.
                    // Leg transitions come only from `finished` above.
                }
            }
        }
        if let Some(d) = downloaded {
            let cap = self.leg_total.unwrap_or(u64::MAX);
            self.leg_have = self.leg_have.max(d.min(cap));
            self.leg_seen = true;
        }
        Some(DisplayProgress {
            downloaded: self.completed + self.leg_have,
            total: self.leg_total.map(|l| self.completed + l),
        })
    }
}

/// Cap on the carried partial line: a child can stream without newlines, and
/// this buffer only feeds debug logging.
const MAX_PENDING_TRACE_BYTES: usize = 64 * 1024;

/// Trace yt-dlp's selected-format line as it streams past, to audit our pick
/// against yt-dlp's own sort and id aliasing. `pending` carries a line split
/// across 4 KiB reads, bounded so a newline-less stream cannot grow it forever.
pub(crate) fn trace_format_lines(pending: &mut String, chunk: &[u8]) {
    pending.push_str(&String::from_utf8_lossy(chunk));
    while let Some(pos) = pending.find('\n') {
        let line: String = pending.drain(..=pos).collect();
        let line = line.trim_end();
        if is_format_selection_line(line) {
            tracing::debug!("{line}");
        }
    }
    if pending.len() > MAX_PENDING_TRACE_BYTES {
        let keep_from = pending.floor_char_boundary(pending.len() - MAX_PENDING_TRACE_BYTES);
        pending.replace_range(..keep_from, "");
    }
}

/// Whether a yt-dlp stderr line announces the selected formats.
pub(crate) fn is_format_selection_line(line: &str) -> bool {
    line.contains("Downloading ") && line.contains("format(s)")
}

/// Last non-blank line of captured child output, for error detail.
/// `fallback` names the tool when the output carries nothing usable.
pub(crate) fn last_log_line(output: &str, fallback: &str) -> String {
    output
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(fallback)
        .trim()
        .to_string()
}

/// Last `ERROR:` line of captured child output, for failure detail: yt-dlp
/// prints a Python traceback after its error line, so the last non-blank line
/// is usually a useless `File "...", line N, in ...`.
pub(crate) fn last_error_line(output: &str, fallback: &str) -> String {
    output
        .lines()
        .rev()
        .find_map(|l| {
            let trimmed = l.trim();
            if trimmed.starts_with("ERROR:") {
                Some(trimmed.to_owned())
            } else {
                None
            }
        })
        .unwrap_or_else(|| last_log_line(output, fallback))
}

#[cfg(test)]
mod playlist_event_tests {
    use super::{YtdlpPlaylistEvent, parse_ytdlp_playlist_event};

    const MARKER: &str = "@GRAB:testnonce:";

    #[test]
    fn rejects_events_from_other_invocations_and_unscoped_output() {
        assert_eq!(
            parse_ytdlp_playlist_event(
                "@GRAB:othernonce:DONE\t\"abc123\"\t4\t\"/tmp/a.mp4\"",
                MARKER,
            ),
            None
        );
        assert_eq!(
            parse_ytdlp_playlist_event("[GrabPlaylistDone];abc123;4;/tmp/a.mp4", MARKER),
            None
        );
    }

    #[test]
    fn parses_tagged_playlist_file_events() {
        assert_eq!(
            parse_ytdlp_playlist_event(
                "@GRAB:testnonce:START\t\"abc123\"\t4\t\"/tmp/004 - title.mp4\"",
                MARKER
            ),
            Some(YtdlpPlaylistEvent::Started {
                file_id: "abc123".to_string(),
                playlist_index: 4,
                filename: "/tmp/004 - title.mp4".to_string(),
            })
        );
        assert_eq!(
            parse_ytdlp_playlist_event(
                "@GRAB:testnonce:PROGRESS\t\"abc123\"\t4\t\"downloading\"\t512\t1024\t\"NA\"",
                MARKER
            ),
            Some(YtdlpPlaylistEvent::Progress {
                file_id: "abc123".to_string(),
                playlist_index: 4,
                downloaded: Some(512),
                total: Some(1024),
            })
        );
        assert_eq!(
            parse_ytdlp_playlist_event(
                "@GRAB:testnonce:DONE\t\"abc123\"\t4\t\"/tmp/a;final.mp4\"",
                MARKER
            ),
            Some(YtdlpPlaylistEvent::Finished {
                file_id: "abc123".to_string(),
                playlist_index: 4,
                path: "/tmp/a;final.mp4".to_string(),
            })
        );
        assert_eq!(
            parse_ytdlp_playlist_event(
                "@GRAB:testnonce:PROGRESS\t\"abc123\"\t4\t\"error\"\t\"NA\"\t\"NA\"\t\"NA\"",
                MARKER
            ),
            None
        );
    }

    #[test]
    fn json_fields_preserve_delimiters_and_escaped_newlines() {
        assert_eq!(
            parse_ytdlp_playlist_event(
                r#"@GRAB:testnonce:START	"extractor;id;with;semicolons"	7	"/tmp/title; with \"quotes\"\ncontinued.mp4""#,
                MARKER
            ),
            Some(YtdlpPlaylistEvent::Started {
                file_id: "extractor;id;with;semicolons".to_string(),
                playlist_index: 7,
                filename: "/tmp/title; with \"quotes\"\ncontinued.mp4".to_string(),
            })
        );
    }

    #[test]
    fn parses_float_estimates_and_rejects_invalid_numbers() {
        use super::parse_event_u64;

        assert_eq!(parse_event_u64("1234.75"), Some(1234));
        assert_eq!(parse_event_u64(r#""1234.75""#), Some(1234));
        assert_eq!(parse_event_u64("42"), Some(42));
        assert_eq!(parse_event_u64(r#""42""#), Some(42));
        assert_eq!(parse_event_u64("-1.0"), None);
        assert_eq!(parse_event_u64(r#""NaN""#), None);
        assert_eq!(parse_event_u64("1e100"), Some(u64::MAX));
    }

    #[test]
    fn playlist_progress_uses_float_estimate_when_exact_total_is_unknown() {
        let event = [
            "@GRAB:testnonce:PROGRESS",
            r#""abc123""#,
            "4",
            r#""downloading""#,
            "128",
            r#""NA""#,
            "1234.75",
        ]
        .join("\t");

        assert_eq!(
            parse_ytdlp_playlist_event(&event, MARKER),
            Some(YtdlpPlaylistEvent::Progress {
                file_id: "abc123".to_string(),
                playlist_index: 4,
                downloaded: Some(128),
                total: Some(1234),
            })
        );
    }

    #[test]
    fn rejects_malformed_json_and_invalid_indices() {
        assert_eq!(
            parse_ytdlp_playlist_event(
                "@GRAB:testnonce:START\t\"abc123\"\t\"not-an-index\"\t\"file.mp4\"",
                MARKER
            ),
            None
        );
        assert_eq!(
            parse_ytdlp_playlist_event("@GRAB:testnonce:DONE\t\"abc123\"\t4\tnot-json", MARKER),
            None
        );
    }
}
