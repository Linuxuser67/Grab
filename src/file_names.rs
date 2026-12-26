//! File-name primitives: sanitize, split, dedupe, derive, atomic rename, piece sizing, byte formatting.

use gio::prelude::FileExt as _;

/// Validate one filename component using the host platform's path semantics.
pub(crate) fn is_single_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.chars().any(char::is_control)
        && std::path::Path::new(name)
            .file_name()
            .and_then(|component| component.to_str())
            == Some(name)
}

/// Split stem and extension (last dot only; leading dot is stem). Pure.
fn split_stem_ext(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], Some(&name[i..])),
        _ => (name, None),
    }
}

/// Cap filename to filesystem limits, keeping extension; reserves room for the ` (n)` suffix.
pub(crate) fn shorten_filename(name: &str) -> String {
    const MAX_FILENAME_BYTES: usize = 240;
    if name.len() <= MAX_FILENAME_BYTES {
        return name.to_string();
    }
    let (stem, ext) = split_stem_ext(name);
    let ext_len = ext.map_or(0, str::len);
    // If the extension alone exceeds the budget, drop it: a 240-byte
    // "extension" is pathological, and keeping it would produce a name
    // over 255 bytes (ENAMETOOLONG).
    if ext_len >= MAX_FILENAME_BYTES {
        let keep = stem.floor_char_boundary(MAX_FILENAME_BYTES);
        return stem[..keep].to_string();
    }
    let keep = stem.floor_char_boundary(MAX_FILENAME_BYTES - ext_len);
    match ext {
        Some(e) => format!("{}{e}", &stem[..keep]),
        None => stem[..keep].to_string(),
    }
}

/// Fold to ASCII like yt-dlp `--restrict-filenames` (accents to base, other non-ASCII to `_`, quotes/controls dropped, `_` collapsed).
/// Extension kept; empty stem falls back to `"file"`.
pub(crate) fn restrict_filename_ascii(name: &str) -> String {
    let (stem, ext) = split_stem_ext(name);
    let stem = fold_ascii_part(stem);
    let stem = if stem.is_empty() {
        "file".to_string()
    } else {
        stem
    };
    let out = match ext {
        Some(e) => format!("{stem}{}", fold_ascii_part(e)),
        None => stem,
    };
    // The fold keeps dots: "..ф" -> "..", "._" -> ".", "a.фф" -> "a.".
    // Re-validate so a server-supplied name can't escape to parent dir.
    let out = out.trim_end_matches('.').to_string();
    if out.is_empty() || !sane_filename(&out) {
        "file".to_string()
    } else {
        out
    }
}

/// Fold one filename part (stem or extension) to ASCII.
fn fold_ascii_part(part: &str) -> String {
    /// Base-letter fold for accented Latin; unlisted becomes `_` in caller.
    fn fold_accent(c: char) -> Option<&'static str> {
        match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' => Some("a"),
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => Some("e"),
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'ĭ' | 'į' => Some("i"),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ǒ' => Some("o"),
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ǔ' => Some("u"),
            'ý' | 'ÿ' => Some("y"),
            'ñ' | 'ń' | 'ň' => Some("n"),
            'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => Some("c"),
            'ß' => Some("ss"),
            'æ' => Some("ae"),
            'œ' => Some("oe"),
            'ð' | 'ď' | 'đ' => Some("d"),
            'þ' => Some("th"),
            'ł' => Some("l"),
            'š' | 'ś' | 'ŝ' | 'ş' => Some("s"),
            'ž' | 'ź' | 'ż' => Some("z"),
            'ğ' => Some("g"),
            'ř' => Some("r"),
            'ť' | 'ţ' => Some("t"),
            'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' | 'Ǎ' => Some("A"),
            'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => Some("E"),
            'Ì' | 'Í' | 'Î' | 'Ï' | 'Ī' | 'Ĭ' | 'Į' => Some("I"),
            'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' | 'Ǒ' => Some("O"),
            'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' | 'Ǔ' => Some("U"),
            'Ý' | 'Ÿ' => Some("Y"),
            'Ñ' | 'Ń' | 'Ň' => Some("N"),
            'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => Some("C"),
            'Æ' => Some("AE"),
            'Œ' => Some("OE"),
            'Ð' | 'Ď' | 'Đ' => Some("D"),
            'Þ' => Some("TH"),
            'Ł' => Some("L"),
            'Š' | 'Ś' | 'Ŝ' | 'Ş' => Some("S"),
            'Ž' | 'Ź' | 'Ż' => Some("Z"),
            'Ğ' => Some("G"),
            'Ř' => Some("R"),
            'Ť' | 'Ţ' => Some("T"),
            _ => None,
        }
    }

    let mut out = String::with_capacity(part.len());
    for c in part.chars() {
        if let Some(base) = fold_accent(c) {
            out.push_str(base);
        } else if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            out.push(c);
        } else if c == '"' || c.is_control() {
            continue;
        } else {
            // NFKD handles decomposable accents beyond the explicit table.
            // Drop combining marks and keep the existing safe ASCII policy.
            let source = c.to_string();
            let normalized = glib::normalize(&source, glib::NormalizeMode::All);
            let before = out.len();
            for folded in normalized.chars() {
                if folded.is_ascii_alphanumeric() || matches!(folded, '-' | '_' | '.') {
                    out.push(folded);
                } else if folded.is_ascii() && folded != '"' && !folded.is_control() {
                    out.push('_');
                }
                // Non-ASCII combining marks left after NFKD are discarded.
                // Unmapped symbols still fall back to "_" below.
            }
            if out.len() == before {
                out.push('_');
            }
        }
    }
    collapse_underscores(&out).trim_matches('_').to_string()
}

/// Collapse runs of `_` into one. Shared by `fold_ascii_part` and
/// `sanitize_folder_name`; each applies its own edge trim afterward.
fn collapse_underscores(s: &str) -> String {
    let mut collapsed = String::with_capacity(s.len());
    let mut prev_underscore = false;
    for c in s.chars() {
        if c == '_' {
            if prev_underscore {
                continue;
            }
            prev_underscore = true;
        } else {
            prev_underscore = false;
        }
        collapsed.push(c);
    }
    collapsed
}

