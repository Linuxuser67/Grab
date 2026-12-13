//! Opt-in credential remembering via the desktop Secret Service
//! (gnome-keyring, KWallet, …): the standard GNOME way to persist a
//! password without ever writing it to the app's own files.
//!
//! Items are addressed by attributes (`application`, `host`, `username`);
//! only the password is secret. Every operation is best-effort: no session
//! bus, no keyring, or a locked collection simply means "not remembered"
//! and the caller falls back to the session-only behavior. Nothing here
//! logs secrets, usernames beyond debug host context, or error payloads.

use crate::download_auth::LoginCredentials;
use gio::prelude::*;
use glib::Variant;
use std::collections::HashMap;

const SERVICE: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
const COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";
const ITEM_IFACE: &str = "org.freedesktop.Secret.Item";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const TIMEOUT_MS: i32 = 5_000;

/// Attribute key tying an item to Grab.
const APPLICATION: &str = "grab";

/// The lookup key for a page URL: its host, or `None` when the text has
/// none. Credentials pre-fill only on an exact host match.
pub fn host_key(url: &str) -> Option<String> {
    let host = crate::video_probe::page_host(url.trim());
    (!host.is_empty()).then_some(host)
}

/// Search attributes for one host, optionally narrowed to one username.
pub fn attributes(host: &str, username: Option<&str>) -> HashMap<String, String> {
    let mut attrs = HashMap::from([
        ("application".to_string(), APPLICATION.to_string()),
        ("host".to_string(), host.to_string()),
    ]);
    if let Some(username) = username {
        attrs.insert("username".to_string(), username.to_string());
    }
    attrs
}

/// Build login credentials from a stored secret value.
pub fn credentials_from_secret(username: String, secret: Vec<u8>) -> Option<LoginCredentials> {
    let password = String::from_utf8(secret).ok()?;
    LoginCredentials::new(username, password)
}

async fn call(
    conn: &gio::DBusConnection,
    path: &str,
    interface: &str,
    method: &str,
    params: Option<&Variant>,
) -> Result<Variant, String> {
    conn.call_future(
        Some(SERVICE),
        path,
        interface,
        method,
        params,
        None,
        gio::DBusCallFlags::NONE,
        TIMEOUT_MS,
    )
    .await
    .map_err(|e| e.to_string())
}

/// Open a "plain" session (no encryption negotiated; the transport is the
/// authenticated Unix session socket, as the Secret Service API allows).
/// Returns the session object path.
async fn open_session(conn: &gio::DBusConnection) -> Result<String, String> {
    let params = Variant::tuple_from_iter([
        "plain".to_variant(),
        Variant::from_variant(&"".to_variant()),
    ]);
    let reply = call(
        conn,
        SERVICE_PATH,
        SERVICE_IFACE,
        "OpenSession",
        Some(&params),
    )
    .await?;
    reply
        .child_value(0)
        .str()
        .map(String::from)
        .ok_or_else(|| "secret session reply had no path".to_string())
}

async fn close_session(conn: &gio::DBusConnection, session: &str) {
    let params = Variant::tuple_from_iter([session.to_variant()]);
    let _ = call(
        conn,
        SERVICE_PATH,
        SERVICE_IFACE,
        "CloseSession",
        Some(&params),
    )
    .await;
}

async fn session_bus() -> Result<gio::DBusConnection, String> {
    gio::bus_get_future(gio::BusType::Session)
        .await
        .map_err(|e| e.to_string())
}

/// Unlocked item paths matching the attributes.
async fn search_items(
    conn: &gio::DBusConnection,
    attrs: &HashMap<String, String>,
) -> Result<Vec<String>, String> {
    let params = Variant::tuple_from_iter([attrs.clone().to_variant()]);
    let reply = call(
        conn,
        SERVICE_PATH,
        SERVICE_IFACE,
        "SearchItems",
        Some(&params),
    )
    .await?;
    Ok(reply
        .child_value(0)
        .get::<Vec<String>>()
        .unwrap_or_default())
}

/// The password bytes for one item, read through `session`.
async fn get_secret(
    conn: &gio::DBusConnection,
    session: &str,
    item_path: &str,
) -> Result<Vec<u8>, String> {
    let params = Variant::tuple_from_iter([
        vec![item_path.to_string()].to_variant(),
        session.to_variant(),
    ]);
    let reply = call(
        conn,
        SERVICE_PATH,
        SERVICE_IFACE,
        "GetSecrets",
        Some(&params),
    )
    .await?;
    let secrets = reply.child_value(0);
    let mut iter = secrets.iter();
    let first = iter
        .next()
        .ok_or_else(|| "secret reply had no entries".to_string())?;
    // Dict entry: (path, (session, params, value, content_type)).
    let secret = first.child_value(1);
    Ok(secret.child_value(2).get::<Vec<u8>>().unwrap_or_default())
}

/// One `org.freedesktop.DBus.Properties.Get` read, unwrapped from its `v`.
async fn property(
    conn: &gio::DBusConnection,
    path: &str,
    interface: &str,
    name: &str,
) -> Result<Variant, String> {
    let params = Variant::tuple_from_iter([interface.to_variant(), name.to_variant()]);
    let reply = call(conn, path, PROPS_IFACE, "Get", Some(&params)).await?;
    reply
        .child_value(0)
        .get::<Variant>()
        .ok_or_else(|| "property reply was not a variant".to_string())
}

