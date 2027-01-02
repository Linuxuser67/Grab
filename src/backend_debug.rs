//! Backend debug output: opt-in via `GRAB_DEBUG_BACKEND=1`.
//!
//! When enabled, every yt-dlp/gallery-dl spawn logs its full argv and every
//! backend stderr chunk is echoed to the terminal live. The backends' pipes
//! are always captured for progress parsing; this only adds visibility.
//! Zero cost when disabled (a single relaxed atomic load per check).

use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Call once at startup. Enables backend debug output when the
/// `GRAB_DEBUG_BACKEND` environment variable parses as true (see
/// [`parse_flag`]): unset, empty, `0`, and `false` all keep it off.
pub fn init() {
    if parse_flag(std::env::var_os("GRAB_DEBUG_BACKEND").as_deref()) {
        ENABLED.store(true, Ordering::Relaxed);
        tracing::info!(
            target: "grab::backend",
            "GRAB_DEBUG_BACKEND=1: backend argv and stderr will be echoed"
        );
    }
}

/// `GRAB_DEBUG_BACKEND` truthiness: true unless unset, empty, `0`, or
/// `false`. Pure for tests.
fn parse_flag(v: Option<&std::ffi::OsStr>) -> bool {
    match v {
        None => false,
        Some(v) => !v.is_empty() && !matches!(v.to_str(), Some("0") | Some("false")),
    }
}

/// Whether backend debug output is enabled.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Log a backend spawn with its full argv, exactly as the child will see it
/// (`as_std()` includes builder-added args). Cheap no-op when disabled — no
/// caller-side `enabled()` gate needed.
pub fn log_command(cmd: &tokio::process::Command) {
    if !enabled() {
        return;
    }
    let std_cmd = cmd.as_std();
    let program = std_cmd.get_program().to_string_lossy().into_owned();
    let raw_args: Vec<String> = std_cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args = redact_command_args(&raw_args);
    tracing::info!(
        target: "grab::backend",
        program = %redact_query_tokens(&program),
        args = %args.join(" "),
        "backend spawn"
    );
}

/// Redacted argv for a failed spawn diagnostic. Unlike [`log_command`] this
/// is not gated on the debug switch, so a failure can name the exact command
/// that was rejected without leaking secrets.
pub fn redacted_args(cmd: &tokio::process::Command) -> String {
    let std_cmd = cmd.as_std();
    let raw_args: Vec<String> = std_cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    redact_command_args(&raw_args).join(" ")
}

/// Header names whose values can contain bearer credentials or session secrets.
const SENSITIVE_HEADER_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "api-key",
    "x-auth-token",
    "x-access-token",
    "x-refresh-token",
    "x-session-token",
    "x-csrf-token",
];

/// Redact one credential-bearing HTTP header argument or log line.
fn redact_sensitive_header_line(text: &str) -> Option<String> {
    let (name, _) = text.split_once(':')?;
    let normalized = name.trim().to_ascii_lowercase();
    if !SENSITIVE_HEADER_NAMES.contains(&normalized.as_str()) {
        return None;
    }
    Some(format!("{}: (redacted)", name.trim()))
}

/// Redact URL tokens and credential-bearing HTTP headers in line-oriented output.
fn redact_backend_text(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, ending) = line
            .strip_suffix('\n')
            .map_or((line, ""), |body| (body, "\n"));
        let body = body.strip_suffix('\r').map_or(body, |body| body);
        let value = redact_sensitive_header_line(body).unwrap_or_else(|| redact_query_tokens(body));
        redacted.push_str(&value);
        if line.ends_with("\r\n") {
            redacted.push_str("\r\n");
        } else {
            redacted.push_str(ending);
        }
    }
    redacted
}

/// Redact secret-bearing argv values: extractor-arg values and the value
/// following a password flag (`--password` for yt-dlp, `-p` for gallery-dl).
fn redact_command_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next_extractor_args = false;
    let mut redact_next_password = false;
    let mut redact_next_header = false;
    for text in args {
        if redact_next_password {
            out.push("(redacted)".to_string());
            redact_next_password = false;
        } else if redact_next_extractor_args {
            out.push(redact_extractor_args(text));
            redact_next_extractor_args = false;
        } else if redact_next_header {
            out.push(
                redact_sensitive_header_line(text).unwrap_or_else(|| redact_query_tokens(text)),
            );
            redact_next_header = false;
        } else if text == "--extractor-args" {
            out.push(text.clone());
            redact_next_extractor_args = true;
        } else if let Some(value) = text.strip_prefix("--extractor-args=") {
            out.push(format!("--extractor-args={}", redact_extractor_args(value)));
        } else if text == "--password" || text == "-p" {
            out.push(text.clone());
            redact_next_password = true;
        } else if text.starts_with("--password=") {
            out.push("--password=(redacted)".to_string());
        } else if text == "--add-header" || text == "--header" {
            out.push(text.clone());
            redact_next_header = true;
        } else if let Some(value) = text
            .strip_prefix("--add-header=")
            .or_else(|| text.strip_prefix("--header="))
        {
            let redacted =
                redact_sensitive_header_line(value).unwrap_or_else(|| redact_query_tokens(value));
            let flag = text.split_once('=').map(|(flag, _)| flag).unwrap_or(text);
            out.push(format!("{flag}={redacted}"));
        } else {
            out.push(
                redact_sensitive_header_line(text).unwrap_or_else(|| redact_query_tokens(text)),
            );
        }
    }
    out
}