/// Append ` (n)` before extension until `taken` is false, e.g. `f.iso` taken returns `f (1).iso`.
pub fn dedupe_filename(filename: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(filename) {
        return filename.to_string();
    }
    let (stem, ext) = match filename.rfind('.') {
        Some(i) if i > 0 => (&filename[..i], Some(&filename[i + 1..])),
        _ => (filename, None),
    };
    let mut n = 1;
    for _ in 1..=9999 {
        let cand = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{filename} ({n})"),
        };
        if !taken(&cand) {
            return cand;
        }
        n += 1;
    }
    // Absurd collisions: return next candidate anyway rather than stat-ing forever.
    match ext {
        Some(e) => format!("{stem} ({n}).{e}"),
        None => format!("{filename} ({n})"),
    }
}

/// File stem of a finished-name candidate; `""` when none (never reserves).
pub(crate) fn name_stem(name: &str) -> &str {
    std::path::Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
}

/// Explicit bidi controls (escapes, never literal glyphs: invisible in source).
pub(crate) fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Folder-safe form of a collection title (playlist, stories, highlights):
/// path separators, NUL, controls and bidi overrides become `_`, runs
/// collapse and edges trim; falls back to `"collection"` when nothing
/// survives. Pure.
pub(crate) fn sanitize_folder_name(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for c in title.chars() {
        if c == '/' || c == '\\' || c == '\0' || c.is_control() || is_bidi_control(c) {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    // Collapse runs and trim edges, mirroring the ASCII fold's tidying.
    let collapsed = collapse_underscores(&out);
    let trimmed = collapsed.trim_matches(|c| c == '_' || c == ' ' || c == '.');
    if trimmed.is_empty() {
        "collection".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Whether `p` squats a directory name without being a real dir: a symlink
/// (checked with `symlink_metadata`, which doesn't follow the link — a
/// symlink reads as a symlink even when its target is a dir) or any non-dir.
fn is_squatter(p: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(md) => {
            let ft = md.file_type();
            ft.is_symlink() || !ft.is_dir()
        }
        // Nothing there: the name is free.
        Err(_) => false,
    }
}

/// Atomically create `base/name` as a real directory, reusing an existing
/// real dir but never following a planted symlink into place. `create_dir`
/// (not `_all`) is the atomic check-and-create; a post-create
/// `symlink_metadata` re-check closes the residual race, and retries are
/// bounded so a persistent squatter can't spin forever. Fail-closed:
/// denied creates and exhausted retries return an error instead of an
/// unverified path a caller might write through.
pub(crate) fn create_guarded_dir(
    base: &std::path::Path,
    name: &str,
) -> std::io::Result<std::path::PathBuf> {
    // Keep the old ensure-parents behavior; only the leaf is guarded.
    let _ = std::fs::create_dir_all(base);
    let mut tried: Vec<String> = Vec::new();
    for _ in 0..32 {
        let candidate = dedupe_filename(name, |n| {
            tried.iter().any(|t| t.as_str() == n) || is_squatter(&base.join(n))
        });
        tried.push(candidate.clone());
        let path = base.join(&candidate);
        match std::fs::create_dir(&path) {
            Ok(()) => {
                // We created it: only a swap in the gap after create could
                // leave a non-dir here — retry under a fresh name.
                if !is_squatter(&path) {
                    return Ok(path);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // A real dir (pre-existing, or ours from an earlier retry)
                // is reused, preserving share-the-folder semantics; a
                // symlink or non-dir squatter dedupes on the next round.
                if let Ok(md) = std::fs::symlink_metadata(&path)
                    && md.file_type().is_dir()
                {
                    return Ok(path);
                }
            }
            Err(e) => return Err(e),
        }
    }
    // Absurd contention: fail closed instead of handing back a candidate
    // nobody verified (it may be a planted symlink by now).
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a guarded directory",
    ))
}

/// Titled subfolder for a collection, created eagerly and reused
/// when the collection is added again. Never follows a pre-existing symlink:
/// a planted link — or any non-dir squatter — dedupes to a fresh name
/// instead of redirecting downloads outside the download dir. The create is
/// atomic, closing the dedupe-then-create race.
pub(crate) fn collection_subdir(dir: &str, title: &str) -> std::io::Result<String> {
    let folder = shorten_filename(&sanitize_folder_name(title));
    Ok(create_guarded_dir(std::path::Path::new(dir), &folder)?
        .to_string_lossy()
        .into_owned())
}

pub(crate) fn sane_filename(s: &str) -> bool {
    !s.is_empty()
        && !s.contains('/')
        // Backslash: `basename()` in download_fetch.rs already treats it as a
        // directory separator; reject here for consistency.
        && !s.contains('\\')
        && !s.contains('\0')
        && s != "."
        && s != ".."
        // Reject controls/bidi overrides (deceive listings and notifications; servers send them).
        && !s.chars().any(|c| c.is_control() || is_bidi_control(c))
}

/// Best-effort, filesystem-friendly title derived from a page URL.
/// Prefer common collection identifiers in the query string; otherwise use the
/// last non-generic path segment. Extractor metadata remains authoritative.
pub(crate) fn title_from_url(url_str: &str) -> String {
    let Ok(parsed) = url::Url::parse(url_str) else {
        return "collection".to_string();
    };

    const QUERY_KEYS: &[&str] = &[
        "list",
        "playlist_id",
        "highlight_id",
        "collection_id",
        "album_id",
        "id",
        "v",
    ];
    let query_title = QUERY_KEYS.iter().find_map(|wanted| {
        parsed.query_pairs().find_map(|(key, value)| {
            (key.as_ref() == *wanted && !value.trim().is_empty()).then(|| value.into_owned())
        })
    });

    const GENERIC_SEGMENTS: &[&str] = &[
        "watch",
        "playlist",
        "reel",
        "reels",
        "stories",
        "highlights",
        "p",
        "post",
        "posts",
        "video",
        "videos",
        "shorts",
        "share",
    ];
    let candidate = if let Some(value) = query_title {
        value
    } else {
        parsed
            .path_segments()
            .into_iter()
            .flatten()
            .filter(|segment| !segment.is_empty())
            .rev()
            .find_map(|segment| {
                let decoded = percent_decode(segment);
                let lower = decoded.to_ascii_lowercase();
                (!GENERIC_SEGMENTS.contains(&lower.as_str())).then_some(decoded)
            })
            .unwrap_or_else(|| {
                let host = parsed.host_str().unwrap_or("collection");
                host.strip_prefix("www.").unwrap_or(host).to_string()
            })
    };

    let mut title = candidate;
    if let Some((stem, extension)) = title.rsplit_once('.') {
        const MEDIA_EXTENSIONS: &[&str] = &[
            "mp4", "m4v", "mkv", "webm", "mov", "avi", "mpg", "mpeg", "jpg", "jpeg", "png", "gif",
            "webp", "heic", "heif",
        ];
        if MEDIA_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()) {
            title = stem.to_string();
        }
    }

    title = title.replace(['-', '_'], " ");
    let title = title.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if title.is_empty() {
        "collection".to_string()
    } else {
        title.to_string()
    }
}

/// Derive a displayable filename stem from a direct HLS/DASH manifest URL.
///
/// True when a stem names only a quality rung (`sd`, `hd`, `720p`, `4k`, …):
/// every video on such a site shares it, so it cannot identify a file alone.
fn is_quality_label(stem: &str) -> bool {
    let lower = stem.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sd" | "hd" | "fhd" | "uhd" | "ld" | "2k" | "4k" | "8k"
    ) || lower.strip_suffix('p').is_some_and(|height| {
        !height.is_empty() && height.len() <= 4 && height.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// True when a path stem carries no identity: a generic manifest endpoint
/// or a quality-only label.
fn is_generic_manifest_stem(stem: &str) -> bool {
    const GENERIC_ENDPOINTS: &[&str] = &[
        "master", "playlist", "manifest", "index", "stream", "hls", "video", "videos", "dash",
    ];
    let lower = stem.to_ascii_lowercase();
    GENERIC_ENDPOINTS.contains(&lower.as_str())
        || lower.starts_with("chunklist")
        || lower.starts_with("index_")
        || is_quality_label(&lower)
}

/// Meaningful path components win; generic endpoint and quality components are skipped.
/// A quality-only final segment is qualified by its nearest descriptive
/// parent (`{id}/hd.m3u8` → `{id} hd`), since the label alone collides
/// across every video on the site.
pub(crate) fn title_from_manifest_url(url_str: &str) -> String {
    let Ok(parsed) = url::Url::parse(url_str) else {
        return "video".to_string();
    };

    let stems: Vec<String> = parsed
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let decoded = percent_decode(segment);
            let stem = decoded
                .rsplit_once('.')
                .filter(|(_, extension)| {
                    extension.eq_ignore_ascii_case("m3u8")
                        || extension.eq_ignore_ascii_case("m3u")
                        || extension.eq_ignore_ascii_case("mpd")
                })
                .map_or(decoded.as_str(), |(stem, _)| stem);
            stem.trim_matches('.').to_string()
        })
        .collect();

    let finish = |candidate: String| {
        let title = sanitize_folder_name(&candidate.replace(['-', '_'], " "));
        if title == "collection" {
            "video".to_string()
        } else {
            title
        }
    };
    if let Some(last) = stems.last()
        && is_quality_label(last)
    {
        let parent = stems[..stems.len() - 1]
            .iter()
            .rev()
            .find(|stem| !stem.is_empty() && !is_generic_manifest_stem(stem));
        let candidate = match parent {
            Some(parent) => format!("{parent} {last}"),
            None => {
                let host = parsed.host_str().unwrap_or("video");
                let host = host.strip_prefix("www.").unwrap_or(host);
                format!("{} {last}", host.replace('.', " "))
            }
        };
        return finish(candidate);
    }
    let path_title = stems.iter().rev().find_map(|stem| {
        (!stem.is_empty() && !is_generic_manifest_stem(stem)).then(|| stem.to_string())
    });
    let candidate = path_title.unwrap_or_else(|| {
        let host = parsed.host_str().unwrap_or("video").strip_prefix("www.");
        host.unwrap_or_else(|| parsed.host_str().unwrap_or("video"))
            .replace('.', " ")
    });
    finish(candidate)
}

/// Percent-decode a URL component once. Invalid UTF-8 and decoded NULs retain
/// the original component, so this never manufactures an invalid filesystem name.
pub(crate) fn percent_decode(s: &str) -> String {
    // Decoded NUL (from `%00` or a literal NUL) is rejected: filenames
    // can't contain it, so keep the literal like the old GLib path did.
    percent_encoding::percent_decode_str(s)
        .decode_utf8()
        .ok()
        .filter(|decoded| !decoded.contains('\0'))
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|| s.to_owned())
}

