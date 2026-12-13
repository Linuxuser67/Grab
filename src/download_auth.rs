//! Per-download login credentials and auth-failure surfacing.
//!
//! Credentials are session-memory only: they ride on the job/item in RAM and
//! are never written to the queue file (the gallery job serializes with this
//! field skipped). The password wrapper redacts `Debug` so a stray
//! `{:?}` of a job cannot leak it into logs.

use gettextrs::gettext;

const MAX_USERNAME_LEN: usize = 128;
const MAX_PASSWORD_LEN: usize = 512;

/// A login password. `Debug` is redacted unconditionally.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginPassword(String);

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

impl LoginCredentials {
    /// Validate and build. The username is trimmed; the password is taken
    /// verbatim (it may be empty for username-only logins). Values that
    /// would confuse argv parsing (leading `-`, embedded newlines) or blow
    /// the length caps are rejected.
    pub fn new(username: String, password: String) -> Option<Self> {
        let username = username.trim().to_string();
        valid_username(&username)
            .then_some(())
            .and_then(|()| LoginPassword::new(password))
            .map(|password| Self { username, password })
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
        && !username.starts_with('-')
        && !username
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

fn valid_password(password: &str) -> bool {
    password.len() <= MAX_PASSWORD_LEN
        && !password.starts_with('-')
        && !password.chars().any(|c| matches!(c, '\n' | '\r' | '\0'))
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

/// Guidance appended to a failure whose backend output says the download
/// needs sign-in. `None` when the message shows no auth demand.
pub fn auth_failure_hint(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    AUTH_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
        .then(|| {
            gettext(
                "This download needs sign-in. Enter the username and password in the new-download form, or set browser cookies in Preferences.",
            )
        })
}

/// Append the auth guidance to `message` when it matches, once.
pub fn with_auth_hint(message: String) -> String {
    let Some(hint) = auth_failure_hint(&message) else {
        return message;
    };
    if message.contains(&hint) {
        return message;
    }
    format!("{}\n\n{hint}", message.trim_end())
}

/// `--username`/`--password` argv for yt-dlp. Empty when `None`; the
/// password flag is omitted for username-only logins.
pub fn ytdlp_login_args(login: Option<&LoginCredentials>) -> Vec<String> {
    let Some(login) = login else {
        return Vec::new();
    };
    let mut args = vec!["--username".to_string(), login.username().to_string()];
    if !login.password().is_empty() {
        args.push("--password".to_string());
        args.push(login.password().to_string());
    }
    args
}

/// Suffix distinguishing a login probe's info-JSON cache key from the
/// anonymous one. Username only — never the password.
pub fn probe_identity_suffix(login: Option<&LoginCredentials>) -> String {
    match login {
        Some(login) => format!("#login:{}", login.username()),
        None => String::new(),
    }
}

/// `-u`/`-p` argv for gallery-dl. Empty when `None`; the password flag is
/// omitted for username-only logins.
pub fn gallery_login_args(login: Option<&LoginCredentials>) -> Vec<String> {
    let Some(login) = login else {
        return Vec::new();
    };
    let mut args = vec!["-u".to_string(), login.username().to_string()];
    if !login.password().is_empty() {
        args.push("-p".to_string());
        args.push(login.password().to_string());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(LoginCredentials::new("-alice".into(), "pw".into()).is_none());
        assert!(LoginCredentials::new("a".repeat(129), "pw".into()).is_none());
    }

    #[test]
    fn credentials_reject_bad_passwords() {
        assert!(LoginCredentials::new("alice".into(), "p\nw".into()).is_none());
        assert!(LoginCredentials::new("alice".into(), "-pw".into()).is_none());
        assert!(LoginCredentials::new("alice".into(), "p".repeat(513)).is_none());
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
    fn ytdlp_args_carry_the_pair() {
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        assert_eq!(
            ytdlp_login_args(Some(&login)),
            vec!["--username", "alice", "--password", "s3cret"]
        );
        assert!(ytdlp_login_args(None).is_empty());
    }

    #[test]
    fn ytdlp_args_skip_empty_password() {
        let login = LoginCredentials::new("alice".into(), String::new()).unwrap();
        assert_eq!(ytdlp_login_args(Some(&login)), vec!["--username", "alice"]);
    }

    #[test]
    fn probe_suffix_names_the_user_only() {
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        assert_eq!(probe_identity_suffix(Some(&login)), "#login:alice");
        assert_eq!(probe_identity_suffix(None), "");
        assert!(!probe_identity_suffix(Some(&login)).contains("s3cret"));
    }

    #[test]
    fn gallery_args_carry_the_pair() {
        let login = LoginCredentials::new("alice".into(), "s3cret".into()).unwrap();
        assert_eq!(
            gallery_login_args(Some(&login)),
            vec!["-u", "alice", "-p", "s3cret"]
        );
        assert!(gallery_login_args(None).is_empty());
    }
}
