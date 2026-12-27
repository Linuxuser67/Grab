//! Per-download login credentials and auth-failure surfacing.
//!
//! Credentials are session-memory only: they ride on the job/item in RAM and
//! are never written to the queue file (the gallery job serializes with this
//! field skipped). The password wrapper redacts `Debug` so a stray
//! `{:?}` of a job cannot leak it into logs.

use gettextrs::gettext;
use zeroize::Zeroize as _;

const MAX_USERNAME_LEN: usize = 128;
const MAX_PASSWORD_LEN: usize = 512;

/// A login password. `Debug` is redacted unconditionally and the bytes are
/// wiped when the last owner is dropped.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginPassword(String);

impl Drop for LoginPassword {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

fn valid_password(password: &str) -> bool {
    // No control characters (config-file/log safety); tab stays allowed —
    // quoted config values carry it literally.
    password.len() <= MAX_PASSWORD_LEN && !password.chars().any(|c| c.is_control() && c != '\t')
}

impl LoginPassword {
    pub fn new(value: String) -> Option<Self> {
        valid_password(&value).then_some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for LoginPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginPassword(***)")
    }
}

/// One username/password pair for a single download attempt.
#[derive(Clone, Debug)]
pub struct LoginCredentials {
    username: String,
    password: LoginPassword,
}

/// Why a username/password pair was rejected, so callers can say which
/// rule failed instead of silently dropping the credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginCredentialError {
    EmptyUsername,
    UsernameTooLong,
    UsernameChars,
    PasswordTooLong,
    PasswordControls,
}

impl LoginCredentials {
    /// Validating constructor with the rejection reason.
    pub fn try_new(username: String, password: String) -> Result<Self, LoginCredentialError> {
        let username = username.trim().to_string();
        if username.is_empty() {
            return Err(LoginCredentialError::EmptyUsername);
        }
        if username.len() > MAX_USERNAME_LEN {
            return Err(LoginCredentialError::UsernameTooLong);
        }
        if !valid_username(&username) {
            return Err(LoginCredentialError::UsernameChars);
        }
        if password.len() > MAX_PASSWORD_LEN {
            return Err(LoginCredentialError::PasswordTooLong);
        }
        if !valid_password(&password) {
            return Err(LoginCredentialError::PasswordControls);
        }
        // Already validated above; construct directly (no second check
        // with a mislabeled fallback error).
        Ok(Self {
            username,
            password: LoginPassword(password),
        })
    }

    /// Validate and build. The username is trimmed; the password is taken
    /// verbatim (it may be empty for username-only logins). Values that
    /// would break the config-file formats (embedded newlines) or blow
    /// the length caps are rejected.
    pub fn new(username: String, password: String) -> Option<Self> {
        Self::try_new(username, password).ok()
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        self.password.as_str()
    }
}

fn valid_username(username: &str) -> bool {
    !username.is_empty()
        && username.len() <= MAX_USERNAME_LEN
        && !username
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

/// Backend output that means "this download needs sign-in", lowercased.
/// Deliberately phrase-based: a bare 403 is usually hotlink protection, not
/// a solvable login prompt, so it stays out.
const AUTH_NEEDLES: &[&str] = &[
    "sign in to confirm",
    "sign-in required",
    "login required",
    "please sign in",
    "please log in",
    "sign in to continue",
    "log in to continue",
    "you need to log in",
    "authentication required",
    "requires authentication",
    "authenticationerror",
    "http error 401",
    "401 unauthorized",
];

/// How a site wants downloads authenticated. The username/password
/// form is only warranted for `UsernamePassword`; Cookies/OAuth/API-key
/// sites must not be prompted for a password they cannot use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigninKind {
    UsernamePassword,
    Cookies,
    OAuth,
    ApiKey,
}

/// The method explicitly named in backend output, if any. Checked on
/// the lowercased message. Classification is deliberately log-driven
/// only (no host table to keep in sync): yt-dlp's login hints name the
/// method (`--cookies…` only, `--username…` only, or both for "any"),
/// gallery-dl's cookies/OAuth extractors name theirs, and anything
/// generic falls back to the login needles below.
fn explicit_auth_kind(lower: &str) -> Option<SigninKind> {
    // Strip URL tokens first: method words inside a URL or query
    // string (`/oauth/callback`, `?apikey=…`) are not method mentions.
    let stripped: String = lower
        .split_whitespace()
        .filter(|token| !token.contains("://"))
        .collect::<Vec<_>>()
        .join(" ");
    let lower = stripped.as_str();
    if lower.contains("oauth:")
        || lower.contains("oauth ")
        || lower.contains("refresh-token")
        || lower.contains("access-token")
    {
        Some(SigninKind::OAuth)
    } else if lower.contains("--username") {
        // yt-dlp's password/"any" hints name --username explicitly;
        // the "any" hint also names cookies, so treat an offered
        // --username as UsernamePassword before the cookies rule.
        Some(SigninKind::UsernamePassword)
    } else if lower.contains("cookies") {
        Some(SigninKind::Cookies)
    } else if lower.contains("api key") || lower.contains("api-key") {
        Some(SigninKind::ApiKey)
    } else {
        None
    }
}