/// Best-effort filename from URL path via `percent_encoding`
/// (single-pass `%XX` decode, leaves `+`); falls back to the literal input,
/// then `index.html` at the call sites.
pub fn filename_from_url(url_str: &str) -> String {
    url::Url::parse(url_str)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut segs| segs.rfind(|s| !s.is_empty()).map(|s| s.to_string()))
        })
        .map(|s| percent_decode(&s))
        .filter(|s| sane_filename(s))
        .unwrap_or_else(|| "index.html".to_string())
}

/// Direct-media filename from a URL: like [`filename_from_url`], except a
/// quality-only basename (`sd.mp4`, `hd.mp4`, …) is qualified with the
/// nearest descriptive parent segment (`{id}-sd.mp4`) so downloads from
/// sites that reuse the same file name for every video stay distinct.
pub(crate) fn media_filename_from_url(url_str: &str) -> String {
    let base = filename_from_url(url_str);
    let Some((stem, extension)) = base.rsplit_once('.') else {
        return base;
    };
    let video_extension = extension.to_ascii_lowercase();
    if stem.is_empty()
        || !is_quality_label(stem)
        || !crate::gallery_argv::VIDEO_EXTENSIONS.contains(&video_extension.as_str())
    {
        return base;
    }
    let mut segments: Vec<String> = Vec::new();
    if let Ok(parsed) = url::Url::parse(url_str)
        && let Some(segs) = parsed.path_segments()
    {
        // A trailing slash makes the last segment empty while the basename is
        // still the previous one; keep the filename as the segment popped below.
        segments = segs
            .filter(|segment| !segment.is_empty())
            .map(str::to_string)
            .collect();
    }
    let parent = segments[..segments.len().saturating_sub(1)]
        .iter()
        .rev()
        .find_map(|segment| {
            let decoded = percent_decode(segment);
            let decoded = decoded.trim_matches('.');
            (!decoded.is_empty() && !is_generic_manifest_stem(decoded))
                .then(|| sanitize_folder_name(decoded))
        });
    let parent = parent.or_else(|| {
        let parsed = url::Url::parse(url_str).ok()?;
        let host = parsed.host_str()?;
        let host = host.strip_prefix("www.").unwrap_or(host);
        Some(sanitize_folder_name(host))
    });
    match parent {
        Some(parent) if !parent.is_empty() => format!("{parent}-{stem}.{extension}"),
        _ => base,
    }
}