async fn item_attributes(
    conn: &gio::DBusConnection,
    item_path: &str,
) -> Result<HashMap<String, String>, String> {
    let value = property(conn, item_path, ITEM_IFACE, "Attributes").await?;
    Ok(value.get::<HashMap<String, String>>().unwrap_or_default())
}

/// First collection that is not locked. A locked keyring is never prompted
/// from background lookups: remembering simply stays unavailable.
async fn first_unlocked_collection(conn: &gio::DBusConnection) -> Result<Option<String>, String> {
    let collections = property(conn, SERVICE_PATH, SERVICE_IFACE, "Collections").await?;
    for path in collections.get::<Vec<String>>().unwrap_or_default() {
        let locked = property(conn, &path, COLLECTION_IFACE, "Locked")
            .await
            .ok()
            .and_then(|v| v.get::<bool>())
            .unwrap_or(true);
        if !locked {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Whether the Secret Service answers on this session bus at all (inside
/// Flatpak: whether the sandbox was granted `org.freedesktop.secrets`).
/// Used by Preferences to offer the one-time `flatpak override` grant.
pub async fn available() -> bool {
    let Ok(conn) = session_bus().await else {
        return false;
    };
    let Ok(session) = open_session(&conn).await else {
        return false;
    };
    close_session(&conn, &session).await;
    true
}

/// Stored credentials for `host` (first matching user), if any.
pub async fn lookup(host: &str) -> Option<LoginCredentials> {
    let found = lookup_inner(host).await;
    if found.is_none() {
        tracing::debug!(host, "no remembered login found");
    }
    found
}

async fn lookup_inner(host: &str) -> Option<LoginCredentials> {
    let conn = session_bus().await.ok()?;
    let session = open_session(&conn).await.ok()?;
    let result = lookup_with_session(&conn, &session, host).await;
    close_session(&conn, &session).await;
    result
}

async fn lookup_with_session(
    conn: &gio::DBusConnection,
    session: &str,
    host: &str,
) -> Option<LoginCredentials> {
    let paths = search_items(conn, &attributes(host, None)).await.ok()?;
    let item_path = paths.first()?;
    let username = item_attributes(conn, item_path)
        .await
        .ok()?
        .remove("username")?;
    let secret = get_secret(conn, session, item_path).await.ok()?;
    credentials_from_secret(username, secret)
}

/// Remember `login` for `host`, replacing any previous entry for the same
/// user. Best-effort: failures are logged without secret material.
pub async fn store(host: &str, login: &LoginCredentials) {
    if let Err(error) = store_inner(host, login).await {
        tracing::debug!(host, error = %error, "remembering login failed");
    }
}

async fn store_inner(host: &str, login: &LoginCredentials) -> Result<(), String> {
    let conn = session_bus().await?;
    let collection = first_unlocked_collection(&conn)
        .await?
        .ok_or_else(|| "no unlocked secret collection".to_string())?;
    let session = open_session(&conn).await?;

    let properties = glib::VariantDict::new(None);
    properties.insert("label", format!("Grab login for {host}"));
    properties.insert("attributes", attributes(host, Some(login.username())));
    let secret = Variant::tuple_from_iter([
        session.to_variant(),
        Vec::<u8>::new().to_variant(),
        login.password().as_bytes().to_vec().to_variant(),
        "text/plain".to_variant(),
    ]);
    let params = Variant::tuple_from_iter([
        collection.to_variant(),
        properties.end(),
        secret,
        true.to_variant(),
    ]);
    let result = call(
        &conn,
        SERVICE_PATH,
        SERVICE_IFACE,
        "CreateItem",
        Some(&params),
    )
    .await;
    close_session(&conn, &session).await;
    result.map(|_| ())
}

/// Forget the remembered login for this host+user, if any.
pub async fn forget(host: &str, username: &str) {
    if username.is_empty() {
        return;
    }
    let Ok(conn) = session_bus().await else {
        return;
    };
    let Ok(paths) = search_items(&conn, &attributes(host, Some(username))).await else {
        return;
    };
    for path in paths {
        // The reply is a prompt path (only when a collection is locked);
        // with an unlocked collection the delete completes inline. Either
        // way there is nothing to act on here.
        let _ = call(&conn, &path, ITEM_IFACE, "Delete", None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_key_extracts_the_host() {
        assert_eq!(
            host_key("https://example.com/watch?v=1"),
            Some("example.com".to_string())
        );
        assert_eq!(host_key(""), None);
        assert_eq!(host_key("   "), None);
    }

    #[test]
    fn attributes_carry_application_host_and_user() {
        let host_only = attributes("example.com", None);
        assert_eq!(
            host_only.get("host").map(String::as_str),
            Some("example.com")
        );
        assert!(!host_only.contains_key("username"));
        let with_user = attributes("example.com", Some("alice"));
        assert_eq!(
            with_user.get("application").map(String::as_str),
            Some("grab")
        );
        assert_eq!(with_user.get("username").map(String::as_str), Some("alice"));
    }

    #[test]
    fn stored_secret_round_trips_to_credentials() {
        let login = credentials_from_secret("alice".into(), b"s3cret".to_vec())
            .expect("stored pair should validate");
        assert_eq!(login.username(), "alice");
        assert_eq!(login.password(), "s3cret");
        assert!(credentials_from_secret("alice".into(), vec![0xff, 0xfe]).is_none());
    }
}