/// Classify an auth failure by the method the backend output names.
/// Explicit method mentions (cookies/OAuth/API key) win over the
/// generic login needles: e.g. YouTube's bot-check says "sign in to
/// confirm" *and* "use --cookies-from-browser" — that is a cookies
/// site, not a username/password one.
pub fn auth_failure_kind(message: &str) -> Option<SigninKind> {
    let lower = message.to_ascii_lowercase();
    if let Some(kind) = explicit_auth_kind(&lower) {
        return Some(kind);
    }
    AUTH_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
        .then_some(SigninKind::UsernamePassword)
}

/// Combined classification for a failure: backend wording first,
/// then the generic login needles.
pub fn signin_kind_for(message: &str) -> Option<SigninKind> {
    auth_failure_kind(message)
}

/// gallery-dl config sentence for OAuth/API-key hints: the Flatpak
/// sandbox path is wrong advice for native installs, so name the path
/// that applies to how Grab is running.
fn gallery_dl_config_sentence_for(flatpak: bool) -> String {
    if flatpak {
        gettext(
            "Under Flatpak its config is ~/.var/app/io.github.linuxuser67.Grab/config/gallery-dl/config.json.",
        )
    } else {
        gettext("Its config file is ~/.config/gallery-dl/config.json.")
    }
}

fn gallery_dl_config_sentence() -> String {
    gallery_dl_config_sentence_for(crate::video_tools::in_flatpak())
}

fn signin_hint(kind: SigninKind) -> String {
    match kind {
        SigninKind::UsernamePassword => gettext(
            "This download needs sign-in. Enter the username and password in the new-download form, or set browser cookies in Preferences.",
        ),
        SigninKind::Cookies => gettext(
            "This download needs sign-in. Log in to the site in your browser, then set browser cookies in Preferences and retry.",
        ),
        SigninKind::OAuth => format!(
            "{} {}",
            gettext(
                "This download needs OAuth sign-in. Connect the site using gallery-dl's OAuth flow and retry."
            ),
            gallery_dl_config_sentence()
        ),
        SigninKind::ApiKey => format!(
            "{} {}",
            gettext(
                "This download needs an API key. Add the site's API key to its gallery-dl configuration and retry."
            ),
            gallery_dl_config_sentence()
        ),
    }
}

/// Guidance appended to a failure whose backend output says the download
/// needs sign-in. `None` when the message shows no auth demand.
pub fn auth_failure_hint(message: &str) -> Option<String> {
    signin_kind_for(message).map(signin_hint)
}

/// Append the auth guidance to `message` when it matches, once. Any
/// already-appended guidance counts for dedupe: the username/password
/// hint itself mentions cookies, so reclassifying the combined text
/// would otherwise append a second, different hint.
pub fn with_auth_hint(message: String) -> String {
    if [
        SigninKind::UsernamePassword,
        SigninKind::Cookies,
        SigninKind::OAuth,
        SigninKind::ApiKey,
    ]
    .iter()
    .any(|kind| message.contains(&signin_hint(*kind)))
    {
        return message;
    }
    let Some(hint) = auth_failure_hint(&message) else {
        return message;
    };
    if message.contains(&hint) {
        return message;
    }
    format!("{}\n\n{hint}", message.trim_end())
}

/// A staged credential config file for one spawn (`0600`, deleted on
/// drop). Credentials travel by file, never by argv: `/proc/<pid>/cmdline`
/// is readable by other local processes for the child's whole lifetime.
pub struct StagedLoginConfig(std::path::PathBuf);

impl StagedLoginConfig {
    /// yt-dlp config (`--config-locations`): `--username`/`--password`
    /// lines, shell-quoted. `Err` when staging fails — callers must not
    /// silently downgrade a login attempt to anonymous.
    pub fn for_ytdlp(login: &LoginCredentials) -> Result<Self, String> {
        Self::write_staged("conf", &ytdlp_config_content(login))
    }

    /// gallery-dl JSON config (`-c`): `extractor.username/password`.
    pub fn for_gallery(login: &LoginCredentials) -> Result<Self, String> {
        Self::write_staged("json", &gallery_config_content(login))
    }