/// Human-readable byte size via GLib's `g_format_size` (SI base-1000, localized).
pub(crate) fn fmt_bytes(n: u64) -> String {
    glib::format_size(n).to_string()
}

/// On-disk size via GIO's `measure_disk_usage` (apparent size, no symlink
/// descent); `None` when unreadable.
pub(crate) fn path_size(path: &std::path::Path) -> Option<u64> {
    let file = gio::File::for_path(path);
    file.measure_disk_usage(
        gio::FileMeasureFlags::APPARENT_SIZE,
        None::<&gio::Cancellable>,
        None,
    )
    .map(|(size, _, _)| size)
    .ok()
}

/// Off-thread [`path_size`]: `measure_disk_usage` is a recursive `du`-style
/// scan that can stall the GTK main loop on large folders, so completions
/// measure it on GIO's blocking pool and update the row when it lands.
pub(crate) async fn path_size_async(path: std::path::PathBuf) -> Option<u64> {
    gio::spawn_blocking(move || path_size(&path))
        .await
        .ok()
        .flatten()
}

/// Smallest piece: <=~4GB splits into 1MB pieces so one slow connection delays only the tail.
pub(crate) const PIECE_MIN: u64 = 1024 * 1024;
/// Largest piece: bounds per-request overhead without starving work-stealing.
pub(crate) const PIECE_MAX: u64 = 16 * 1024 * 1024;
/// Pieces per download to aim for; beyond this the piece size grows.
const PIECE_TARGET_COUNT: u64 = 4096;

/// Piece byte range; pure function of total so bitmaps survive restarts. Do not change without a queue migration.
pub(crate) fn piece_len(total: u64) -> u64 {
    total
        .div_ceil(PIECE_TARGET_COUNT)
        .clamp(PIECE_MIN, PIECE_MAX)
}

fn noreplace_unsupported(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(c) if c == libc::ENOSYS || c == libc::EINVAL || c == libc::EOPNOTSUPP
    )
}

fn link_unsupported(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(c) if c == libc::EPERM || c == libc::EOPNOTSUPP || c == libc::ENOSYS
    )
}

/// Claim `new` atomically with `create_new`, then rename `old` over the
/// private placeholder. A guard removes only the placeholder inode on failure.
fn claim_and_rename(old: &std::path::Path, new: &std::path::Path) -> std::io::Result<()> {
    claim_and_rename_while(old, new, || true)
}

fn claim_and_rename_while<F>(
    old: &std::path::Path,
    new: &std::path::Path,
    mut should_continue: F,
) -> std::io::Result<()>
where
    F: FnMut() -> bool,
{
    if !should_continue() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "publication was cancelled",
        ));
    }

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(new)?;
    let mut claim = ClaimedDestination {
        path: new,
        file,
        armed: true,
    };

    if !should_continue() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "publication was cancelled",
        ));
    }
    if !claim_still_owns_path(&claim)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "the exclusive destination claim was replaced",
        ));
    }
    if !should_continue() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "publication was cancelled",
        ));
    }

    std::fs::rename(old, new)?;
    claim.armed = false;
    Ok(())
}

/// Rename without clobbering, copying only when the filesystems differ.
pub(crate) fn rename_noreplace(
    old: &std::path::Path,
    new: &std::path::Path,
) -> std::io::Result<()> {
    match rename_noreplace_same_device(old, new) {
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => copy_noreplace(old, new),
        result => result,
    }
}

/// Perform an atomic same-filesystem no-clobber rename or link.
///
/// Unlike rename_noreplace, this helper returns EXDEV without copying.
/// Callers that need a cross-device move can prepare it asynchronously.
pub(crate) fn rename_noreplace_same_device(
    old: &std::path::Path,
    new: &std::path::Path,
) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    match rename_noreplace_sys(old, new) {
        // Old kernels (< 3.15) lack renameat2 (ENOSYS); some filesystems
        // reject the flag with EINVAL/EOPNOTSUPP: use the portable path.
        Err(error) if noreplace_unsupported(&error) => {}
        result => return result,
    }

    // Claim new via link: exists() + rename is a TOCTOU; errno arms pick the fallback.
    loop {
        match std::fs::hard_link(old, new) {
            Ok(()) => {
                if let Err(error) = std::fs::remove_file(old) {
                    tracing::warn!("rename_noreplace: linked but could not unlink source: {error}");
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Err(error),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => return Err(error),
            Err(error) if link_unsupported(&error) => {
                tracing::warn!(
                    "rename_noreplace: hard link unsupported (errno {}), using atomic claim",
                    error.raw_os_error().unwrap_or(-1)
                );
                return claim_and_rename(old, new);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Marker and suffix for named temporaries used during no-clobber publication.
pub(crate) const PUBLISH_TEMPORARY_MARKER: &str = ".grab-publish-";
pub(crate) const PUBLISH_TEMPORARY_SUFFIX: &str = ".partial";

/// Build a bounded hidden prefix from the destination file name.
fn publish_temp_prefix(destination: &std::path::Path) -> std::ffi::OsString {
    const MAX_PREFIX_NAME_BYTES: usize = 96;
    let name = destination
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("download"));

    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

        let bytes = name.as_bytes();
        let bytes = &bytes[..bytes.len().min(MAX_PREFIX_NAME_BYTES)];
        let mut prefix = Vec::with_capacity(bytes.len() + PUBLISH_TEMPORARY_MARKER.len() + 1);
        prefix.push(b'.');
        prefix.extend_from_slice(bytes);
        prefix.extend_from_slice(PUBLISH_TEMPORARY_MARKER.as_bytes());
        std::ffi::OsString::from_vec(prefix)
    }

    #[cfg(not(unix))]
    {
        let name = name.to_string_lossy();
        let end = name.floor_char_boundary(MAX_PREFIX_NAME_BYTES);
        std::ffi::OsString::from(format!(".{}{}", &name[..end], PUBLISH_TEMPORARY_MARKER))
    }
}

/// Create a hidden destination-side temporary derived from the final file name.
pub(crate) fn publish_temp_for(
    destination: &std::path::Path,
) -> std::io::Result<tempfile::NamedTempFile> {
    let parent = destination.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination has no parent directory",
        )
    })?;
    let prefix = publish_temp_prefix(destination);
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix).suffix(PUBLISH_TEMPORARY_SUFFIX);
    builder.tempfile_in(parent)
}