/// Hide all extractor-argument values in diagnostics. User settings may contain
/// PO tokens or credentials that are not URL query parameters.
fn redact_extractor_args(text: &str) -> String {
    let Some((extractor, args)) = text.split_once(':') else {
        return "(redacted)".to_string();
    };
    let args = args
        .split(';')
        .map(|entry| match entry.split_once('=') {
            Some((key, _)) => format!("{key}=(redacted)"),
            None => entry.to_string(),
        })
        .collect::<Vec<_>>()
        .join(";");
    format!("{extractor}:{args}")
}

/// Redact query strings and fragments from URL-shaped argument tokens before
/// writing diagnostics. Signed media URLs often act as bearer credentials.
pub(crate) fn redact_query_tokens(text: &str) -> String {
    let is_special =
        |b: u8| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'(' | b')' | b'[' | b']');
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] < 0x80 && is_special(bytes[i]) {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && !(bytes[i] < 0x80 && is_special(bytes[i])) {
            i += 1;
        }
        let token = &text[start..i];
        match token.find("://") {
            Some(scheme_end) => {
                // URL-shaped token: strip userinfo, redact token-like path
                // segments, and cut the query/fragment as before.
                let after_scheme = &token[scheme_end + 3..];
                // The authority ends at the first path/query/fragment
                // delimiter; a path-less URL's `?query`/`#fragment` must not
                // survive inside the logged host.
                let authority_end = after_scheme
                    .find(['/', '?', '#'])
                    .unwrap_or(after_scheme.len());
                let (authority, path) = after_scheme.split_at(authority_end);
                let host = match authority.rfind('@') {
                    Some(at) => &authority[at + 1..],
                    None => authority,
                };
                let path_cut = path.find(['?', '#']).unwrap_or(path.len());
                out.push_str(&token[..scheme_end + 3]);
                out.push_str(host);
                out.push_str(&redact_token_path_segments(&path[..path_cut]));
                if path_cut < path.len() {
                    out.push_str("(...)");
                }
            }
            None => out.push_str(token),
        }
    }
    out
}

