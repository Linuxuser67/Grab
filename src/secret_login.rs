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
    // Non-special schemes have an opaque origin, which serializes as "null"
    // for every URL: two unrelated sites would share one credential key.
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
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
    let parsed = url::Url::parse(origin).ok()?;
    if parsed.scheme() != "https" || parsed.port_or_known_default() != Some(443) {
        return None;
    }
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

/// Stored credentials for the exact `origin` (most recently stored user), if any.
///
/// Legacy host-only keys are ambiguous across schemes and ports, so they are
/// migrated only for HTTPS on its effective default port. Persist the new
/// origin-scoped entry before removing the old copy; failed persistence leaves
/// the old entry intact so the next lookup can retry.
pub async fn lookup(origin: &str) -> Option<LoginCredentials> {
    if let Some(found) = lookup_key(origin).await {
        return Some(found);
    }
    let host = legacy_migration_key(origin)?;
    let legacy = lookup_key(&host).await?;
    if store(origin, &legacy).await
        && libsecret::password_clear_future(Some(&schema()), attributes(&host))
            .await
            .is_err()
    {
        tracing::debug!(origin, "migrated login but could not clear legacy key");
    }
    Some(legacy)
}

/// Remember `login` for `origin`. Best-effort: failures are logged without
/// secret material and leave the session-only attempt untouched.
/// Returns whether Secret Service confirmed the write; migration uses this
/// result to avoid clearing the only copy after a failed store.
pub async fn store(origin: &str, login: &LoginCredentials) -> bool {
    let label = format!("Grab login for {origin}");
    let secret = encode_secret(login);
    match libsecret::password_store_future(
        Some(&schema()),
        attributes(origin),
        Some(libsecret::COLLECTION_DEFAULT),
        &label,
        &secret,
    )
    .await
    {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(origin, error = %error, "remembering login failed");
            false
        }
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
    let mut restore_failed = false;
    for login in &keep {
        restore_failed |= !store(key, login).await;
    }
    if restore_failed {
        // The collect-clear-restore above is not atomic: if a re-store
        // failed, that survivor is gone from the keyring. Surface it at
        // warn rather than losing it silently.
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
        assert_eq!(
            legacy_migration_key("https://example.com:443"),
            Some("example.com".to_string())
        );
        assert_eq!(legacy_migration_key("http://example.com"), None);
        assert_eq!(legacy_migration_key("https://example.com:8443"), None);
        assert_eq!(legacy_migration_key("not a url"), None);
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
        // Opaque origins all serialize as "null": never share a key.
        assert_eq!(origin_key("ftp://example.com/file"), None);
        assert_eq!(origin_key("custom-scheme://example.com/file"), None);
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