/// Return whether a name has the exact shape generated by `publish_temp_for`.
pub(crate) fn is_publish_temporary_name(name: &std::ffi::OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;

        let bytes = name.as_bytes();
        let Some(without_suffix) = bytes.strip_suffix(PUBLISH_TEMPORARY_SUFFIX.as_bytes()) else {
            return false;
        };
        let Some(marker_start) = without_suffix
            .windows(PUBLISH_TEMPORARY_MARKER.len())
            .rposition(|part| part == PUBLISH_TEMPORARY_MARKER.as_bytes())
        else {
            return false;
        };
        let random = &without_suffix[marker_start + PUBLISH_TEMPORARY_MARKER.len()..];
        marker_start > 1
            && bytes.first() == Some(&b'.')
            && random.len() >= 6
            && random.iter().all(u8::is_ascii_alphanumeric)
    }

    #[cfg(not(unix))]
    {
        let name = name.to_string_lossy();
        let Some(without_suffix) = name.strip_suffix(PUBLISH_TEMPORARY_SUFFIX) else {
            return false;
        };
        let Some(marker_start) = without_suffix.rfind(PUBLISH_TEMPORARY_MARKER) else {
            return false;
        };
        let random = &without_suffix[marker_start + PUBLISH_TEMPORARY_MARKER.len()..];
        marker_start > 1
            && without_suffix.starts_with('.')
            && random.len() >= 6
            && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }
}

/// Remove a path only while it still names the file held by our open descriptor.
fn remove_claimed_file(path: &std::path::Path, file: &std::fs::File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let Ok(path_metadata) = std::fs::symlink_metadata(path) else {
            return;
        };
        let Ok(file_metadata) = file.metadata() else {
            return;
        };
        if !path_metadata.file_type().is_file()
            || path_metadata.dev() != file_metadata.dev()
            || path_metadata.ino() != file_metadata.ino()
        {
            return;
        }
        let _ = std::fs::remove_file(path);
    }
    #[cfg(not(unix))]
    {
        let _ = (path, file);
    }
}

// Owns the exclusive destination claim and removes only the inode it created on failure.
struct ClaimedDestination<'path> {
    path: &'path std::path::Path,
    file: std::fs::File,
    armed: bool,
}

impl Drop for ClaimedDestination<'_> {
    fn drop(&mut self) {
        if self.armed {
            remove_claimed_file(self.path, &self.file);
        }
    }
}

fn claim_still_owns_path(claim: &ClaimedDestination<'_>) -> std::io::Result<bool> {
    let path_metadata = std::fs::symlink_metadata(claim.path)?;
    let file_metadata = claim.file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(path_metadata.file_type().is_file()
            && path_metadata.dev() == file_metadata.dev()
            && path_metadata.ino() == file_metadata.ino())
    }
    #[cfg(not(unix))]
    {
        Ok(path_metadata.file_type().is_file()
            && file_metadata.is_file()
            && path_metadata.len() == 0
            && file_metadata.len() == 0)
    }
}

/// Publish the complete destination-side temporary via the shared atomic claim helper.
///
/// The temporary already contains a fully synced copy on the destination filesystem;
/// no second copy is needed.
fn publish_by_claimed_rename<F>(
    temporary: tempfile::NamedTempFile,
    destination: &std::path::Path,
    should_continue: F,
) -> std::io::Result<()>
where
    F: FnMut() -> bool,
{
    temporary.as_file().sync_all()?;
    claim_and_rename_while(temporary.path(), destination, should_continue)
}

/// Persist a temporary without clobbering, using an exclusive claim-and-rename
/// fallback when the filesystem supports neither no-replace rename nor hard links.
pub(crate) fn persist_noclobber_with_fallback<F>(
    temporary: tempfile::NamedTempFile,
    destination: &std::path::Path,
    mut should_continue: F,
) -> std::io::Result<()>
where
    F: FnMut() -> bool,
{
    if !should_continue() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "publication was cancelled",
        ));
    }
    match temporary.persist_noclobber(destination) {
        Ok(published_file) => {
            if should_continue() {
                drop(published_file);
                Ok(())
            } else {
                remove_claimed_file(destination, &published_file);
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "publication was cancelled",
                ))
            }
        }
        Err(error) if link_unsupported(&error.error) || noreplace_unsupported(&error.error) => {
            publish_by_claimed_rename(error.file, destination, should_continue)
        }
        Err(error) => Err(error.error),
    }
}

/// Copy through a destination-local temporary and publish without replacing an existing file.
fn copy_noreplace(old: &std::path::Path, new: &std::path::Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(old)?;
    let permissions = source.metadata()?.permissions();
    let mut temporary = publish_temp_for(new)?;
    std::io::copy(&mut source, temporary.as_file_mut())?;
    temporary.as_file().set_permissions(permissions)?;
    temporary.as_file().sync_all()?;

    persist_noclobber_with_fallback(temporary, new, || true)?;

    if let Err(error) = std::fs::remove_file(old) {
        tracing::warn!("copy_noreplace: published but could not unlink source: {error}");
    }
    Ok(())
}