    fn write_staged(ext: &str, content: &str) -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // Plaintext credentials must never land on the disk fallback
        // (~/.cache via cookie_staging_dir): tmpfs runtime dir or fail.
        // Derive the check from the resolved dir: cookie_staging_dir
        // reads the var as UTF-8, so a non-UTF-8 value would otherwise
        // pass this guard and still resolve to the disk fallback.
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .ok_or_else(|| {
                gettext("Sign-in needs a private runtime directory (XDG_RUNTIME_DIR is not set)")
            })?;
        let dir = crate::download_net::cookie_staging_dir()
            .filter(|d| d.starts_with(&runtime))
            .ok_or_else(|| {
                gettext(
                    "Sign-in needs a private runtime directory (staging directory is unavailable)",
                )
            })?;
        loop {
            let candidate = dir.join(format!(
                "grab-login-{}-{}.{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
                ext
            ));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            match options.open(&candidate) {
                Ok(mut file) => {
                    use std::io::Write as _;
                    if let Err(e) = file.write_all(content.as_bytes()) {
                        drop(file);
                        let _ = std::fs::remove_file(&candidate);
                        return Err(format!("could not write login config: {e}"));
                    }
                    return Ok(Self(candidate));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("could not stage login config: {error}")),
            }
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

/// Overwrite a staged credential file with zeros before it is unlinked, so the
/// plaintext does not linger in the filesystem's free pages. Best effort: the
/// caller still removes the path when this fails.
fn wipe_file(path: &std::path::Path) {
    use std::io::{Seek as _, Write as _};
    let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
        return;
    };
    let zeros = [0_u8; 4096];
    let _ = file.seek(std::io::SeekFrom::Start(0));
    let mut remaining = len;
    while remaining > 0 {
        let chunk = usize::try_from(remaining.min(zeros.len() as u64)).unwrap_or(zeros.len());
        if file.write_all(&zeros[..chunk]).is_err() {
            return;
        }
        remaining -= chunk as u64;
    }
    let _ = file.sync_all();
}

impl Drop for StagedLoginConfig {
    fn drop(&mut self) {
        // Synchronous: staging is guaranteed tmpfs (the XDG_RUNTIME_DIR
        // gate at write time), so unlink cannot stall on a slow disk —
        // and a detached spawn_blocking could be skipped entirely when
        // drop races process exit, leaving plaintext credentials behind.
        let path = std::mem::take(&mut self.0);
        wipe_file(&path);
        let _ = std::fs::remove_file(path);
    }
}

/// Shell-quote one config value (POSIX shlex): bare when plainly safe,
/// single-quoted otherwise, embedded quotes escaped as `'"'"'`.
fn config_quote(value: &str) -> String {
    let bare = !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                )
        });
    if bare {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

/// yt-dlp config file content for `login` (both lines always present —
/// an explicit empty password keeps yt-dlp from prompting via getpass).
pub fn ytdlp_config_content(login: &LoginCredentials) -> String {
    format!(
        "--username {}\n--password {}\n",
        config_quote(login.username()),
        config_quote(login.password())
    )
}

/// gallery-dl JSON config content for `login`. The password key is
/// omitted when empty (gallery-dl prompts on empty-or-undefined alike;
/// with no TTY in the sandbox that fails fast instead of hanging).
pub fn gallery_config_content(login: &LoginCredentials) -> String {
    let mut extractor = serde_json::Map::new();
    extractor.insert(
        "username".to_string(),
        serde_json::Value::String(login.username().to_string()),
    );
    if !login.password().is_empty() {
        extractor.insert(
            "password".to_string(),
            serde_json::Value::String(login.password().to_string()),
        );
    }
    // Root `input: false`: gallery-dl checks the root key first, so a
    // username-only login aborts instead of prompting — getpass could
    // otherwise reach /dev/tty even with null stdin (terminal launch).
    serde_json::json!({ "input": false, "extractor": extractor }).to_string()
}

/// `--config-locations <path>` argv for yt-dlp. Empty when `None`.
pub fn ytdlp_config_args(path: Option<&std::path::Path>) -> Vec<String> {
    match path {
        Some(path) => vec![
            "--config-locations".to_string(),
            path.to_string_lossy().into_owned(),
        ],
        None => Vec::new(),
    }
}

/// `-c <path>` argv for gallery-dl. Empty when `None`.
pub fn gallery_config_args(path: Option<&std::path::Path>) -> Vec<String> {
    match path {
        Some(path) => vec!["-c".to_string(), path.to_string_lossy().into_owned()],
        None => Vec::new(),
    }
}

/// Shortest secret variant safe to replace as an arbitrary substring.
/// Shorter variants are redacted only when they have non-alphanumeric boundaries.
const MIN_SCRUB_LEN: usize = 8;

/// Replace any occurrence of the known password in surfaced backend text,
/// including its common uppercase percent-encoded form (the shape a
/// credentialed URL in backend stderr would take).
pub fn scrub_secret(text: &str, secret: Option<&str>) -> String {
    let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
        return text.to_string();
    };
    // Variant set, longest first: backends echo credentials back in
    // several encodings (URL quoting styles, the shell-quoted config
    // form, JSON unicode escapes, base64 Basic-auth). Longest-first
    // keeps a shorter variant from corrupting a longer match.
    let encoded = base64_encode(secret.as_bytes());
    let mut variants = vec![
        secret.to_string(),
        percent_encode(secret),
        percent_encode_lower(secret),
        form_encode(secret),
        slash_safe_encode(secret),
        config_quote(secret),
        json_escape(secret),
        base64_urlsafe(secret.as_bytes()),
        encoded.trim_end_matches('=').to_string(),
        base64_urlsafe(secret.as_bytes())
            .trim_end_matches('=')
            .to_string(),
        encoded,
    ];
    variants.sort_by_key(|variant| std::cmp::Reverse(variant.len()));
    variants.dedup();
    variants.iter().fold(text.to_string(), |text, variant| {
        // Encoded variants (base64, percent/JSON forms) are distinctive enough
        // to replace anywhere; only the bare secret is short enough to need
        // word boundaries.
        if variant.len() >= MIN_SCRUB_LEN || variant.as_str() != secret {
            text.replace(variant.as_str(), "(redacted)")
        } else {
            replace_delimited(&text, variant)
        }
    })
}