/// Replace token-like path segments (long, alphanumeric/-/_, mixing
/// letters and digits) with "(...)". Ordinary file names pass through.
fn redact_token_path_segments(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            let plain_token_like = segment.len() >= 20
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                && segment.bytes().any(|b| b.is_ascii_digit())
                && segment.bytes().any(|b| b.is_ascii_alphabetic());
            // JWT-shaped: dotted base64url parts are one bearer token
            // even though the '.' separators fail the plain charset.
            let jwt_like = segment.matches('.').count() >= 2
                && segment.split('.').all(|part| {
                    part.len() >= 8
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                });
            // Percent-encoded long token: escapes are part of the token.
            let encoded_like = segment.contains('%')
                && segment.len() >= 20
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'%'));
            let token_like = plain_token_like || jwt_like || encoded_like;
            if token_like {
                "(...)".to_string()
            } else {
                segment.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Echo one already-split backend stderr line to the terminal. Cheap no-op
/// when disabled. Call from line-based drain loops; the line is still
/// captured for parsing and the failure tail.
pub fn echo_line(line: &str) {
    if enabled() {
        tracing::info!(
            target: "grab::backend",
            stderr = %redact_backend_text(line),
            "gallery-dl stderr"
        );
    }
}

/// Log complete backend stderr text after per-line credential and URL redaction.
pub fn echo_stderr_lines(bytes: &[u8]) {
    if enabled() {
        let text = String::from_utf8_lossy(bytes);
        tracing::info!(
            target: "grab::backend",
            stderr = %redact_backend_text(&text),
            "backend stderr"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn extractor_argument_redaction_hides_token_values() {
        assert_eq!(
            redact_extractor_args("youtube:player_client=android;po_token=secret"),
            "youtube:player_client=(redacted);po_token=(redacted)"
        );
        assert_eq!(redact_extractor_args("no-colon-secret"), "(redacted)");
    }

    #[test]
    fn password_arg_values_are_redacted() {
        let args: Vec<String> = [
            "--username",
            "alice",
            "--password",
            "s3cret",
            "--",
            "https://x.example/v",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            redact_command_args(&args),
            vec![
                "--username",
                "alice",
                "--password",
                "(redacted)",
                "--",
                "https://x.example/v"
            ]
        );
        let gallery: Vec<String> = ["-u", "alice", "-p", "s3cret"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            redact_command_args(&gallery),
            vec!["-u", "alice", "-p", "(redacted)"]
        );
        assert_eq!(
            redact_command_args(&["--password=s3cret".to_string()]),
            vec!["--password=(redacted)"]
        );
    }

    #[test]
    fn credential_header_values_are_redacted_from_command_args() {
        let args: Vec<String> = [
            "--add-header",
            "Authorization: Bearer access-token",
            "--add-header",
            "Cookie: session=private-value",
            "--header",
            "Proxy-Authorization: Basic credentials",
        ]
        .iter()
        .map(|value| value.to_string())
        .collect();

        assert_eq!(
            redact_command_args(&args),
            vec![
                "--add-header",
                "Authorization: (redacted)",
                "--add-header",
                "Cookie: (redacted)",
                "--header",
                "Proxy-Authorization: (redacted)",
            ]
        );
        assert_eq!(
            redact_backend_text(
                "Authorization: Bearer stderr-token\r\nCookie: session=stderr-value\ncontent-type: video/mp4\n"
            ),
            "Authorization: (redacted)\r\nCookie: (redacted)\ncontent-type: video/mp4\n"
        );
    }

    #[test]
    fn command_url_redaction_hides_signed_query_and_fragment() {
        assert_eq!(
            redact_query_tokens("https://media.example/file?token=secret#segment"),
            "https://media.example/file(...)"
        );
        assert_eq!(
            redact_query_tokens("warning ('https://media.example/file?sig=secret')"),
            "warning ('https://media.example/file(...)')"
        );
        assert_eq!(
            redact_query_tokens("https://media.example/file plain"),
            "https://media.example/file plain"
        );
    }

    #[test]
    fn command_url_redaction_covers_pathless_urls() {
        // No '/' before the query/fragment: the authority split must still
        // cut at '?'/'#' or the credential stays in the logged "host".
        assert_eq!(
            redact_query_tokens("https://cdn.example?token=secret"),
            "https://cdn.example(...)"
        );
        assert_eq!(
            redact_query_tokens("https://cdn.example?next=a/b&sig=x"),
            "https://cdn.example(...)"
        );
        assert_eq!(
            redact_query_tokens("https://cdn.example#access_token=abc"),
            "https://cdn.example(...)"
        );
        assert_eq!(
            redact_query_tokens("https://user:pass@cdn.example?token=secret"),
            "https://cdn.example(...)"
        );
    }

    #[test]
    fn command_url_redaction_strips_userinfo_and_token_path_segments() {
        assert_eq!(
            redact_query_tokens("https://user:pass@media.example/file?token=secret"),
            "https://media.example/file(...)"
        );
        assert_eq!(
            redact_query_tokens("https://media.example/a1b2c3d4e5f6a7b8c9d0e1f2/file.m3u8?sig=x"),
            "https://media.example/(...)/file.m3u8(...)"
        );
        assert_eq!(
            redact_query_tokens("https://media.example/master.m3u8 plain-token"),
            "https://media.example/master.m3u8 plain-token"
        );
    }

    #[test]
    fn command_url_redaction_covers_dotted_and_encoded_path_tokens() {
        // JWT-shaped path segment: dotted base64url parts are one bearer
        // token even though the '.' separators fail the plain charset.
        assert_eq!(
            redact_query_tokens(
                "https://cdn.example/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJVadQssw5c/video.m3u8"
            ),
            "https://cdn.example/(...)/video.m3u8"
        );
        // Percent-encoded long token segment.
        assert_eq!(
            redact_query_tokens(
                "https://cdn.example/%65%76%69%6C%2F%74%6F%6B%65%6E%2D%31%32%33%34%35%36%37%38%39%30/file"
            ),
            "https://cdn.example/(...)/file"
        );
    }

    #[test]
    fn parse_flag_table() {
        // Unset, empty, "0", and "false" keep backend debug off.
        assert!(!parse_flag(None));
        assert!(!parse_flag(Some(OsStr::new(""))));
        assert!(!parse_flag(Some(OsStr::new("0"))));
        assert!(!parse_flag(Some(OsStr::new("false"))));
        // Anything else — including junk — turns it on.
        assert!(parse_flag(Some(OsStr::new("1"))));
        assert!(parse_flag(Some(OsStr::new("true"))));
        assert!(parse_flag(Some(OsStr::new("yes"))));
    }
}