/// Safe Rustix wrapper for Linux renameat2(RENAME_NOREPLACE).
#[cfg(target_os = "linux")]
fn rename_noreplace_sys(old: &std::path::Path, new: &std::path::Path) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        old,
        rustix::fs::CWD,
        new,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(std::io::Error::from)
}
/// Whether a row name is the URL-derived intake name (modulo ` (N)` suffixes). Pure for tests.
pub(crate) fn is_url_derived_name(current: &str, page_url: &str) -> bool {
    let derived = filename_from_url(page_url);
    current == derived || strip_dedupe_suffix(current) == derived
}

/// Strip intake-dedupe suffix (`watch (12)` → `watch`); ASCII-boundary ops only, never splits non-ASCII mid-codepoint. Pure.
pub(crate) fn strip_dedupe_suffix(name: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], Some(&name[i..])),
        _ => (name, None),
    };
    if let Some(open) = stem.rfind(" (") {
        let inner = &stem[open + 2..];
        if !inner.is_empty()
            && inner
                .strip_suffix(')')
                .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        {
            let base = &stem[..open];
            if base.is_empty() {
                return name.to_string();
            }
            return match ext {
                Some(e) => format!("{base}{e}"),
                None => base.to_string(),
            };
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Unique scratch dir per test (never a shared staging parent).
    fn unique_dir(tag: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("grab-guarded-{tag}-{}-{n}", std::process::id()))
    }

    fn plant_symlink(link: &std::path::Path, target: &std::path::Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn guarded_dir_creates_real_dir() {
        let base = unique_dir("create");
        let got = create_guarded_dir(&base, "Videos").expect("guarded dir");
        assert_eq!(got, base.join("Videos"));
        assert!(got.is_dir() && !got.is_symlink());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn guarded_dir_dedupes_planted_symlink() {
        let base = unique_dir("symlink");
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("evil-target");
        std::fs::write(&target, b"do not touch").unwrap();
        plant_symlink(&base.join("Videos"), &target);

        let got = create_guarded_dir(&base, "Videos").expect("guarded dir");
        // Deduped past the squatter, never through it.
        assert_ne!(got, base.join("Videos"));
        assert!(got.is_dir() && !got.is_symlink());
        // The planted link and its target are untouched.
        assert!(base.join("Videos").is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"do not touch");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn guarded_dir_dedupes_non_dir_squatter() {
        let base = unique_dir("file");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("Videos"), b"squatter").unwrap();

        let got = create_guarded_dir(&base, "Videos").expect("guarded dir");
        assert_ne!(got, base.join("Videos"));
        assert!(got.is_dir());
        // The squatting file is untouched.
        assert_eq!(std::fs::read(base.join("Videos")).unwrap(), b"squatter");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn guarded_dir_errors_when_create_denied() {
        // A regular file as base makes every create fail with
        // NotADirectory regardless of the test user's privileges
        // (a mode-based denial does not hold for root runners).
        let base = unique_dir("denied");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        std::fs::write(&base, b"not a directory").unwrap();
        let got = create_guarded_dir(&base, "Videos");
        assert!(
            got.is_err(),
            "a denied create must fail closed instead of handing back an unverified path: {got:?}"
        );
        std::fs::remove_file(&base).ok();
    }

    #[test]
    fn guarded_dir_reuses_real_dir() {
        let base = unique_dir("reuse");
        let existing = base.join("Videos");
        std::fs::create_dir_all(&existing).unwrap();

        let got = create_guarded_dir(&base, "Videos").expect("guarded dir");
        assert_eq!(got, existing);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn collection_subdir_dodges_symlink() {
        let base = unique_dir("collection");
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        plant_symlink(&base.join("My Show"), &target);

        let got = PathBuf::from(
            collection_subdir(base.to_str().unwrap(), "My Show").expect("collection subdir"),
        );
        assert_ne!(got, base.join("My Show"));
        assert!(got.is_dir() && !got.is_symlink());
        // Nothing was written through the link.
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn percent_decode_nul_escape_falls_back_to_literal() {
        // GLib rejects %00 (escaped NUL) as an error; we fall back to the
        // original string rather than producing a NUL byte. The literal
        // "%00" is harmless in a filename (no NUL, no traversal).
        let got = percent_decode("foo%00bar.mp4");
        assert_eq!(got, "foo%00bar.mp4");
        assert!(!got.contains('\0'));
        // Normal escapes still decode.
        assert_eq!(percent_decode("hello%20world"), "hello world");
    }

    #[test]
    fn percent_decode_invalid_utf8_escape_falls_back_to_literal() {
        // GLib decodes %FF%FE to raw bytes (invalid UTF-8) instead of
        // erroring, and gtk-rs wraps the result unchecked (debug_assert
        // only): without re-validation that launders non-UTF-8 into a Rust
        // String (soundness hole). We fall back to the literal text instead,
        // and the result is always valid UTF-8.
        let got = percent_decode("%FF%FE.bin");
        assert_eq!(got, "%FF%FE.bin");
        assert!(std::str::from_utf8(got.as_bytes()).is_ok());
    }

    #[test]
    fn path_size_tolerates_symlinks() {
        // GIO's measure_disk_usage uses AT_SYMLINK_NOFOLLOW: symlinks are
        // counted as themselves (apparent size = target path length), never
        // traversed. This matches the old std::fs walk which never descended
        // links. Pin the contract: symlinks to outside, dangling links, and
        // leaf symlinks must not fail, and outside targets are NOT included.
        let base = unique_dir("pathsize");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("file.txt"), vec![b'x'; 100]).unwrap();
        // Symlink to a 1000-byte file outside the measured tree.
        let outside = unique_dir("pathsize-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("big.bin"), vec![b'y'; 1000]).unwrap();
        let link_target = outside.join("big.bin");
        std::os::unix::fs::symlink(&link_target, base.join("link-outside")).unwrap();
        // Dangling symlink.
        std::os::unix::fs::symlink(base.join("nonexistent"), base.join("dangling")).unwrap();

        let size = path_size(&base);
        assert!(size.is_some(), "path_size must tolerate symlinks");
        let total = size.unwrap();
        // The 1000-byte outside target is NOT traversed (NOFOLLOW).
        assert!(
            total < 100 + 1000,
            "outside target must not be included, got {total}"
        );
        // The symlink itself IS counted (apparent size = target path length).
        let expected = 100
            + link_target.to_str().unwrap().len() as u64
            + base.join("nonexistent").to_str().unwrap().len() as u64;
        assert_eq!(total, expected, "symlinks counted as themselves (NOFOLLOW)");

        std::fs::remove_dir_all(&base).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn fold_ascii_part_uses_nfkd_for_unlisted_latin_accents() {
        assert_eq!(fold_ascii_part("ḑ"), "d");
        assert_eq!(fold_ascii_part("a\u{0301}"), "a");
    }

    #[test]
    fn restrict_ascii_never_returns_dot_or_dotdot() {
        // Regression: the fold kept dots, so server-supplied names like
        // "..ф" folded to ".." (parent dir escape).
        for (input, bad) in [("..ф", ".."), ("._", "."), ("a.фф", "a.")] {
            let out = restrict_filename_ascii(input);
            assert!(
                out != bad,
                "restrict_filename_ascii({input:?}) returned {out:?}, want not {bad:?}"
            );
            assert!(
                sane_filename(&out),
                "restrict_filename_ascii({input:?}) returned insane {out:?}"
            );
        }
    }

    #[test]
    fn restrict_ascii_dot_cases_fall_back_to_file() {
        assert_eq!(restrict_filename_ascii("..ф"), "file");
        assert_eq!(restrict_filename_ascii("._"), "file");
        assert_eq!(restrict_filename_ascii("a.фф"), "a");
    }

    #[test]
    fn noreplace_unsupported_classifies_errnos() {
        use std::io::Error;
        // ENOSYS, EINVAL, EOPNOTSUPP -> portable fallback
        for errno in [libc::ENOSYS, libc::EINVAL, libc::EOPNOTSUPP] {
            let e = Error::from_raw_os_error(errno);
            assert!(
                noreplace_unsupported(&e),
                "errno {errno} should be unsupported"
            );
        }
        // Others -> hard error
        for errno in [libc::EACCES, libc::ENOENT, libc::EEXIST] {
            let e = Error::from_raw_os_error(errno);
            assert!(!noreplace_unsupported(&e), "errno {errno} should be hard");
        }
    }

    #[test]
    fn link_unsupported_classifies_errnos() {
        use std::io::Error;
        for errno in [libc::EPERM, libc::EOPNOTSUPP, libc::ENOSYS] {
            let e = Error::from_raw_os_error(errno);
            assert!(link_unsupported(&e), "errno {errno} should be unsupported");
        }
        for errno in [libc::EACCES, libc::EXDEV] {
            let e = Error::from_raw_os_error(errno);
            assert!(!link_unsupported(&e), "errno {errno} should be hard");
        }
    }

    #[test]
    fn claim_and_rename_missing_source_cleans_up() {
        // Missing source: rename fails with NotFound, placeholder is removed.
        let dir = unique_dir("claim-missing");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("nonexistent");
        let new = dir.join("target");
        let result = claim_and_rename(&old, &new);
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(!new.exists(), "placeholder must be cleaned up");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn claim_and_rename_existing_target_untouched() {
        // Existing target: create_new fails with AlreadyExists, target bytes untouched.
        let dir = unique_dir("claim-exists");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("source");
        let new = dir.join("target");
        std::fs::write(&old, b"source content").unwrap();
        std::fs::write(&new, b"target content").unwrap();
        let result = claim_and_rename(&old, &new);
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&new).unwrap(), b"target content");
        assert!(old.exists(), "source must not be moved on failure");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn claim_and_rename_happy_path() {
        // Happy path: content moves, source is gone.
        let dir = unique_dir("claim-happy");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("source");
        let new = dir.join("target");
        std::fs::write(&old, b"hello").unwrap();
        claim_and_rename(&old, &new).unwrap();
        assert_eq!(std::fs::read(&new).unwrap(), b"hello");
        assert!(!old.exists());
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn same_device_rename_noreplace_moves_without_copy_fallback() {
        let dir = unique_dir("same-device-noreplace");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("source");
        let new = dir.join("target");
        std::fs::write(&old, b"complete payload").unwrap();

        rename_noreplace_same_device(&old, &new).unwrap();

        assert_eq!(std::fs::read(&new).unwrap(), b"complete payload");
        assert!(
            !old.exists(),
            "same-filesystem publication moves the source"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn publish_temporary_name_is_derived_from_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("Episode 01.mkv");
        let temporary = publish_temp_for(&destination).unwrap();
        let name = temporary.path().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".Episode 01.mkv.grab-publish-"));
        assert!(name.ends_with(PUBLISH_TEMPORARY_SUFFIX));
        assert_eq!(temporary.path().parent(), destination.parent());
        assert!(is_publish_temporary_name(
            temporary.path().file_name().unwrap()
        ));
    }

    #[test]
    fn publish_temporary_prefix_is_bounded_for_long_destination_names() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(format!("{}.mkv", "x".repeat(240)));
        let temporary = publish_temp_for(&destination).unwrap();
        let name = temporary.path().file_name().unwrap();
        assert!(name.to_string_lossy().ends_with(PUBLISH_TEMPORARY_SUFFIX));
        assert!(name.to_string_lossy().len() < 255);
    }

    #[test]
    fn single_component_filename_validator_rejects_traversal_and_controls() {
        assert!(is_single_component("segment-00001.bin"));
        assert!(is_single_component("résumé.m3u8"));
        for unsafe_name in [
            "",
            ".",
            "..",
            "../segment.bin",
            "sub/segment.bin",
            "name\npart.bin",
        ] {
            assert!(
                !is_single_component(unsafe_name),
                "accepted {unsafe_name:?}"
            );
        }
        #[cfg(unix)]
        assert!(is_single_component(r"segment\part.bin"));
    }

    #[test]
    fn publish_temporary_name_filter_rejects_unrelated_files() {
        assert!(!is_publish_temporary_name(std::ffi::OsStr::new(
            ".notes.partial"
        )));
        assert!(!is_publish_temporary_name(std::ffi::OsStr::new(
            ".notes.publish-user-file.partial"
        )));
    }

    #[test]
    fn claimed_rename_fallback_never_clobbers_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("existing");
        let temporary = publish_temp_for(&destination).unwrap();
        std::fs::write(temporary.path(), b"new payload").unwrap();
        std::fs::write(&destination, b"user data").unwrap();

        let error = publish_by_claimed_rename(temporary, &destination, || true)
            .expect_err("create_new must reject an existing destination");

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination).unwrap(), b"user data");
    }

    #[test]
    fn claimed_rename_fallback_removes_its_claim_on_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("cancelled");
        let temporary = publish_temp_for(&destination).unwrap();
        std::fs::write(temporary.path(), vec![0x5a; 1024 * 1024]).unwrap();
        let mut checks = 0;
        let result = publish_by_claimed_rename(temporary, &destination, || {
            checks += 1;
            checks < 3
        });

        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
        assert!(!destination.exists(), "cancelled claim must be removed");
    }

    #[cfg(unix)]
    #[test]
    fn claimed_rename_fallback_keeps_the_destination_claim_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("published");
        let temporary = publish_temp_for(&destination).unwrap();
        std::fs::write(temporary.path(), b"complete payload").unwrap();
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let mut checks = 0;

        publish_by_claimed_rename(temporary, &destination, || {
            checks += 1;
            if checks == 2 {
                let metadata = std::fs::metadata(&destination).unwrap();
                assert_eq!(metadata.len(), 0, "destination remains an empty claim");
                let mode = metadata.permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "empty destination claim stays private");
            }
            true
        })
        .unwrap();

        assert_eq!(
            std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"complete payload",
            "the final name is published only with complete bytes"
        );
    }

    #[test]
    fn claimed_rename_fallback_publishes_complete_bytes() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("published");
        let mut temporary = publish_temp_for(&destination).unwrap();
        temporary
            .as_file_mut()
            .write_all(b"complete payload")
            .unwrap();

        publish_by_claimed_rename(temporary, &destination, || true).unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"complete payload");
    }

    #[test]
    fn cross_device_copy_helper_uses_a_complete_no_clobber_publication() {
        let dir = unique_dir("copy-noreplace");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("source");
        let new = dir.join("target");
        let contents = vec![0x5a; 512 * 1024];
        std::fs::write(&old, &contents).unwrap();

        copy_noreplace(&old, &new).unwrap();

        assert_eq!(std::fs::read(&new).unwrap(), contents);
        assert!(!old.exists(), "source is removed only after publication");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod url_title_tests {
    use super::*;

    #[test]
    fn manifest_title_skips_generic_endpoints_and_uses_the_url_path() {
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/media/my_video.m3u8?token=secret"),
            "my video"
        );
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/media/my_video.m3u?token=secret"),
            "my video"
        );
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/channels/42/master.m3u8"),
            "42"
        );
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/master.m3u8?signature=secret"),
            "cdn example test"
        );
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/playlist.MPD"),
            "cdn example test"
        );
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/media/feature/1080p/index.m3u8"),
            "feature"
        );
    }

    #[test]
    fn manifest_title_qualifies_quality_only_basenames_with_the_parent() {
        // Sites like RedGIFs serve every video as `{id}/sd.m3u8` / `{id}/hd.m3u8`:
        // the quality label alone collides across videos, so the nearest
        // descriptive parent segment qualifies it.
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/v2/gifs/expertuntimelybaiji/sd.m3u8"),
            "expertuntimelybaiji sd"
        );
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/v2/gifs/expertuntimelybaiji/hd.m3u8"),
            "expertuntimelybaiji hd"
        );
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/media/feature/720p.m3u8"),
            "feature 720p"
        );
        // No descriptive parent: retain the host-derived context rather
        // than collapsing every quality-only URL on the CDN to "sd".
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/sd.m3u8"),
            "cdn example test sd"
        );
        // Generic endpoints still collapse to the parent alone.
        assert_eq!(
            title_from_manifest_url("https://cdn.example.test/media/feature/1080p/index.m3u8"),
            "feature"
        );
    }

    #[test]
    fn media_filename_from_url_preserves_non_video_quality_named_files() {
        assert_eq!(
            media_filename_from_url("https://cdn.example.test/reports/hd.pdf"),
            "hd.pdf"
        );
        assert_eq!(
            media_filename_from_url("https://cdn.example.test/backups/720p.zip"),
            "720p.zip"
        );
    }

    #[test]
    fn media_filename_from_url_qualifies_quality_only_basenames() {
        assert_eq!(
            media_filename_from_url("https://cdn.example.test/v2/gifs/expertuntimelybaiji/sd.mp4"),
            "expertuntimelybaiji-sd.mp4"
        );
        assert_eq!(
            media_filename_from_url("https://cdn.example.test/media/my_video.mp4"),
            "my_video.mp4"
        );
        assert_eq!(
            media_filename_from_url("https://cdn.example.test/sd.mp4"),
            "cdn.example.test-sd.mp4"
        );
    }

    #[test]
    fn media_filename_from_url_ignores_trailing_empty_segments() {
        assert_eq!(
            media_filename_from_url("https://cdn.example.test/v2/id/sd.mp4/"),
            "id-sd.mp4"
        );
        assert_eq!(
            media_filename_from_url("https://cdn.example.test/v2/id//hd.mp4"),
            "id-hd.mp4"
        );
    }

    #[test]
    fn media_filename_from_url_sanitizes_encoded_parent_separators() {
        let filename =
            media_filename_from_url("https://cdn.example.test/v2/gifs/video%2Fsubfolder/sd.mp4");

        assert_eq!(filename, "video_subfolder-sd.mp4");
        assert!(sane_filename(&filename), "unsafe filename: {filename:?}");
    }

    #[test]
    fn title_from_url_uses_collection_query_id_or_readable_path_slug() {
        assert_eq!(
            title_from_url("https://www.youtube.com/playlist?list=PLabc123"),
            "PLabc123"
        );
        assert_eq!(
            title_from_url("https://www.instagram.com/stories/highlights/18119089357372404/"),
            "18119089357372404"
        );
        assert_eq!(
            title_from_url("https://example.com/collections/summer%20trip/"),
            "summer trip"
        );
        // A crafted path segment can decode into separators or relative hops
        // (`%2F`); title_from_url passes them through on purpose:
        // collection_subdir is the filesystem sink that sanitizes them.
        // Locked in so any cleanup that moves here is a conscious change.
        assert_eq!(title_from_url("https://example.com/a%2Fb"), "a/b");
        assert_eq!(title_from_url("https://example.com/x/a%2F..%2Fb"), "a/../b");
    }
}