fn replace_delimited(text: &str, secret: &str) -> String {
    let is_word = |character: char| character.is_alphanumeric();
    let mut output = String::with_capacity(text.len());
    let mut last_end = 0;
    if secret.is_empty() {
        return text.to_string();
    }
    let mut search_from = 0;
    while let Some(offset) = text[search_from..].find(secret) {
        let start = search_from + offset;
        let end = start + secret.len();
        let has_word_before = text[..start].chars().next_back().is_some_and(is_word);
        let has_word_after = text[end..].chars().next().is_some_and(is_word);
        if !has_word_before && !has_word_after && start >= last_end {
            output.push_str(&text[last_end..start]);
            output.push_str("(redacted)");
            last_end = end;
            search_from = end;
            continue;
        }
        // Advance one character so overlapping occurrences are also tested.
        search_from = start
            + text[start..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
    }
    output.push_str(&text[last_end..]);
    output
}

/// Like [`scrub_secret`], but for a full credential pair: also scrubs
/// the combined Basic-auth encodings of `username:password`.
pub fn scrub_credentials(text: &str, credentials: Option<&LoginCredentials>) -> String {
    let Some(login) = credentials else {
        return text.to_string();
    };
    // The standard Basic value is base64(username:password) — scrubbing
    // the password alone can never match it. Combined variants go
    // first: when `username:` is a multiple of 3 bytes, the password's
    // own base64 is a suffix of the combined encoding, and scrubbing
    // it first would corrupt the combined match.
    let combined = format!("{}:{}", login.username(), login.password());
    let encoded = base64_encode(combined.as_bytes());
    let mut variants = vec![
        base64_urlsafe(combined.as_bytes()),
        encoded.trim_end_matches('=').to_string(),
        base64_urlsafe(combined.as_bytes())
            .trim_end_matches('=')
            .to_string(),
        encoded,
    ];
    variants.sort_by_key(|variant| std::cmp::Reverse(variant.len()));
    variants.dedup();
    let combined_scrubbed = variants.iter().fold(text.to_string(), |text, variant| {
        text.replace(variant.as_str(), "(redacted)")
    });
    scrub_secret(&combined_scrubbed, Some(login.password()))
}

fn base64_urlsafe(bytes: &[u8]) -> String {
    base64_encode(bytes).replace('+', "-").replace('/', "_")
}

fn percent_encode_lower(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02x}"));
        }
    }
    out
}

