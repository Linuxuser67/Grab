//! Opt-in credential remembering via libsecret, the standard GNOME
//! credential store. Inside Flatpak, libsecret transparently uses its
//! Secret-portal file backend (a per-app key held by the host keyring,
//! secrets encrypted in the app's private data dir), so remembered logins
//! need no `org.freedesktop.secrets` talk permission; outside the sandbox
//! libsecret talks to the Secret Service directly. Same API either way.
//!
//! Items are addressed by non-secret attributes (`application`, `host`);
//! username+password ride inside the secret value as JSON so a host-only
//! lookup can recover the user. Every operation is best-effort: no
//! backend/keyring simply means "not remembered" and callers fall back to
//! session-only credentials. Nothing here logs secret material.

use crate::download_auth::LoginCredentials;
use gio::prelude::*;
use glib::Variant;
use std::collections::HashMap;

const APPLICATION: &str = "grab";
const SCHEMA_NAME: &str = "io.github.linuxuser67.Grab";

/// The lookup key for a page URL: its canonical origin (scheme, host,
/// effective port), or `None` when the text has none. Credentials
/// pre-fill only on an exact origin match, like browsers — a login
/// saved for one origin must never be submitted to a sibling origin
/// on the same host. The libsecret attribute is still named `host`;
/// its value is this origin string.
pub fn origin_key(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    if parsed.host_str().is_none_or(|host| host.is_empty()) {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

/// The pre-origin-denominated key for an origin key: its bare host.
/// Items stored before origin keying live under this key.
fn legacy_host_key(origin: &str) -> Option<String> {
    let host = url::Url::parse(origin).ok()?.host_str()?.to_string();
    (!host.is_empty() && host != origin).then_some(host)
}

/// Legacy credentials were stored under the bare host. That key is
/// unambiguous only for the HTTPS default origin used by the migration path.
fn legacy_migration_key(origin: &str) -> Option<String> {
    legacy_host_key(origin)
}

fn schema() -> libsecret::Schema {
    libsecret::Schema::new(
        SCHEMA_NAME,
        libsecret::SchemaFlags::DONT_MATCH_NAME,
        HashMap::from([
            ("application", libsecret::SchemaAttributeType::String),
            ("host", libsecret::SchemaAttributeType::String),
        ]),
    )
}

fn attributes(host: &str) -> HashMap<&str, &str> {
    HashMap::from([("application", APPLICATION), ("host", host)])
}

/// Secret value encoding: JSON, so a host-only lookup can recover the
/// username while the attributes themselves stay non-secret.
pub fn encode_secret(login: &LoginCredentials) -> String {
    serde_json::json!({
        "username": login.username(),
        "password": login.password(),
    })
    .to_string()
}

/// Inverse of [`encode_secret`]; anything else (foreign items sharing the
/// host attribute, truncated values) is simply not ours.
pub fn decode_secret(text: &str) -> Option<LoginCredentials> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    LoginCredentials::new(
        value.get("username")?.as_str()?.to_string(),
        value.get("password")?.as_str()?.to_string(),
    )
}

async fn lookup_key(key: &str) -> Option<LoginCredentials> {
    libsecret::password_lookup_future(Some(&schema()), attributes(key))
        .await
        .ok()
        .flatten()
        .and_then(|secret| decode_secret(&secret))
}

/// Host-only key whose pre-6.7.1 entries exact-origin lookup never reads
/// again; `lookup` clears them opportunistically on an exact miss so
/// they do not linger as orphans forever.
fn legacy_cleanup_key(origin: &str) -> Option<String> {
    legacy_host_key(origin)
}

/// Stored credentials for the exact `origin` (most recently stored user), if any.
/// Legacy host-only entries are deliberately not consulted: they cannot
/// identify the scheme or port of the origin that originally stored them.
/// On an exact miss those orphaned entries are cleared best-effort.
pub async fn lookup(origin: &str) -> Option<LoginCredentials> {
    if let Some(found) = lookup_key(origin).await {
        return Some(found);
    }
    if let Some(host) = legacy_cleanup_key(origin) {
        clear_legacy_entries(&host).await;
    }
    None
}

/// Remove every host-only entry under `host` (bounded like `forget`).
/// Best-effort: entries that no longer decode or refuse to clear are
/// left for `forget` to remove later.
async fn clear_legacy_entries(host: &str) {
    for _ in 0..8 {
        if lookup_key(host).await.is_none() {
            break;
        }
        if libsecret::password_clear_future(Some(&schema()), attributes(host))
            .await
            .is_err()
        {
            break;
        }
    }
}

/// Remember `login` for `origin`. Best-effort: failures are logged without
/// secret material and leave the session-only attempt untouched.
pub async fn store(origin: &str, login: &LoginCredentials) {
    let label = format!("Grab login for {origin}");
    let secret = encode_secret(login);
    if let Err(error) = libsecret::password_store_future(
        Some(&schema()),
        attributes(origin),
        Some(libsecret::COLLECTION_DEFAULT),
        &label,
        &secret,
    )
    .await
    {
        tracing::debug!(origin, error = %error, "remembering login failed");
    }
}

/// Whether a stored entry is the forget target. Store trims usernames
/// (`LoginCredentials::try_new`), so the requested name is trimmed too.
fn is_forget_target(stored_username: &str, requested: &str) -> bool {
    stored_username == requested.trim()
}

/// Forget remembered logins for this origin+user, under both the
/// origin key and the legacy host-only key (lookups no longer read
/// host-only entries, so clearing them removes the orphaned
/// pre-6.7.1 copy instead of resurrecting anything).
pub async fn forget(origin: &str, username: &str) {
    let username = username.trim();
    if username.is_empty() {
        return;
    }
    forget_for_key(origin, username).await;
    if let Some(host) = legacy_host_key(origin) {
        forget_for_key(&host, username).await;
    }
}

/// Duplicates per key are possible and lookup surfaces one at a time in
/// no guaranteed order, so stopping at the first non-matching entry
/// would bury the target under another user's newer entry. Instead:
/// collect every other user's login (clearing as we go), then re-store
/// the survivors. Bounded; best-effort like the rest of this module.
async fn forget_for_key(key: &str, username: &str) {
    let mut keep: Vec<LoginCredentials> = Vec::new();
    for _ in 0..8 {
        let Some(current) = lookup_key(key).await else {
            break;
        };
        let is_target = is_forget_target(current.username(), username);
        if libsecret::password_clear_future(Some(&schema()), attributes(key))
            .await
            .is_err()
        {
            // Restore what we already collected below, then stop.
            break;
        }
        if !is_target
            && !keep
                .iter()
                .any(|k| k.username() == current.username() && k.password() == current.password())
        {
            keep.push(current);
        }
    }
    for login in &keep {
        store(key, login).await;
    }
    if !keep.is_empty() && lookup_key(key).await.is_none() {
        // The collect-clear-restore above is not atomic: if every re-store
        // failed, the survivors are gone from the keyring. Surface it at
        // warn rather than losing them silently.
        tracing::warn!(
            key,
            kept = keep.len(),
            "restoring logins after forget failed; entries may be lost"
        );
    }
}

/// Whether the host Secret Service answers directly on this session bus.
/// Inside Flatpak that needs the opt-in talk grant; Preferences probes it
/// to offer the one-time override command for Chromium cookie import
/// (remembered logins go through libsecret and need no grant). A "plain"
/// session only — no items are read.
pub async fn direct_service_available() -> bool {
    let Ok(conn) = gio::bus_get_future(gio::BusType::Session).await else {
        return false;
    };
    let Ok(session) = open_session(&conn).await else {
        return false;
    };
    close_session(&conn, &session).await;
    true
}

const SERVICE: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
const TIMEOUT_MS: i32 = 5_000;

async fn open_session(conn: &gio::DBusConnection) -> Result<String, String> {
    let params = Variant::tuple_from_iter([
        "plain".to_variant(),
        Variant::from_variant(&"".to_variant()),
    ]);
    let reply = conn
        .call_future(
            Some(SERVICE),
            SERVICE_PATH,
            SERVICE_IFACE,
            "OpenSession",
            Some(&params),
            None,
            gio::DBusCallFlags::NONE,
            TIMEOUT_MS,
        )
        .await
        .map_err(|e| e.to_string())?;
    reply
        .child_value(0)
        .str()
        .map(String::from)
        .ok_or_else(|| "secret session reply had no path".to_string())
}

async fn close_session(conn: &gio::DBusConnection, session: &str) {
    let params = Variant::tuple_from_iter([session.to_variant()]);
    let _ = conn
        .call_future(
            Some(SERVICE),
            SERVICE_PATH,
            SERVICE_IFACE,
            "CloseSession",
            Some(&params),
            None,
            gio::DBusCallFlags::NONE,
            TIMEOUT_MS,
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_migration_is_limited_to_https_default_port() {
        assert_eq!(
            legacy_migration_key("https://example.com"),
            Some("example.com".to_string())
        );
        assert_eq!(legacy_migration_key("http://example.com"), None);
        assert_eq!(legacy_migration_key("https://example.com:8443"), None);
    }

    #[test]
    fn legacy_cleanup_key_is_the_host_of_the_origin() {
        assert_eq!(
            legacy_cleanup_key("https://example.com:8443"),
            Some("example.com".to_string())
        );
        assert_eq!(legacy_cleanup_key("example.com"), None);
        assert_eq!(legacy_cleanup_key("not a url"), None);
    }

    #[test]
    fn host_key_is_the_canonical_origin() {
        assert_eq!(
            origin_key("https://example.com/watch?v=1"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            origin_key("http://example.com/watch"),
            Some("http://example.com".to_string())
        );
        assert_eq!(
            origin_key("https://example.com:443/watch"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            origin_key("https://example.com:8443/watch"),
            Some("https://example.com:8443".to_string())
        );
        assert_eq!(origin_key(""), None);
        assert_eq!(origin_key("   "), None);
    }

    #[test]
    fn forget_target_matching_trims_requested_username() {
        assert!(is_forget_target("alice", "alice"));
        assert!(is_forget_target("alice", "  alice  "));
        assert!(!is_forget_target("alice", "bob"));
        assert!(!is_forget_target("alice", "   "));
    }

    #[test]
    fn attributes_carry_application_and_host_only() {
        let attrs = attributes("example.com");
        assert_eq!(attrs.get("application"), Some(&"grab"));
        assert_eq!(attrs.get("host"), Some(&"example.com"));
        assert!(!attrs.contains_key("username"));
    }

    #[test]
    fn secret_encoding_round_trips() {
        let login = LoginCredentials::new("alice@example.com".into(), "s3cret".into()).unwrap();
        let decoded = decode_secret(&encode_secret(&login)).expect("round trip");
        assert_eq!(decoded.username(), "alice@example.com");
        assert_eq!(decoded.password(), "s3cret");
    }

    #[test]
    fn secret_decoding_rejects_foreign_values() {
        assert!(decode_secret("s3cret").is_none());
        assert!(decode_secret("{}").is_none());
        assert!(decode_secret(r#"{"username":"alice"}"#).is_none());
    }
}