/// Python `quote_plus` shape: space as `+`, everything else percent-encoded.
fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else if byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `quote` shape with `/` left literal.
fn slash_safe_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// JSON string escaping as `ensure_ascii` dumps produce (`\uXXXX` for
/// non-ASCII, short escapes for the usual controls).
fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if character.is_ascii() && !character.is_control() => out.push(character),
            character => {
                let mut units = [0u16; 2];
                for unit in character.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// First 16 bytes (128 bits) of the SHA-256 digest of the concatenated parts,
/// in order, hex-encoded. No intermediate credential buffer is allocated.
fn sha256_hex_prefix_parts(parts: &[&[u8]]) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// First 16 bytes (128 bits) of the SHA-256 digest of `bytes`, hex-encoded.
/// Shared by the cookie-export and login cache identities so the two
/// digests can never drift apart in length or encoding.
pub(crate) fn sha256_hex_prefix(bytes: &[u8]) -> String {
    sha256_hex_prefix_parts(&[bytes])
}

/// Suffix distinguishing a login probe's info-JSON cache key from the
/// anonymous one. Username only — never the password.
pub fn probe_identity_suffix(login: Option<&LoginCredentials>) -> String {
    match login {
        Some(login) => {
            // Bind the full credential, not just the username: a rotated
            // or revoked password must miss entries extracted under the
            // old one. Hash only — plaintext passwords never enter keys.
            let separator = [0];
            format!(
                "#login:{}:{}",
                login.username(),
                sha256_hex_prefix_parts(&[
                    login.username().as_bytes(),
                    &separator,
                    login.password().as_bytes(),
                ])
            )
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_probe_digest_parts_match_the_concatenated_credential_digest() {
        let username = b"alice@example.com";
        let separator = [0];
        let password = b"password-one";
        let combined = [username.as_slice(), &separator, password.as_slice()].concat();
        assert_eq!(
            sha256_hex_prefix_parts(&[username, &separator, password]),
            sha256_hex_prefix(&combined),
            "incremental parts must hash to the existing username-NUL-password identity"
        );
    }

    #[test]
    fn sha256_hex_prefix_is_the_first_16_digest_bytes_in_hex() {
        use sha2::Digest as _;
        for input in [&b"stable test cookie export"[..], b""] {
            let digest = sha2::Sha256::digest(input);
            let expected: String = digest[..16]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(sha256_hex_prefix(input), expected);
        }
    }

    #[test]
    fn login_probe_identity_uses_a_128_bit_digest_suffix() {
        let login = LoginCredentials::new("alice@example.com".into(), "password-one".into())
            .expect("valid credentials");
        let suffix = probe_identity_suffix(Some(&login));
        let digest = suffix.rsplit(':').next().expect("digest suffix");
        assert_eq!(
            digest.len(),
            32,
            "cache identity should retain 128 digest bits"
        );
    }

    #[test]
    fn hint_matches_youtube_bot_check() {
        let hint = auth_failure_hint(
            "ERROR: [youtube] abc: Sign in to confirm you're not a bot. \
             Use --cookies-from-browser or --cookies",
        )
        .expect("bot-check message should surface an auth hint");
        assert!(hint.contains("sign-in"), "{hint}");
    }

    #[test]
    fn auth_kind_follows_the_method_the_backend_names() {
        use SigninKind::*;
        // YouTube bot-check names cookies as the remedy: cookies site,
        // even though it also says "sign in to confirm".
        assert_eq!(
            auth_failure_kind(
                "Sign in to confirm you're not a bot. Use --cookies-from-browser or --cookies"
            ),
            Some(Cookies)
        );
        // gallery-dl Instagram rejects username/password outright.
        assert_eq!(
            auth_failure_kind(
                "Login with username & password is no longer supported. Use browser cookies instead."
            ),
            Some(Cookies)
        );
        assert_eq!(
            auth_failure_kind("gallery-dl oauth:pixiv is required (missing refresh-token)"),
            Some(OAuth)
        );
        assert_eq!(
            auth_failure_kind("This site requires an API key"),
            Some(ApiKey)
        );
        // Generic login demand with no method named: username/password.
        assert_eq!(
            auth_failure_kind("[instagram:story] You need to log in to access this content"),
            Some(UsernamePassword)
        );
        assert_eq!(auth_failure_kind("ERROR: Video unavailable"), None);
    }

    #[test]
    fn combined_kind_any_hint_still_offers_username_password() {
        use SigninKind::*;
        // yt-dlp's "any" login hint offers cookies *and* --username:
        // the site accepts a password, so it must not classify as
        // Cookies-only.
        let any_hint = "This video is only available for registered users. \
            Use --cookies, --cookies-from-browser, --username and --password, \
            --netrc-cmd, or --netrc (example) to provide account credentials";
        assert_eq!(signin_kind_for(any_hint), Some(UsernamePassword));
        // Cookies-only hint (no --username offered): Cookies.
        assert_eq!(
            signin_kind_for("Use --cookies-from-browser or --cookies for the authentication"),
            Some(Cookies)
        );
    }

    #[test]
    fn auth_kind_ignores_method_words_inside_urls() {
        use SigninKind::*;
        // "oauth"/"apikey" inside a URL or query string is not a
        // method mention: generic login wording stays userpass.
        assert_eq!(
            auth_failure_kind("ERROR: https://example.com/oauth/callback You need to log in"),
            Some(UsernamePassword)
        );
        assert_eq!(
            auth_failure_kind("login required ?apikey=SECRET123"),
            Some(UsernamePassword)
        );
        // Token forms still classify.
        assert_eq!(
            auth_failure_kind("gallery-dl oauth:pixiv is required"),
            Some(OAuth)
        );
        assert_eq!(
            auth_failure_kind("This site requires an API key"),
            Some(ApiKey)
        );
    }

    #[test]
    fn gallery_dl_config_hint_names_the_running_installs_path() {
        let native = gallery_dl_config_sentence_for(false);
        assert!(
            native.contains(".config/gallery-dl/config.json"),
            "{native}"
        );
        assert!(!native.contains(".var/app"), "{native}");
        let flatpak = gallery_dl_config_sentence_for(true);
        assert!(
            flatpak.contains(".var/app/io.github.linuxuser67.Grab/config/gallery-dl/config.json"),
            "{flatpak}"
        );
    }

    #[test]
    fn oauth_and_api_key_hints_name_the_running_installs_config_path() {
        let expected = if crate::video_tools::in_flatpak() {
            ".var/app/io.github.linuxuser67.Grab/config/gallery-dl/config.json"
        } else {
            ".config/gallery-dl/config.json"
        };
        let oauth = auth_failure_hint("gallery-dl oauth:pixiv is required").expect("oauth hint");
        assert!(oauth.contains(expected), "{oauth}");
        let apikey = auth_failure_hint("This site requires an API key").expect("api key hint");
        assert!(apikey.contains(expected), "{apikey}");
    }

    #[test]
    fn hint_matches_age_gate() {
        assert!(auth_failure_hint("Sign in to confirm your age").is_some());
    }

    #[test]
    fn hint_matches_instagram_login_wall() {
        let msg = "[instagram:story] You need to log in to access this content";
        assert!(auth_failure_hint(msg).is_some(), "{msg}");
    }

    #[test]
    fn hint_matches_gallery_authentication_error() {
        let msg = "gallery-dl: AuthenticationError: login required";
        assert!(auth_failure_hint(msg).is_some(), "{msg}");
    }

    #[test]
    fn hint_matches_http_401() {
        assert!(auth_failure_hint("HTTP Error 401: Unauthorized").is_some());
    }

    #[test]
    fn hint_ignores_unrelated_failures() {
        assert!(auth_failure_hint("ERROR: Video unavailable").is_none());
        assert!(auth_failure_hint("HTTP Error 404: Not Found").is_none());
        assert!(auth_failure_hint("network is unreachable").is_none());
        assert!(auth_failure_hint("").is_none());
    }

    #[test]
    fn with_auth_hint_appends_once() {
        let once = with_auth_hint("ERROR: login required".to_string());
        assert!(once.contains("login required"), "{once}");
        assert!(once.contains("sign-in"), "{once}");
        let twice = with_auth_hint(once.clone());
        assert_eq!(twice, once, "hint must not be appended twice");
    }

    #[test]
    fn with_auth_hint_leaves_other_messages_unchanged() {
        let msg = "ERROR: Video unavailable".to_string();
        assert_eq!(with_auth_hint(msg.clone()), msg);
    }

    #[test]
    fn credentials_accept_a_normal_pair() {
        let login = LoginCredentials::new("alice@example.com".into(), "s3cret".into())
            .expect("normal pair should validate");
        assert_eq!(login.username(), "alice@example.com");
        assert_eq!(login.password(), "s3cret");
    }

    #[test]
    fn credentials_reject_bad_usernames() {
        assert!(LoginCredentials::new(String::new(), "pw".into()).is_none());
        assert!(LoginCredentials::new("  ".into(), "pw".into()).is_none());
        assert!(LoginCredentials::new("al ice".into(), "pw".into()).is_none());
        assert!(LoginCredentials::new("a".repeat(129), "pw".into()).is_none());
    }

    #[test]
    fn credentials_reject_bad_passwords() {
        assert!(LoginCredentials::new("alice".into(), "p\nw".into()).is_none());
        assert!(LoginCredentials::new("alice".into(), "p".repeat(513)).is_none());
    }

    #[test]
    fn credentials_allow_leading_dashes() {
        // Transport is a config file now, not argv: a leading `-` is data.
        assert!(LoginCredentials::new("-alice".into(), "pw".into()).is_some());
        assert!(LoginCredentials::new("alice".into(), "-pw".into()).is_some());
    }

    #[test]
    fn try_new_names_the_rejected_rule() {
        use LoginCredentialError::*;
        assert_eq!(
            LoginCredentials::try_new(String::new(), "pw".into()).unwrap_err(),
            EmptyUsername
        );
        assert_eq!(
            LoginCredentials::try_new("  ".into(), "pw".into()).unwrap_err(),
            EmptyUsername
        );
        assert_eq!(
            LoginCredentials::try_new("a".repeat(129), "pw".into()).unwrap_err(),
            UsernameTooLong
        );
        assert_eq!(
            LoginCredentials::try_new("al ice".into(), "pw".into()).unwrap_err(),
            UsernameChars
        );
        assert_eq!(
            LoginCredentials::try_new("alice".into(), "p".repeat(513)).unwrap_err(),
            PasswordTooLong
        );
        assert_eq!(
            LoginCredentials::try_new("alice".into(), "p\nw".into()).unwrap_err(),
            PasswordControls
        );
        let ok = LoginCredentials::try_new("alice".into(), String::new()).unwrap();
        assert_eq!(ok.username(), "alice");
        assert_eq!(ok.password(), "");
    }

    #[test]
    fn credentials_allow_empty_password() {
        let login = LoginCredentials::new("alice".into(), String::new())
            .expect("username-only login should validate");
        assert_eq!(login.password(), "");
    }

    #[test]
    fn password_debug_is_redacted() {
        let login = LoginCredentials::new("alice".into(), "s3cret-value".into()).unwrap();
        let shown = format!("{login:?}");
        assert!(!shown.contains("s3cret-value"), "{shown}");
    }

    #[test]
    fn ytdlp_config_content_quotes_values() {
        let login = LoginCredentials::new("alice".into(), "s3cret with space".into()).unwrap();
        assert_eq!(
            ytdlp_config_content(&login),
            "--username alice\n--password 's3cret with space'\n"
        );
        // Quotes and backslashes inside single quotes stay literal except
        // the quote escape itself.
        let tricky = LoginCredentials::new("alice".into(), "a'b \"c\\".into()).unwrap();
        assert_eq!(
            ytdlp_config_content(&tricky),
            "--username alice\n--password 'a'\"'\"'b \"c\\'\n"
        );
        // Empty password is still emitted (keeps yt-dlp from prompting).
        let bare = LoginCredentials::new("alice".into(), String::new()).unwrap();
        assert_eq!(
            ytdlp_config_content(&bare),
            "--username alice\n--password ''\n"
        );
    }

    #[test]
    fn ytdlp_config_args_point_at_the_file() {
        let path = std::path::Path::new("/tmp/grab-login.conf");
        assert_eq!(
            ytdlp_config_args(Some(path)),
            vec!["--config-locations", "/tmp/grab-login.conf"]
        );
        assert!(ytdlp_config_args(None).is_empty());
    }

    #[test]
    fn wipe_file_zeroes_contents_before_removal() {
        let path = std::env::temp_dir().join(format!("grab-wipe-test-{}", std::process::id()));
        let secret = b"--password s3cret\n";
        std::fs::write(&path, secret).unwrap();
        wipe_file(&path);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            vec![0_u8; secret.len()],
            "staged credentials must be overwritten, not just unlinked"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn staged_ytdlp_config_writes_then_deletes() {
        let runtime =
            std::env::temp_dir().join(format!("grab-login-staging-test-{}", std::process::id()));
        std::fs::create_dir_all(&runtime).unwrap();
        let _env = ScopedRuntimeDir::apply(Some(&runtime));
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        let staged = StagedLoginConfig::for_ytdlp(&login).expect("staged config");
        let path = staged.path().to_path_buf();
        assert!(path.exists());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            ytdlp_config_content(&login)
        );
        drop(staged);
        assert!(!path.exists(), "staged config must be deleted on drop");
        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// Scoped `XDG_RUNTIME_DIR` override, restored on drop. The guard is
    /// held until drop so these tests serialize even under a plain
    /// parallel `cargo test` (CI already runs --test-threads=1).
    struct ScopedRuntimeDir {
        saved: Option<std::ffi::OsString>,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl ScopedRuntimeDir {
        fn apply(runtime: Option<&std::path::Path>) -> Self {
            Self::apply_os(runtime.map(|p| p.as_os_str().to_os_string()))
        }

        fn apply_os(runtime: Option<std::ffi::OsString>) -> Self {
            let guard = ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let saved = std::env::var_os("XDG_RUNTIME_DIR");
            // SAFETY: guard held until drop; env restored there.
            unsafe {
                match &runtime {
                    Some(dir) => std::env::set_var("XDG_RUNTIME_DIR", dir),
                    None => std::env::remove_var("XDG_RUNTIME_DIR"),
                }
            }
            Self {
                saved,
                _guard: guard,
            }
        }
    }

    impl Drop for ScopedRuntimeDir {
        fn drop(&mut self) {
            // SAFETY: guard still held (dropped after this); restored here.
            unsafe {
                match &self.saved {
                    Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
                    None => std::env::remove_var("XDG_RUNTIME_DIR"),
                }
            }
        }
    }

    #[test]
    fn staged_login_refuses_disk_fallback_without_runtime_dir() {
        // Without XDG_RUNTIME_DIR the cookie staging dir falls back to
        // ~/.cache on disk — login configs must refuse that rather than
        // persist plaintext there.
        let _env = ScopedRuntimeDir::apply(None);
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        assert!(
            StagedLoginConfig::for_ytdlp(&login).is_err(),
            "login staging must refuse the disk fallback"
        );
        assert!(
            StagedLoginConfig::for_gallery(&login).is_err(),
            "login staging must refuse the disk fallback"
        );
        // The unset case names the missing variable. (Match, not
        // unwrap_err: StagedLoginConfig has no Debug impl.)
        let err = match StagedLoginConfig::for_ytdlp(&login) {
            Ok(_) => panic!("login staging must refuse the disk fallback"),
            Err(e) => e,
        };
        assert!(err.contains("is not set"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn staged_login_refuses_non_utf8_runtime_dir() {
        // cookie_staging_dir() reads the var as UTF-8 and falls back to
        // ~/.cache on a non-UTF-8 value; the guard must not let that
        // through just because the raw OsString is non-empty.
        use std::os::unix::ffi::OsStringExt;
        let _env = ScopedRuntimeDir::apply_os(Some(std::ffi::OsString::from_vec(vec![0xff])));
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        let err = match StagedLoginConfig::for_ytdlp(&login) {
            Ok(_) => panic!("login staging must refuse the disk fallback"),
            Err(e) => e,
        };
        assert!(
            err.contains("unavailable") && !err.contains("is not set"),
            "{err}"
        );
    }

    #[test]
    fn gallery_config_content_is_extractor_json() {
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&gallery_config_content(&login)).unwrap();
        assert_eq!(value["extractor"]["username"], "alice");
        assert_eq!(value["extractor"]["password"], "s3cret");
        // Root switch: gallery-dl must never prompt (getpass can reach
        // /dev/tty even with null stdin when launched from a terminal).
        assert_eq!(value["input"], false, "{value}");
        // Username-only: no password key (gallery-dl prompts on empty too).
        let bare = LoginCredentials::new("alice".into(), String::new()).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&gallery_config_content(&bare)).unwrap();
        assert_eq!(value["extractor"]["username"], "alice");
        assert!(value["extractor"].get("password").is_none(), "{value}");
        assert_eq!(value["input"], false, "{value}");
    }

    #[test]
    fn gallery_config_args_point_at_the_file() {
        let path = std::path::Path::new("/tmp/grab-login.json");
        assert_eq!(
            gallery_config_args(Some(path)),
            vec!["-c", "/tmp/grab-login.json"]
        );
        assert!(gallery_config_args(None).is_empty());
    }

    #[test]
    fn credentials_reject_control_passwords() {
        assert!(LoginCredentials::new("alice".into(), "p\u{b}w".into()).is_none());
        assert!(LoginCredentials::new("alice".into(), "p\u{1b}w".into()).is_none());
        // Tab stays allowed (quoted config values carry it literally).
        assert!(LoginCredentials::new("alice".into(), "p\tw".into()).is_some());
    }

    #[test]
    fn scrub_secret_also_replaces_percent_encoded_form() {
        assert_eq!(
            scrub_secret("see https://x.test/?pw=p%40ss%20word", Some("p@ss word")),
            "see https://x.test/?pw=(redacted)"
        );
    }

    #[test]
    fn scrub_secret_replaces_common_encodings() {
        // Lowercase-hex percent encoding and quote_plus ('+' for
        // space) are the forms Python-based backends emit in URLs.
        assert_eq!(
            scrub_secret(
                "see https://x.test/?pw=p%40ss%20word%2fx",
                Some("p@ss word/x")
            ),
            "see https://x.test/?pw=(redacted)"
        );
        assert_eq!(
            scrub_secret(
                "see https://x.test/?pw=p%40ss+word%2Fx",
                Some("p@ss word/x")
            ),
            "see https://x.test/?pw=(redacted)"
        );
        // Slash-preserving quoting leaves '/' literal.
        assert_eq!(
            scrub_secret(
                "see https://x.test/?pw=p%40ss%20word/x",
                Some("p@ss word/x")
            ),
            "see https://x.test/?pw=(redacted)"
        );
        // The shell-quoted config form yt-dlp may echo back.
        assert_eq!(
            scrub_secret("config said 'p@ss word/x' twice", Some("p@ss word/x")),
            "config said (redacted) twice"
        );
        // JSON unicode-escaped form (ensure_ascii dumps).
        assert_eq!(
            scrub_secret("json pw=p\\u00e4 ss end", Some("pä ss")),
            "json pw=(redacted) end"
        );
        // Base64 (Basic-auth headers).
        assert_eq!(
            scrub_secret("Authorization: Basic cEBzcyB3b3JkL3g=", Some("p@ss word/x")),
            "Authorization: Basic (redacted)"
        );
        // The standard Basic value is base64(username:password), which
        // password-only scrubbing cannot match.
        let login = LoginCredentials::new("alice".into(), "s3cret-pass".into()).unwrap();
        let combined =
            base64_encode(format!("{}:{}", login.username(), login.password()).as_bytes());
        assert_eq!(
            scrub_credentials(&format!("Authorization: Basic {combined}"), Some(&login)),
            "Authorization: Basic (redacted)"
        );
        let unpadded = combined
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_");
        assert_eq!(
            scrub_credentials(&format!("Authorization: Basic {unpadded}"), Some(&login)),
            "Authorization: Basic (redacted)"
        );
    }

    #[test]
    fn scrub_secret_replaces_known_password() {
        assert_eq!(
            scrub_secret("failed with s3cret-pass in text", Some("s3cret-pass")),
            "failed with (redacted) in text"
        );
        assert_eq!(scrub_secret("s3cret", Some("")), "s3cret");
        assert_eq!(scrub_secret("s3cret", None), "s3cret");
    }

    #[test]
    fn scrub_secret_redacts_short_passwords_only_at_delimited_boundaries() {
        // Short passwords must be removed from credential fields without
        // corrupting unrelated words that happen to contain the same letters.
        assert_eq!(
            scrub_secret("password=cat&next=1", Some("cat")),
            "password=(redacted)&next=1"
        );
        assert_eq!(scrub_secret("cat", Some("cat")), "(redacted)");
        assert_eq!(
            scrub_secret("concatenate the value", Some("cat")),
            "concatenate the value"
        );
    }

    #[test]
    fn scrub_secret_redacts_encoded_short_password_variants() {
        // The base64 form of a three-character password is not itself short
        // and must be redacted even when it sits inside a longer blob.
        let encoded = base64_encode(b"cat");
        let text = format!("Authorization: Basic {encoded}payload");
        let scrubbed = scrub_secret(&text, Some("cat"));
        assert!(
            !scrubbed.contains(&encoded),
            "encoded short-password variants must not survive: {scrubbed}"
        );
    }

    #[test]
    fn replace_delimited_redacts_every_eligible_occurrence() {
        assert_eq!(
            replace_delimited("cat!cat", "cat"),
            "(redacted)!(redacted)"
        );
        assert_eq!(replace_delimited("(cat)(cat)", "cat"), "((redacted))((redacted))");
    }

    #[test]
    fn probe_suffix_binds_username_and_password() {
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        let suffix = probe_identity_suffix(Some(&login));
        assert!(suffix.starts_with("#login:alice:"), "{suffix}");
        assert!(!suffix.contains("s3cret"));
        let rotated = LoginCredentials::new("alice".into(), "rotated".into()).unwrap();
        assert_ne!(
            suffix,
            probe_identity_suffix(Some(&rotated)),
            "a rotated password must not hit the previous password's cache entry"
        );
        assert_eq!(probe_identity_suffix(None), "");
    }
}
