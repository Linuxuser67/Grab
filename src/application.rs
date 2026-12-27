//! Application lifecycle: startup (actions once), activate (window),
//! open (URLs/files), shutdown (stop downloads, persist queue).

use crate::download::DownloadManager;
use crate::settings::AppSettings;
use crate::window;
use crate::window_rows::ngettext_count;
use crate::{APP_ID, preferences};
use adw::prelude::*;
use gettextrs::gettext;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use std::cell::RefCell;
use std::rc::Rc;

struct State {
    manager: Rc<DownloadManager>,
    settings: AppSettings,
    toasts: Rc<adw::ToastOverlay>,
    window: adw::ApplicationWindow,
    search_toggle: gtk4::ToggleButton,
    add_card: crate::inline_add::AddCard,
}

/// Convert Cargo/SemVer prerelease separators to AppStream's release-version syntax.
/// AppStream requires '~' for prereleases so they sort before the corresponding stable version.
fn appstream_release_version(version: &str) -> String {
    version
        .replace("-beta.", "~beta.")
        .replace("-alpha.", "~alpha.")
        .replace("-rc.", "~rc.")
}

/// True for an http(s) URL pointing at a .torrent file (case-insensitive).
fn is_remote_torrent_url(uri: &url::Url) -> bool {
    matches!(uri.scheme(), "http" | "https")
        && uri
            .path()
            .rsplit('.')
            .next()
            .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
}

/// How long a remote .torrent fetch may take overall (headers + body).
/// Per-request, not on the shared client builder: a total timeout there
/// would kill slow legitimate downloads too.
const TORRENT_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// What went wrong fetching a remote .torrent.
#[derive(Debug, PartialEq, Eq)]
enum TorrentFetchError {
    Failed(String),
    TimedOut,
    TooLarge,
}

impl From<crate::download_emulation::EmulatedSendError> for TorrentFetchError {
    fn from(error: crate::download_emulation::EmulatedSendError) -> Self {
        match error {
            crate::download_emulation::EmulatedSendError::TimedOut => Self::TimedOut,
            crate::download_emulation::EmulatedSendError::Failed { message, .. } => {
                Self::Failed(crate::backend_debug::redact_query_tokens(&message))
            }
        }
    }
}

/// Remote torrent files are small; refuse absurd payloads before buffering them.
const MAX_TORRENT_BYTES: u64 = 10 * 1024 * 1024;

/// Read a response body under the original torrent-fetch deadline and size cap.
async fn read_torrent_response_body<S, B, E>(
    stream: S,
    content_length: Option<u64>,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, TorrentFetchError>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    use crate::response_body::BoundedBodyError;

    crate::response_body::read_bounded_stream(stream, content_length, MAX_TORRENT_BYTES, deadline)
        .await
        .map_err(|error| match error {
            BoundedBodyError::TooLarge => TorrentFetchError::TooLarge,
            BoundedBodyError::DeadlineExceeded => TorrentFetchError::TimedOut,
            BoundedBodyError::Stream(error) => TorrentFetchError::Failed(
                crate::backend_debug::redact_query_tokens(&error.to_string()),
            ),
        })
}

/// Fetch a remote .torrent with one optional browser-emulated retry for 403/429.
async fn fetch_remote_torrent_bytes_with_emulated(
    guarded_client: &crate::download_net::GuardedClient,
    headers: reqwest::header::HeaderMap,
    url: &str,
    timeout: std::time::Duration,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
) -> Result<Vec<u8>, TorrentFetchError> {
    let failed = |error: reqwest::Error| {
        if error.is_timeout() {
            TorrentFetchError::TimedOut
        } else {
            TorrentFetchError::Failed(error.without_url().to_string())
        }
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let request = guarded_client
        .get(url)
        .headers(headers)
        .build()
        .map_err(failed)?;
    let response = tokio::time::timeout_at(deadline, guarded_client.execute(request))
        .await
        .map_err(|_| TorrentFetchError::TimedOut)?
        .map_err(|error| match error {
            crate::download_net::GuardedRequestError::Transport(error) if error.is_timeout() => {
                TorrentFetchError::TimedOut
            }
            crate::download_net::GuardedRequestError::Transport(error) => {
                TorrentFetchError::Failed(error.without_url().to_string())
            }
            crate::download_net::GuardedRequestError::Policy(message) => {
                TorrentFetchError::Failed(message)
            }
        })?;

    if let Some(emulated) = emulated {
        let requested_url = url::Url::parse(url)
            .map_err(|_| TorrentFetchError::Failed("The .torrent URL is invalid".to_string()))?;
        let plan = crate::download_emulation::plan_emulated_retry(
            response.status(),
            &requested_url,
            response.url(),
            deadline,
            false,
            crate::download_emulation::RetryHeaderPolicy::RefererOnly,
        );
        if let Some(plan) = plan {
            // The guarded client has already checked redirects and DNS. Retry
            // only the final rejected URL; navigation retries keep Referer only.
            drop(response);
            let request = emulated.request(&plan.url, plan.include_referer);
            let response = tokio::time::timeout_at(
                deadline,
                emulated.send(request, &plan.url, plan.remaining),
            )
            .await
            .map_err(|_| TorrentFetchError::TimedOut)?
            .map_err(TorrentFetchError::from)?;
            if !response.status().is_success() {
                return Err(TorrentFetchError::Failed(format!(
                    "The .torrent retry returned HTTP {}",
                    response.status().as_u16()
                )));
            }
            let content_length = response.content_length();
            return read_torrent_response_body(response.bytes_stream(), content_length, deadline)
                .await;
        }
    }

    let response = response.error_for_status().map_err(failed)?;
    let content_length = response.content_length();
    read_torrent_response_body(response.bytes_stream(), content_length, deadline).await
}

/// Request context for one remote .torrent browser handoff.
struct RemoteTorrentSource {
    guarded_client: crate::download_net::GuardedClient,
    headers: reqwest::header::HeaderMap,
    emulated: Option<crate::download_emulation::EmulatedClient>,
    url: String,
    file_name: String,
}

/// Fetch a remote .torrent URL and run it through the torrent intake, mirroring
/// the local .torrent file path: the picker for multi-file torrents, direct
/// enqueue otherwise.
async fn intake_remote_torrent(
    manager: Rc<DownloadManager>,
    toasts: Rc<adw::ToastOverlay>,
    add_card: crate::inline_add::AddCard,
    source: RemoteTorrentSource,
) -> Routed {
    let RemoteTorrentSource {
        guarded_client,
        headers,
        emulated,
        url,
        file_name,
    } = source;
    let fail = |msg: String| {
        toasts.add_toast(crate::ui_util::plain_toast(&msg));
    };
    let fetch_url = url.clone();
    let fetch_guarded_client = guarded_client.clone();
    let fetch = crate::runtime::tokio_rt().spawn(async move {
        fetch_remote_torrent_bytes_with_emulated(
            &fetch_guarded_client,
            headers,
            &fetch_url,
            TORRENT_FETCH_TIMEOUT,
            emulated.as_ref(),
        )
        .await
    });
    let fetched = match fetch.await {
        Ok(result) => result,
        Err(e) => Err(TorrentFetchError::Failed(format!(
            "torrent fetch task failed: {e}"
        ))),
    };
    let bytes = match fetched {
        Ok(b) => b,
        Err(TorrentFetchError::TooLarge) => {
            fail(gettext("That .torrent link is too large"));
            return Routed::Failed;
        }
        Err(TorrentFetchError::TimedOut) => {
            fail(format!(
                "{}: {}",
                gettext("Could not fetch that .torrent link"),
                gettext("timed out")
            ));
            return Routed::Failed;
        }
        Err(TorrentFetchError::Failed(e)) => {
            fail(format!(
                "{}: {e}",
                gettext("Could not fetch that .torrent link")
            ));
            return Routed::Failed;
        }
    };
    let stem = std::path::Path::new(&file_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    // Parse off the GTK thread: bencode decode and the info-hash hash are
    // CPU work on up to 10 MB.
    let parsed = gio::spawn_blocking(move || {
        let list = crate::torrent::torrent_file_list(&bytes).map_err(|error| error.to_string())?;
        Ok::<_, String>((bytes, list))
    })
    .await;
    let (bytes, (_tname, entries)) = match parsed {
        Ok(Ok(data)) => data,
        Ok(Err(e)) => {
            fail(e);
            return Routed::Failed;
        }
        Err(e) => {
            tracing::warn!(error = ?e, "torrent parse worker failed");
            fail(gettext("Could not read that .torrent file"));
            return Routed::Failed;
        }
    };
    // Multi-file torrents offer per-file switches in the inline picker's
    // right-sliding page.
    if entries.len() > 1 {
        add_card.open_torrent_picker(file_name, bytes, entries);
        // Picker opened, not queued: return OpenedCard (202) so the
        // extension keeps the browser copy until the user chooses.
        Routed::OpenedCard
    } else {
        if let Err(e) = manager
            .enqueue_torrent_file_async(bytes, &stem, None, None)
            .await
        {
            fail(e);
            return Routed::Failed;
        }
        Routed::Queued
    }
}

/// Restore the original URL from a browser-extension handoff.
///
/// The extension sends `grab://<scheme>/<url-without-scheme>` (the `http://`
/// or `https://` prefix is carried as the first path segment because the
/// custom scheme replaces it); the desktop entry registers Grab as the
/// `x-scheme-handler/grab` handler. Older extension versions sent
/// `grab://<url-without-scheme>` with no scheme marker — those default to
/// https, the previous behavior. `grab://magnet:...` passes through as a
/// magnet link. Anything that is not a `grab:` URI is returned unchanged.
fn normalize_grab_uri(raw: &str) -> String {
    let Some(u) = raw
        .parse::<url::Url>()
        .ok()
        .filter(|u| u.scheme() == "grab")
    else {
        return raw.to_string();
    };
    // Magnet links: match the raw text, because parsing turns the ':' into
    // a query delimiter ("grab://magnet:?xt=..." parses with host "magnet").
    // .get(..7): byte index 7 may split a multi-byte char in a crafted URI.
    if let Some(rest) = raw.strip_prefix("grab://")
        && rest
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:"))
    {
        return format!("magnet:{}", &rest[7..]);
    }
    let Some(rest) = u.as_str().strip_prefix("grab://") else {
        return raw.to_string();
    };
    let (scheme, rest) = match rest.split_once('/') {
        Some(("http", r)) => ("http", r),
        Some(("https", r)) => ("https", r),
        _ => ("https", rest),
    };
    format!("{scheme}://{rest}")
}

/// True when an opened URI should land on the New Download card (pre-filled)
/// instead of enqueueing directly: any http(s) URL that isn't obviously a
/// direct file. The card probes it with yt-dlp exactly like a pasted URL, so
/// extractor-supported pages work with no per-site list; direct files skip
/// the probe delay. Stream manifests aren't direct files, so they land here
/// too (enqueueing would save the manifest XML as a file).
fn handoff_goes_to_card(uri: &url::Url) -> bool {
    // Manifests are called out explicitly: they must keep routing to the card
    // even if their extensions ever land in the direct-file list.
    crate::video::is_http_url(uri.as_str())
        && (!crate::video::is_direct_file_url(uri.as_str())
            || crate::video::is_stream_manifest_url(uri.as_str())
            || crate::manifest_intake::is_text_hls_endpoint_url(uri.as_str()))
}

/// True for handoffs that would enqueue on their own: plain files, magnets,
/// and remote `.torrent` fetches. The card is its own confirmation (its Add
/// button) — handoffs landing there skip the dialog.
fn grab_handoff_needs_confirm(uri: &url::Url) -> bool {
    !handoff_goes_to_card(uri)
}

/// Whether an outside handoff shows the "Add this download?" dialog.
///
/// `grab:` links use the auto-add preference (and always confirm private
/// targets). Extension handoffs additionally confirm when the caller could
/// not prove it is the paired extension: unpaired and legacy clients have no
/// authenticated identity, so auto-add must not silently queue their direct
/// files, magnets, or remote torrents. Card URLs still rely on the card's Add
/// button in that case.
fn handoff_should_confirm(
    via_grab: bool,
    extension_authenticated: Option<bool>,
    uri: &url::Url,
    auto_add: bool,
) -> bool {
    if !via_grab {
        return false;
    }
    let private = uri
        .host_str()
        .is_some_and(crate::download_net::is_local_or_private_host);
    let untrusted_extension =
        extension_authenticated == Some(false) && grab_handoff_needs_confirm(uri);
    private || untrusted_extension || (grab_handoff_needs_confirm(uri) && !auto_add)
}

/// An authenticated manifest handoff is routed to the Add card, where its Add
/// action (or configured auto-add behavior) owns confirmation. Private hosts
/// retain the existing explicit-confirmation requirement.
fn handoff_should_confirm_with_hint(
    via_grab: bool,
    extension_authenticated: Option<bool>,
    uri: &url::Url,
    auto_add: bool,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> bool {
    if via_grab && extension_authenticated == Some(true) && manifest_hint.is_some() {
        return uri
            .host_str()
            .is_some_and(crate::download_net::is_local_or_private_host);
    }
    handoff_should_confirm(via_grab, extension_authenticated, uri, auto_add)
}

fn handoff_goes_to_card_with_hint(
    uri: &url::Url,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> bool {
    manifest_hint.is_some() || handoff_goes_to_card(uri)
}

/// `grab:` handoffs bypass the intake's URL normalization, so re-apply its
/// userinfo rejection here: credentials must never be sent to a server as
/// Basic auth on a torrent fetch.
fn check_remote_torrent_uri(uri: &url::Url) -> Result<(), String> {
    if !uri.username().is_empty() || uri.password().is_some() {
        return Err(gettext("URLs with a username/password are not supported"));
    }
    Ok(())
}

/// Optional metadata that accompanies a browser or desktop handoff.
#[derive(Clone, Default)]
struct HandoffExtras {
    referer: Option<String>,
    captions: Vec<crate::extension_server::Caption>,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
}

/// What `route_open_uri` did with a URI.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Routed {
    /// Enqueued, or an async intake was started.
    Queued,
    /// Only the inline card was opened; nothing is downloading yet.
    OpenedCard,
    /// Rejected; the user already saw a toast.
    Failed,
}

/// Enqueue a URI that the handoff classifier has identified as a direct file
/// or magnet. Separated from the GTK/toast routing so auto-add's queueing path
/// can be exercised without networking or opening a confirmation dialog.
async fn enqueue_direct_handoff(
    manager: &Rc<DownloadManager>,
    uri: &url::Url,
    referer: Option<&str>,
    captions: Vec<crate::extension_server::Caption>,
) -> Result<(), String> {
    // A direct (non-picker) add implies the full torrent: revoke any stale
    // picker selection staged for this URL by an earlier, removed row.
    if crate::torrent::is_torrent(uri.as_str()) && !manager.has_nonterminal_url(uri.as_str()) {
        crate::torrent::drop_selection(uri.as_str());
    }
    manager
        .enqueue_async_batched(uri.as_str(), None, None, referer)
        .await
        .map(|(item, guard)| {
            item.set_handoff_captions(captions);
            drop(guard);
            drop(item);
        })
}

/// Route one opened URI: remote .torrent fetch, video card pre-fill, or plain
/// enqueue. Extracted from `connect_open` so the extension-handoff confirm
/// dialog can run it after the user approves.
async fn route_open_uri(
    manager: Rc<DownloadManager>,
    toasts: Rc<adw::ToastOverlay>,
    add_card: crate::inline_add::AddCard,
    settings: AppSettings,
    uri: url::Url,
    handoff: HandoffExtras,
    public_host_lease: Option<std::sync::Arc<crate::download_net::PublicResolutionLease>>,
) -> Routed {
    // Remote .torrent files: fetch the bytes and run the
    // torrent intake instead of saving the .torrent itself.
    if is_remote_torrent_url(&uri) && handoff.manifest_hint.is_none() {
        if let Err(e) = check_remote_torrent_uri(&uri) {
            toasts.add_toast(crate::ui_util::plain_toast(&e));
            return Routed::Failed;
        }
        let url = uri.as_str().to_string();
        // Decode percent-encoding and sanitize: the raw path would keep
        // `My%20Show.torrent` as the stem `My%20Show`.
        let file_name = crate::file_names::filename_from_url(uri.as_str());
        // The fetch honors the proxy settings like any other download.
        let proxy =
            match crate::download_net::DownloadOptions::from_settings(&settings).proxy_config() {
                Ok(p) => p,
                Err(e) => {
                    toasts.add_toast(crate::ui_util::plain_toast(&e));
                    return Routed::Failed;
                }
            };
        let referer_context =
            handoff
                .referer
                .as_deref()
                .map(|source| crate::referrer::RefererContext {
                    source,
                    target: uri.as_str(),
                });
        let headers = crate::download_net::source_referer_headers(referer_context);
        let emulated = crate::download_emulation::EmulatedClient::new_navigation(
            proxy.as_ref(),
            None,
            referer_context,
        );
        let guarded_client = match crate::download_net::http_client_and_policy_for_manual_redirects(
            proxy.as_ref(),
            uri.as_str(),
        ) {
            Ok(pair) => pair,
            Err(e) => {
                toasts.add_toast(crate::ui_util::plain_toast(&e));
                return Routed::Failed;
            }
        };
        // Fetch the torrent first; the intake returns the appropriate Routed
        // outcome (Queued/OpenedCard/Failed). The extension deletes the browser
        // copy only on 200 (Queued).
        return intake_remote_torrent(
            manager,
            toasts,
            add_card,
            RemoteTorrentSource {
                guarded_client,
                headers,
                emulated,
                url,
                file_name,
            },
        )
        .await;
    }
    // Anything over http(s) that isn't obviously a direct file takes the
    // inline card path (pre-filled): the card probes it with yt-dlp exactly
    // like a pasted URL. Plain enqueue would save a raw page — or a manifest
    // — as a file.
    if handoff_goes_to_card_with_hint(&uri, handoff.manifest_hint) {
        add_card.open_with_captions(
            Some(uri.as_str().to_string()),
            handoff.referer,
            handoff.captions,
            handoff.manifest_hint,
        );
        if let Some(lease) = public_host_lease {
            add_card.retain_public_resolution_lease(lease);
        }
        return Routed::OpenedCard;
    }
    match enqueue_direct_handoff(&manager, &uri, handoff.referer.as_deref(), handoff.captions).await
    {
        Ok(()) => Routed::Queued,
        Err(e) => {
            toasts.add_toast(crate::ui_util::plain_toast(&e));
            Routed::Failed
        }
    }
}

/// Single policy gate for an http(s)/magnet URI that arrived from outside the
/// window. Browser-extension POSTs, `grab:` links, AND system-handler
/// opens (`via_grab`) are all page-triggerable — a visited website can
/// launch a registered `magnet:` handler — so all three take the
/// untrusted-handoff policy below.
///
/// - Handoffs that would enqueue on their own show the confirm dialog first,
///   unless the auto-add toggle opted out of that protection. Unpaired and
///   legacy extension callers always confirm direct files; auto-add cannot
///   turn an unauthenticated request into a silent download.
/// - A handoff that skips the dialog has no explicit user approval behind it,
///   so its host must resolve to public addresses only: a name pointing at
///   127.0.0.1 or the LAN is refused at connect time. A handoff the user
///   confirmed is explicit consent to that URL (including its redirects), so
///   it is not forced through the public-only resolver.
///
/// `decision` is set for extension handoffs that asked to be told the outcome
/// (`/add?confirm=1`): it is answered `true` once Grab has taken the URL over
/// and `false` when the user declines, so the extension cancels the browser's
/// own download only after Grab really has it. Dropping it unanswered counts
/// as declined. `expires_at` is the server's confirmation deadline, used to
/// close the dialog before the waiting request expires.
/// A queued handoff keeps its authenticated skip-confirmation only
/// while the pairing generation it was validated under is current.
fn handoff_authenticated_at_dispatch(
    authenticated: bool,
    generation_at_add: u64,
    current_generation: u64,
) -> bool {
    authenticated && generation_at_add == current_generation
}

fn dispatch_handoff(
    s: &State,
    uri: url::Url,
    via_grab: bool,
    extension_authenticated: Option<bool>,
    decision: Option<tokio::sync::oneshot::Sender<crate::extension_server::HandoffOutcome>>,
    expires_at: Option<std::time::Instant>,
    handoff: HandoffExtras,
) {
    let (manager, toasts, add_card, settings) = (
        s.manager.clone(),
        s.toasts.clone(),
        s.add_card.clone(),
        s.settings.clone(),
    );
    let requires_confirmation = handoff_should_confirm_with_hint(
        via_grab,
        extension_authenticated,
        &uri,
        settings.auto_add_downloads(),
        handoff.manifest_hint,
    );
    // Only a browser handoff that skips confirmation is untrusted. Confirmed
    // handoffs and user-entered URLs retain the normal proxy/resolver behavior.
    let mut public_host_lease = None;
    if via_grab
        && !requires_confirmation
        && let Some(host) = uri.host_str()
        && !crate::download_net::is_local_or_private_host(host)
    {
        // Upstream proxies resolve targets themselves, bypassing Grab's DNS
        // filter for both extractor and direct-file requests. Refuse every
        // unconfirmed handoff while such a proxy is configured.
        if let Err(e) = crate::subprocess_proxy::validate_proxy_compatibility() {
            toasts.add_toast(crate::ui_util::plain_toast(&e));
            answer_handoff(decision, crate::extension_server::HandoffOutcome::Failed);
            return;
        }
        let Some(lease) = crate::download_net::acquire_public_resolution(host) else {
            toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                "This browser handoff cannot be accepted safely: the safe-host limit was reached.",
            )));
            answer_handoff(decision, crate::extension_server::HandoffOutcome::Failed);
            return;
        };
        public_host_lease = Some(lease);
    }
    if !requires_confirmation {
        // Route async (remote torrent fetch needs to complete before ack).
        // The lease is transferred to an open card or held until enqueue has
        // acquired the queue-row reference.
        glib::spawn_future_local(async move {
            let routed = route_open_uri(
                manager,
                toasts,
                add_card,
                settings,
                uri,
                handoff,
                public_host_lease,
            )
            .await;
            answer_handoff(decision, routed.into());
        });
        return;
    }
    // Validate before the dialog: the user should approve the canonical URL,
    // not a raw string that enqueue would reject (overlong, userinfo, etc.).
    let canonical = match crate::download_intake::normalize_url(uri.as_str()) {
        Ok(u) => u,
        Err(e) => {
            toasts.add_toast(crate::ui_util::plain_toast(&e));
            answer_handoff(decision, crate::extension_server::HandoffOutcome::Failed);
            return;
        }
    };
    let shown: url::Url = canonical.parse().unwrap_or_else(|_| uri.clone());
    // Enqueue the URL the dialog displays, not the raw one.
    let approved = shown.clone();
    // The dialog callbacks are `Fn`, so the one-shot sender sits in a shared
    // slot that the first answer empties. Closing the dialog some other way
    // drops the slot, and with it the sender: the extension sees a decline.
    let decision = std::rc::Rc::new(RefCell::new(decision));
    let on_cancel_decision = std::rc::Rc::clone(&decision);
    confirm_download(
        &s.window,
        &shown,
        expires_at,
        move || {
            // A timeout may have closed the request just before this click.
            // Do not enqueue when nobody is waiting for the outcome: the
            // extension already fell back to its own download.
            let expired = handoff_approval_expired(expires_at);
            let sender_closed = decision
                .borrow()
                .as_ref()
                .is_some_and(|sender| sender.is_closed());
            if expired || sender_closed {
                toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                    "This browser handoff expired before it was approved.",
                )));
                let _ = decision.borrow_mut().take();
                return;
            }
            // Route first, then answer: the extension deletes the browser
            // copy only if Grab really queued it.
            let manager_c = manager.clone();
            let toasts_c = toasts.clone();
            let add_card_c = add_card.clone();
            let settings_c = settings.clone();
            let approved_c = approved.clone();
            let handoff_c = handoff.clone();
            let decision_c = decision.clone();
            glib::spawn_future_local(async move {
                let routed = route_open_uri(
                    manager_c, toasts_c, add_card_c, settings_c, approved_c, handoff_c, None,
                )
                .await;
                answer_handoff(decision_c.borrow_mut().take(), routed.into());
            });
        },
        move || {
            answer_handoff(
                on_cancel_decision.borrow_mut().take(),
                crate::extension_server::HandoffOutcome::Declined,
            )
        },
    );
}

/// Tell a waiting extension request the handoff outcome.
fn answer_handoff(
    decision: Option<tokio::sync::oneshot::Sender<crate::extension_server::HandoffOutcome>>,
    outcome: crate::extension_server::HandoffOutcome,
) {
    if let Some(tx) = decision {
        // The request may have timed out already; nobody is left to tell.
        let _ = tx.send(outcome);
    }
}

/// Map the internal routing result to the handoff outcome.
impl From<Routed> for crate::extension_server::HandoffOutcome {
    fn from(routed: Routed) -> Self {
        match routed {
            Routed::Queued => crate::extension_server::HandoffOutcome::Queued,
            Routed::OpenedCard => crate::extension_server::HandoffOutcome::CardOpened,
            Routed::Failed => crate::extension_server::HandoffOutcome::Failed,
        }
    }
}

/// Process files opened through GApplication after startup has installed
/// the state and the queue manager has restored its saved rows.
fn handle_open_files(s: Rc<State>, files: Vec<gio::File>) {
    glib::spawn_future_local(async move {
        s.manager.wait_for_restore().await;
        if s.manager.is_shutting_down() {
            return;
        }
        if s.manager.restore_failed() {
            s.toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                "Could not process opened files because the saved queue could not be restored.",
            )));
            return;
        }
        for f in files {
            // grab: links arrive here from the browser extension; restore
            // the original URL so the normal routing below applies.
            let uri_text = normalize_grab_uri(&f.uri());
            // magnet: links arrive here when Grab is the system's magnet
            // handler; enqueue validates them like pasted links.
            if let Ok(uri) = uri_text.parse::<url::Url>()
                && matches!(uri.scheme(), "http" | "https" | "magnet")
            {
                // System-handler opens are page-triggerable (a website's
                // magnet: link plus the browser's launch prompt), so they
                // take the untrusted-handoff policy like grab: links.
                dispatch_handoff(&s, uri, true, None, None, None, HandoffExtras::default());
                continue;
            }
            if let Some(path) = f.path() {
                // .torrent files go to the torrent intake.
                if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
                {
                    let (manager, toasts, add_card) =
                        (s.manager.clone(), s.toasts.clone(), s.add_card.clone());
                    let stem = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "download".to_string());
                    let file_name = path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| format!("{stem}.torrent"));
                    glib::spawn_future_local(async move {
                        // Read and parse off the GTK thread: a large multi-file
                        // torrent must not stall the main loop.
                        let loaded =
                            gio::spawn_blocking(move || crate::torrent::load_torrent_file(&path))
                                .await;
                        let (bytes, _, entries) = match loaded {
                            Ok(Ok(data)) => data,
                            Ok(Err(e)) => {
                                toasts.add_toast(crate::ui_util::plain_toast(&e.to_string()));
                                return;
                            }
                            Err(e) => {
                                tracing::warn!(error = ?e, "torrent read/parse worker failed");
                                toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                                    "Could not read that .torrent file",
                                )));
                                return;
                            }
                        };
                        // Multi-file torrents offer per-file switches in the
                        // inline picker's right-sliding page.
                        if entries.len() > 1 {
                            add_card.open_torrent_picker(file_name, bytes, entries);
                        } else if let Err(e) = manager
                            .enqueue_torrent_file_async(bytes, &stem, None, None)
                            .await
                        {
                            toasts.add_toast(crate::ui_util::plain_toast(&e));
                        }
                    });
                    continue;
                }
                // Only .torrent files open as files now; anything else
                // explains itself instead of queuing garbage rows.
                s.toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                    "Only .torrent files can be opened directly",
                )));
            }
        }
        s.window.present();
    });
}

/// Route startup-open requests once the application state exists; retain them otherwise.
/// Keeping this decision in one place makes early D-Bus/URI delivery testable.
fn dispatch_open_files_or_defer(
    state: Option<Rc<State>>,
    pending: &RefCell<Vec<gio::File>>,
    files: Vec<gio::File>,
) {
    if let Some(state) = state {
        handle_open_files(state, files);
    } else {
        pending.borrow_mut().extend(files);
    }
}

fn take_pending_open_files(pending: &RefCell<Vec<gio::File>>) -> Vec<gio::File> {
    std::mem::take(&mut *pending.borrow_mut())
}

/// Atomically claim the one permitted orderly-shutdown attempt.
/// Ordinary close and explicit Quit share this gate to avoid racing persistence.
pub(crate) fn begin_shutdown_once(
    manager: &DownloadManager,
    shutdown_requested: &std::cell::Cell<bool>,
) -> bool {
    !shutdown_requested.replace(true) && manager.begin_async_shutdown()
}

pub fn setup(app: &adw::Application) {
    let state: Rc<RefCell<Option<Rc<State>>>> = Rc::new(RefCell::new(None));
    // GApplication can deliver open requests before startup has installed State.
    // Retain them and dispatch once the main window and queue manager exist.
    let pending_open_files: Rc<RefCell<Vec<gio::File>>> = Rc::new(RefCell::new(Vec::new()));
    // Set synchronously before scheduling shutdown work so close and explicit
    // Quit cannot race each other before shutdown_async is first polled.
    let shutdown_requested = Rc::new(std::cell::Cell::new(false));

    {
        let st = Rc::clone(&state);
        let pending_open_files = Rc::clone(&pending_open_files);
        let shutdown_requested = Rc::clone(&shutdown_requested);
        app.connect_startup(move |app| {
            // Browser extension integration via HTTP (see extension_server):
            // the server forwards URLs here, and we enqueue them like
            // pasted links.
            // Sweep crash leftovers before the extension listener can accept a
            // cold-start handoff. Queue restoration runs asynchronously after
            // the listener starts; sweeping there could delete a fresh cookie
            // jar staged by the request that woke this process.
            let startup_started_at = std::time::SystemTime::now();
            let cookie_sweep = crate::runtime::tokio_rt().spawn_blocking(move || {
                crate::cookies::sweep_cookie_staging_before(startup_started_at);
            });

            let settings = AppSettings::new();
            let store = gio::ListStore::new::<crate::download::DownloadItem>();
            let manager = DownloadManager::new(store, settings.clone());
            let publish_sweep_dir = std::path::PathBuf::from(manager.effective_download_dir());
            let publish_sweep = crate::runtime::tokio_rt().spawn_blocking(move || {
                crate::manifest_publish::sweep_stale_publish_temporaries(
                    &publish_sweep_dir,
                    startup_started_at,
                );
            });
            manager.restore_queue();
            manager.start_scheduler();

            // Bind the loopback endpoint as soon as the queue manager exists.
            // The extension's cold-start wake polls /hello before retrying its
            // cookie-bearing POST; starting the listener before building the
            // full GTK window removes that UI construction from the wake path.
            // The bounded channel buffers a POST until the GLib bridge below
            // has installed the application state and begins receiving it.
            let (ext_tx, mut ext_rx) = tokio::sync::mpsc::channel::<
                crate::extension_server::Handoff,
            >(crate::extension_server::QUEUE_DEPTH);
            // Keep filesystem cleanup off the GTK thread, but do not expose
            // /hello until it has finished: a handoff jar staged after the
            // listener starts must never be mistaken for startup debris.
            crate::runtime::tokio_rt().spawn(async move {
                if let Err(error) = cookie_sweep.await {
                    tracing::warn!(%error, "cookie staging startup sweep task failed");
                }
                if let Err(error) = publish_sweep.await {
                    tracing::warn!(%error, "manifest publication startup sweep task failed");
                }
                crate::extension_server::serve(ext_tx).await;
            });

            let toasts = Rc::new(adw::ToastOverlay::new());
            register_actions(app, &st, &shutdown_requested);
            let win = window::build_window(app, manager.clone(), settings.clone(), toasts.clone());
            win.2.widget().set_sensitive(false);
            st.borrow_mut().replace(Rc::new(State {
                manager: manager.clone(),
                settings,
                toasts: toasts.clone(),
                window: win.0.clone(),
                search_toggle: win.1,
                add_card: win.2.clone(),
            }));
            {
                let manager = manager.clone();
                let card = win.2.clone();
                let toasts = toasts.clone();
                glib::spawn_future_local(async move {
                    manager.wait_for_restore().await;
                    if manager.restore_failed() {
                        toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                            "Could not restore the saved queue. The original queue file was preserved; restart Grab to try again.",
                        )));
                    } else if !manager.is_shutting_down() {
                        card.widget().set_sensitive(true);
                    }
                });
            }
            let pending = take_pending_open_files(&pending_open_files);
            if !pending.is_empty()
                && let Some(s) = st.borrow().as_ref().cloned()
            {
                handle_open_files(s, pending);
            }

            // The normal close path must not block GTK while joining tasks or
            // flushing queue state. Stop the first close, wait asynchronously,
            // then replay the close once shutdown is complete.
            let manager_weak = Rc::downgrade(&manager);
            let closing = Rc::new(std::cell::Cell::new(false));
            let close_ready = Rc::new(std::cell::Cell::new(false));
            win.0.connect_close_request({
                let closing = closing.clone();
                let close_ready = close_ready.clone();
                let shutdown_requested = shutdown_requested.clone();
                move |window| {
                    if close_ready.get() {
                        return glib::Propagation::Proceed;
                    }
                    if closing.replace(true) {
                        return glib::Propagation::Stop;
                    }
                    let Some(manager) = manager_weak.upgrade() else {
                        return glib::Propagation::Proceed;
                    };
                    if !begin_shutdown_once(&manager, shutdown_requested.as_ref()) {
                        return glib::Propagation::Stop;
                    }
                    // Hide immediately so orderly background cleanup does not
                    // leave a disabled window on screen while shutdown drains.
                    window.set_sensitive(false);
                    window.set_visible(false);
                    let window = window.clone();
                    let closing_done = closing.clone();
                    let ready = close_ready.clone();
                    glib::MainContext::default().spawn_local(async move {
                        manager.finish_async_shutdown().await;
                        crate::extension_server::purge_handoff_cookies_async().await;
                        ready.set(true);
                        closing_done.set(false);
                        window.close();
                    });
                    glib::Propagation::Stop
                }
            });

            // Extension HTTP server -> download queue bridge. The listener
            // is already active; this receiver connects it to the application
            // once the GTK state and window are ready.
            let bridge_state = st.clone();
            glib::spawn_future_local(async move {
                while let Some(handoff) = ext_rx.recv().await {
                    // Early `continue`s below drop `decision`: a decline.
                    let (
                        url_text,
                        decision,
                        authenticated,
                        generation_at_add,
                        expires_at,
                        extras,
                        capture,
                    ) = (
                        handoff.url,
                        handoff.decision,
                        handoff.authenticated,
                        handoff.generation_at_add,
                        handoff.expires_at,
                        HandoffExtras {
                            referer: handoff.referer,
                            captions: handoff.captions,
                            manifest_hint: handoff.manifest_hint,
                        },
                        handoff.capture,
                    );
                    let s = match bridge_state.borrow().as_ref().cloned() {
                        Some(s) => s,
                        None => continue,
                    };
                    s.manager.wait_for_restore().await;
                    let authenticated = handoff_authenticated_at_dispatch(
                        authenticated,
                        generation_at_add,
                        crate::extension_server::pairing_generation(),
                    );
                    if s.manager.is_shutting_down() {
                        answer_handoff(decision, crate::extension_server::HandoffOutcome::Failed);
                        continue;
                    }
                    if s.manager.restore_failed() {
                        s.toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                            "Browser links cannot be queued because the saved queue could not be restored.",
                        )));
                        answer_handoff(decision, crate::extension_server::HandoffOutcome::Failed);
                        continue;
                    }
                    if let Some(capture) = capture {
                        if !authenticated {
                            answer_handoff(
                                decision,
                                crate::extension_server::HandoffOutcome::Failed,
                            );
                            continue;
                        }
                        match s.manager.enqueue_captured_file(capture).await {
                            Ok(_) => {
                                s.toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                                    "Browser recording added to Downloads",
                                )));
                                answer_handoff(
                                    decision,
                                    crate::extension_server::HandoffOutcome::Queued,
                                );
                            }
                            Err(error) => {
                                s.toasts.add_toast(crate::ui_util::plain_toast(&error));
                                answer_handoff(
                                    decision,
                                    crate::extension_server::HandoffOutcome::Failed,
                                );
                            }
                        }
                        continue;
                    }
                    // The extension sends the real URL (it unwraps grab:// in JS).
                    // The text is not echoed: it is attacker-controllable.
                    let Ok(uri) = url_text.parse::<url::Url>() else {
                        s.toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                            "Couldn't read the link sent by the browser extension",
                        )));
                        continue;
                    };
                    if !matches!(uri.scheme(), "http" | "https" | "magnet") {
                        continue;
                    }
                    dispatch_handoff(
                        &s,
                        uri,
                        true,
                        Some(authenticated),
                        decision,
                        expires_at,
                        extras,
                    );
                }
            });

            app.set_accels_for_action("app.add-download", &["<Control>n"]);
            app.set_accels_for_action("app.search", &["<Control>f"]);
            app.set_accels_for_action("app.close-window", &["<Control>w"]);
            app.set_accels_for_action("app.quit", &["<Control>q"]);
            app.set_accels_for_action("app.preferences", &["<Control>comma"]);
            app.set_accels_for_action("app.shortcuts", &["<Control>question"]);
        });
    }

    {
        let st = Rc::clone(&state);
        app.connect_activate(move |app| {
            app.withdraw_notification(window::BACKGROUND_NOTIF_ID);
            if let Some(s) = st.borrow().as_ref() {
                s.window.present();
            }
        });
    }

    {
        let st = Rc::clone(&state);
        let pending = Rc::clone(&pending_open_files);
        app.connect_open(move |_, files, _| {
            let state_now = st.borrow().as_ref().cloned();
            dispatch_open_files_or_defer(state_now, &pending, files.to_vec());
        });
    }

    {
        let st = Rc::clone(&state);
        app.connect_shutdown(move |_| {
            if let Some(s) = st.borrow().as_ref() {
                s.manager.shutdown();
            }
            // Fallback for shutdown paths that did not complete the orderly
            // async cleanup before GApplication emitted its shutdown signal.
            crate::extension_server::purge_handoff_cookies();
        });
    }
}

/// Destructive confirm dialog: Cancel/confirm responses, destructive styling,
/// Cancel as default and close. The body runs only on explicit confirmation,
/// since dialogs sit open while the queue may change.
fn destructive_confirm(
    parent: &impl gtk4::glib::object::IsA<gtk4::Widget>,
    heading: &str,
    body: &str,
    confirm_label: &str,
    on_confirm: impl Fn() + 'static,
) {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .build();
    dialog.add_response("cancel", &gettext("Cancel"));
    dialog.add_response("confirm", confirm_label);
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "confirm" {
            on_confirm();
        }
    });
    dialog.present(Some(parent));
}

/// Confirm dialog for browser-extension handoffs. Any web page can fire
/// `grab:` links, so handoffs that would enqueue on their own (plain files,
/// magnets, remote `.torrent` fetches) only proceed after an explicit OK —
/// the body shows the URL so the user sees what they are approving. Video
/// pages and stream manifests skip this: the New Download card's Add button
/// is already the confirmation.
/// Whether a browser handoff's confirmation deadline has passed. Kept pure so
/// the click-time guard is testable without a GTK dialog.
fn handoff_approval_expired(expires_at: Option<std::time::Instant>) -> bool {
    expires_at.is_some_and(|deadline| std::time::Instant::now() >= deadline)
}

fn confirm_download(
    parent: &impl gtk4::glib::object::IsA<gtk4::Widget>,
    uri: &url::Url,
    expires_at: Option<std::time::Instant>,
    on_confirm: impl Fn() + 'static,
    on_cancel: impl Fn() + 'static,
) {
    let dialog = adw::AlertDialog::builder()
        .heading(gettext("Add this download?"))
        .body(uri.as_str())
        .build();
    dialog.add_response("cancel", &gettext("Cancel"));
    dialog.add_response("download", &gettext("Download"));
    dialog.set_response_appearance("download", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let resolved = Rc::new(std::cell::Cell::new(false));
    let timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    let on_confirm = Rc::new(on_confirm);
    let on_cancel = Rc::new(on_cancel);
    if let Some(deadline) = expires_at {
        let dialog_for_timeout = dialog.clone();
        let resolved_for_timeout = Rc::clone(&resolved);
        let cancel_for_timeout = Rc::clone(&on_cancel);
        let timer_for_timeout = Rc::clone(&timer);
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let source = glib::timeout_add_local_once(remaining, move || {
            timer_for_timeout.borrow_mut().take();
            if resolved_for_timeout.replace(true) {
                return;
            }
            // close() may itself emit the close response; the resolved flag
            // makes the cancellation callback run exactly once.
            dialog_for_timeout.close();
            cancel_for_timeout();
        });
        *timer.borrow_mut() = Some(source);
    }
    let resolved_for_response = Rc::clone(&resolved);
    let timer_for_response = Rc::clone(&timer);
    let confirm_for_response = Rc::clone(&on_confirm);
    let cancel_for_response = Rc::clone(&on_cancel);
    dialog.connect_response(None, move |_, response| {
        if resolved_for_response.replace(true) {
            return;
        }
        if let Some(source) = timer_for_response.borrow_mut().take() {
            source.remove();
        }
        if response == "download" {
            confirm_for_response();
        } else {
            cancel_for_response();
        }
    });
    dialog.present(Some(parent));
}

fn register_actions(
    app: &adw::Application,
    st: &Rc<RefCell<Option<Rc<State>>>>,
    shutdown_requested: &Rc<std::cell::Cell<bool>>,
) {
    let entries = [
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("add-download")
                .activate(move |_, _, _| {
                    // Defer past the menu popover's close so the card's
                    // slide-down doesn't collide with it and looks janky.
                    let st = Rc::clone(&st);
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(120),
                        move || {
                            if let Some(s) = st.borrow().as_ref() {
                                s.add_card.toggle();
                            }
                        },
                    );
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("search")
                .activate(move |_, _, _| {
                    if let Some(s) = st.borrow().as_ref()
                        && s.search_toggle.is_visible()
                    {
                        s.search_toggle.set_active(!s.search_toggle.is_active());
                    }
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("close-window")
                .activate(move |_, _, _| {
                    if let Some(s) = st.borrow().as_ref() {
                        // Match the titlebar close button: active transfers
                        // keep running in the background; otherwise the app quits.
                        s.window.close();
                    }
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("cancel-all")
                .activate(move |_, _, _| {
                    let Some(s) = st.borrow().as_ref().cloned() else {
                        return;
                    };
                    let n = s.manager.active_count();
                    if n == 0 {
                        return;
                    }
                    let body = ngettext_count(
                        "This will cancel the active download.",
                        "This will cancel {n} active downloads.",
                        n,
                    );
                    let manager = s.manager.clone();
                    let toasts = s.toasts.clone();
                    destructive_confirm(
                        &s.window,
                        &gettext("Cancel All Downloads?"),
                        &body,
                        &gettext("Cancel All"),
                        move || {
                            // Count at confirm time: the queue may have
                            // changed while the dialog sat open.
                            let n = manager.active_count();
                            manager.cancel_all();
                            let toast = crate::ui_util::plain_toast(&ngettext_count(
                                "Cancelled download",
                                "Cancelled {n} downloads",
                                n,
                            ));
                            toasts.add_toast(toast);
                        },
                    );
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("retry-failed")
                .activate(move |_, _, _| {
                    if let Some(s) = st.borrow().as_ref() {
                        let n = s.manager.retry_failed();
                        if n > 0 {
                            s.toasts
                                .add_toast(crate::ui_util::plain_toast(&ngettext_count(
                                    "Retrying failed download",
                                    "Retrying {n} failed downloads",
                                    n,
                                )));
                        }
                    }
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("clear-finished")
                .activate(move |_, _, _| {
                    let Some(s) = st.borrow().as_ref().cloned() else {
                        return;
                    };
                    let n = s.manager.finished_count();
                    if n == 0 {
                        return;
                    }
                    // Records only: files stay on disk, so a destructive
                    // confirm must still spell the scope out.
                    let body = ngettext_count(
                        "This will remove the finished download from the list. The file stays on disk.",
                        "This will remove {n} finished downloads from the list. The files stay on disk.",
                        n,
                    );
                    let manager = s.manager.clone();
                    let toasts = s.toasts.clone();
                    destructive_confirm(
                        &s.window,
                        &gettext("Clear Finished Downloads?"),
                        &body,
                        &gettext("Clear Finished"),
                        move || {
                            let snapshots = manager.finished_snapshots();
                            let n = manager.clear_finished();
                            if n == 0 {
                                return;
                            }
                            let toast = crate::ui_util::plain_toast(&ngettext_count(
                                "Cleared finished download",
                                "Cleared {n} finished downloads",
                                n,
                            ));
                            toast.set_button_label(Some(&gettext("Undo")));
                            let m2 = manager.clone();
                            let undo_toasts = toasts.clone();
                            toast.connect_button_clicked(move |_| {
                                let manager = Rc::clone(&m2);
                                let toasts = undo_toasts.clone();
                                let snapshots = snapshots.clone();
                                glib::spawn_future_local(async move {
                                    if let Err(error) = manager.unremove_many_async(snapshots).await {
                                        toasts.add_toast(crate::ui_util::plain_toast(&error));
                                    }
                                });
                            });
                            toasts.add_toast(toast);
                        },
                    );
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("open-folder")
                .activate(move |_, _, _| {
                    if let Some(s) = st.borrow().as_ref() {
                        let dir = s.manager.effective_download_dir();
                        window::launch_path(std::path::Path::new(&dir), &s.toasts, false);
                    }
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("preferences")
                .activate(move |_, _, _| {
                    if let Some(s) = st.borrow().as_ref().cloned() {
                        preferences::show(&s.window, &s.settings);
                    }
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("about")
                .activate(move |_, _, _| {
                    if let Some(s) = st.borrow().as_ref() {
                        // from_appdata aborts on a missing resource, so only
                        // use it when the catalog is registered: About must
                        // never crash the app.
                        const METAINFO: &str = "/io/github/linuxuser67/Grab/metainfo.xml";
                        let registered =
                            gio::resources_lookup_data(METAINFO, gio::ResourceLookupFlags::NONE)
                                .is_ok();
                        let about = if registered {
                            // Name/version/notes come from the metainfo
                            // catalog; icon and license can't, so literal.
                            // AppStream uses '~' for prereleases, while the compiled
                            // application version uses Cargo's '-'. Pass the AppStream
                            // spelling for release-note lookup to avoid a missing-release
                            // critical, then restore the user-facing package version.
                            let appstream_version = appstream_release_version(env!("GRAB_VERSION"));
                            let about =
                                adw::AboutDialog::from_appdata(METAINFO, Some(&appstream_version));
                            about.set_version(env!("GRAB_VERSION"));
                            about.set_application_icon(APP_ID);
                            about.set_license_type(gtk4::License::Gpl30Only);
                            about
                        } else {
                            let about = adw::AboutDialog::new();
                            about.set_application_name("Grab");
                            about
                        };
                        about.present(Some(&s.window));
                    }
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            gio::ActionEntry::builder("shortcuts")
                .activate(move |_, _, _| {
                    if let Some(s) = st.borrow().as_ref() {
                        let dialog = adw::ShortcutsDialog::new();
                        let section =
                            adw::ShortcutsSection::new(Some(&gettext("Downloads") as &str));
                        section.add(adw::ShortcutsItem::new(
                            &gettext("New Download"),
                            "<Control>n",
                        ));
                        section.add(adw::ShortcutsItem::new(&gettext("Rename"), "F2"));
                        // Plain items: these actions have no accelerators,
                        // and from_action would imply a keybinding.
                        section.add(adw::ShortcutsItem::new(&gettext("Cancel All"), ""));
                        section.add(adw::ShortcutsItem::new(&gettext("Retry Failed"), ""));
                        section.add(adw::ShortcutsItem::from_action(
                            &gettext("Search"),
                            "app.search",
                        ));
                        dialog.add(section);
                        let section2 =
                            adw::ShortcutsSection::new(Some(&gettext("General") as &str));
                        section2.add(adw::ShortcutsItem::from_action(
                            &gettext("Preferences"),
                            "app.preferences",
                        ));
                        section2.add(adw::ShortcutsItem::new(
                            &gettext("Close Window"),
                            "<Control>w",
                        ));
                        section2.add(adw::ShortcutsItem::new(&gettext("Quit"), "<Control>q"));
                        dialog.add(section2);
                        dialog.present(Some(&s.window));
                    }
                })
                .build()
        },
        {
            let st = Rc::clone(st);
            let shutdown_requested = Rc::clone(shutdown_requested);
            gio::ActionEntry::builder("quit")
                .activate(move |app: &adw::Application, _, _| {
                    // Explicit Quit must not pass through close-request's
                    // "hide to background" behavior used for ordinary closes.
                    if let Some(s) = st.borrow().as_ref().cloned() {
                        // Claim shutdown synchronously, before yielding to the
                        // GLib context, so a concurrent close cannot start a
                        // second task that quits before persistence finishes.
                        if !begin_shutdown_once(&s.manager, shutdown_requested.as_ref()) {
                            return;
                        }
                        let app = app.clone();
                        glib::MainContext::default().spawn_local(async move {
                            // Explicit Quit must feel immediate even though we
                            // keep the process alive to flush the queue safely.
                            s.window.set_sensitive(false);
                            s.window.set_visible(false);
                            s.manager.finish_async_shutdown().await;
                            crate::extension_server::purge_handoff_cookies_async().await;
                            app.quit();
                        });
                    } else {
                        app.quit();
                    }
                })
                .build()
        },
        gio::ActionEntry::builder("present")
            .activate(|app: &adw::Application, _, _| app.activate())
            .build(),
    ];
    app.add_action_entries(entries);
}

#[cfg(test)]
mod tests {
    use super::{
        Routed, TorrentFetchError, appstream_release_version, check_remote_torrent_uri,
        dispatch_open_files_or_defer, enqueue_direct_handoff,
        fetch_remote_torrent_bytes_with_emulated, grab_handoff_needs_confirm,
        handoff_authenticated_at_dispatch, handoff_goes_to_card, handoff_goes_to_card_with_hint,
        handoff_should_confirm, handoff_should_confirm_with_hint, is_remote_torrent_url,
        normalize_grab_uri, take_pending_open_files,
    };
    use crate::download::DownloadManager;
    use gettextrs::gettext;
    use gtk4::gio;
    use gtk4::prelude::*;

    #[test]
    fn torrent_retry_classifies_typed_send_errors_without_message_matching() {
        assert_eq!(
            TorrentFetchError::from(crate::download_emulation::EmulatedSendError::TimedOut),
            TorrentFetchError::TimedOut
        );
        assert_eq!(
            TorrentFetchError::from(crate::download_emulation::EmulatedSendError::Failed {
                message: "Could not retry the .torrent link with browser emulation: HTTP 403"
                    .to_string(),
                source: None,
            }),
            TorrentFetchError::Failed(
                "Could not retry the .torrent link with browser emulation: HTTP 403".to_string()
            ),
            "the retry failure keeps its cause while staying classified as Failed"
        );
    }

    fn auto_add_test_settings(
        enabled: bool,
        tag: &str,
    ) -> (crate::settings::AppSettings, std::path::PathBuf) {
        let queue_file =
            std::env::temp_dir().join(format!("grab-auto-add-{}-{tag}.json", std::process::id()));
        let _ = std::fs::remove_file(&queue_file);
        // Cargo test runs this suite serially; isolate the GSettings schema,
        // memory backend, and persisted queue so no real network transfer starts.
        // SAFETY: serial test process; no other thread reads these variables
        // while this setup runs.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
            std::env::set_var("GRAB_QUEUE_FILE", &queue_file);
        }
        let settings = crate::settings::AppSettings::new();
        settings
            .set_boolean(crate::settings::key::AUTO_ADD_DOWNLOADS, enabled)
            .expect("set auto-add preference");
        (settings, queue_file)
    }

    #[test]
    fn text_hls_endpoint_routes_to_the_add_card_not_direct_file_queue() {
        for raw in [
            "https://cdn.example.test/hls/playlist.txt?token=secret",
            "https://cdn.example.test/hls/index.txt",
            "https://cdn.example.test/notes.txt",
            "https://cdn.example.test/hls/stream.txt",
        ] {
            let uri = url::Url::parse(raw).expect("valid fixture URL");
            assert!(handoff_goes_to_card(&uri), "{raw}");
            assert!(!grab_handoff_needs_confirm(&uri), "{raw}");
        }

        for raw in [
            "http://cdn.example.test/hls/playlist.txt",
            "https://user:pass@cdn.example.test/hls/playlist.txt",
        ] {
            let uri = url::Url::parse(raw).expect("valid fixture URL");
            assert!(
                !crate::manifest_intake::is_text_hls_endpoint_url(uri.as_str()),
                "{raw}"
            );
        }
    }

    #[test]
    fn direct_handoff_drops_stale_torrent_selection() {
        let (settings, _queue_file) = auto_add_test_settings(true, "direct-selection");
        // One slot only (0 is outside the key's range): the enqueue returns
        // after row creation; any spawned intake is dropped with the runtime.
        settings.set_int("max-concurrent", 1).unwrap();
        let manager = DownloadManager::new(
            gio::ListStore::new::<crate::download_row::DownloadItem>(),
            settings,
        );
        let url = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        crate::torrent::stage_selection(url, vec![1]);
        let uri = url::Url::parse(url).expect("valid magnet URL");

        // The selection drop happens before intake; magnet metadata listing
        // can block far longer than this assertion needs, so bound the wait
        // and assert on the selection state either way.
        let _ = crate::runtime::tokio_rt().block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                enqueue_direct_handoff(&manager, &uri, None, Vec::new()),
            )
            .await
        });
        assert_eq!(
            crate::torrent::get_selection(url),
            None,
            "a non-picker add must revoke the stale staged selection"
        );
        crate::torrent::drop_selection(url);
    }

    #[test]
    fn authenticated_manifest_hints_open_the_card_without_a_second_confirmation() {
        let opaque =
            url::Url::parse("https://cdn.example.test/media.mp4?id=1").expect("opaque media URL");
        assert!(
            handoff_goes_to_card_with_hint(
                &opaque,
                Some(crate::extension_server::ManifestHint::Dash),
            ),
            "even a file-looking URL with a trusted protocol hint must use the Add card",
        );
        assert!(
            !handoff_should_confirm_with_hint(
                true,
                Some(true),
                &opaque,
                false,
                Some(crate::extension_server::ManifestHint::Dash),
            ),
            "the card's Add button is the explicit user confirmation",
        );
        assert!(
            handoff_should_confirm_with_hint(
                true,
                Some(true),
                &url::Url::parse("http://192.168.1.20/stream").expect("private URL"),
                false,
                Some(crate::extension_server::ManifestHint::Hls),
            ),
            "private targets still require confirmation",
        );
    }

    #[test]
    fn auto_add_public_direct_handoff_reaches_queue_and_reports_queued() {
        let (settings, queue_file) = auto_add_test_settings(true, "enabled");
        let manager = DownloadManager::new(
            gio::ListStore::new::<crate::download::DownloadItem>(),
            settings.clone(),
        );
        let uri = "https://example.com/file.zip".parse::<url::Url>().unwrap();

        {
            // Keep the row queued during the assertion; reserve async shutdown
            // before closing the batch, so the test can prove queueing without
            // starting a real network transfer.
            let batch = manager.batch_guard();
            assert!(
                !handoff_should_confirm(true, Some(true), &uri, settings.auto_add_downloads()),
                "a public direct-file handoff skips confirmation when auto-add is enabled"
            );
            let captions = vec![crate::extension_server::Caption {
                url: "https://subs.example.com/file.en.vtt".to_string(),
                headers: Vec::new(),
                language: "en".to_string(),
                format: "vtt".to_string(),
                pairing_generation: 0,
            }];
            gtk4::glib::MainContext::default()
                .block_on(enqueue_direct_handoff(
                    &manager,
                    &uri,
                    None,
                    captions.clone(),
                ))
                .expect("direct handoff should enqueue");
            assert_eq!(manager.store().n_items(), 1);
            let item = manager
                .store()
                .item(0)
                .and_downcast::<crate::download::DownloadItem>()
                .expect("the handoff created a download row");
            assert_eq!(item.url(), uri.as_str());
            let queued_captions = item.handoff_captions();
            assert_eq!(queued_captions.len(), captions.len());
            let queued_caption = queued_captions.first().expect("queued caption");
            let expected_caption = captions.first().expect("expected caption");
            assert_eq!(queued_caption.url, expected_caption.url);
            assert_eq!(queued_caption.headers, expected_caption.headers);
            assert_eq!(queued_caption.language, expected_caption.language);
            assert_eq!(queued_caption.format, expected_caption.format);
            assert_eq!(item.status(), crate::download::DownloadStatus::Queued);
            assert!(manager.begin_async_shutdown());
            drop(batch);
        }

        let queued_outcome = crate::extension_server::HandoffOutcome::from(Routed::Queued);
        assert_eq!(
            crate::extension_server::handoff_outcome_response(&queued_outcome),
            (axum::http::StatusCode::OK, false),
            "the browser extension should be told the URL was accepted"
        );
        drop(manager);
        let _ = std::fs::remove_file(queue_file);
    }

    #[test]
    fn auto_add_disabled_keeps_direct_handoff_behind_confirmation() {
        let (settings, queue_file) = auto_add_test_settings(false, "disabled");
        let manager = DownloadManager::new(
            gio::ListStore::new::<crate::download::DownloadItem>(),
            settings.clone(),
        );
        let uri = "https://example.com/file.zip".parse::<url::Url>().unwrap();

        {
            let batch = manager.batch_guard();
            assert!(
                handoff_should_confirm(true, Some(true), &uri, settings.auto_add_downloads()),
                "without auto-add, the direct-file handoff must take the confirmation path"
            );
            assert_eq!(
                manager.store().n_items(),
                0,
                "a direct URL must not be queued before the user confirms"
            );

            // This is the confirmation dialog's acceptance route: once the
            // user approves, it invokes the same direct enqueue path as auto-add.
            gtk4::glib::MainContext::default()
                .block_on(enqueue_direct_handoff(&manager, &uri, None, Vec::new()))
                .expect("a confirmed direct handoff should enqueue");
            assert_eq!(manager.store().n_items(), 1);
            assert!(
                manager.begin_async_shutdown(),
                "gate starts before closing the test batch"
            );
            drop(batch);
        }
        drop(manager);
        let _ = std::fs::remove_file(queue_file);
    }

    #[test]
    fn system_handler_opens_take_the_untrusted_confirmation_path() {
        // handle_open_files routes magnet/http(s) opens through
        // dispatch_handoff with via_grab=true, so the policy below is
        // what a browser-launched magnet: link now faces.
        let magnet = "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3"
            .parse::<url::Url>()
            .unwrap();
        assert!(
            handoff_should_confirm(true, None, &magnet, false),
            "a magnet open confirms while auto-add is off"
        );
        let direct = "https://example.com/file.zip".parse::<url::Url>().unwrap();
        assert!(
            handoff_should_confirm(true, None, &direct, false),
            "a direct-file open confirms while auto-add is off"
        );
        let private = "http://192.168.1.1/file.zip".parse::<url::Url>().unwrap();
        assert!(
            handoff_should_confirm(true, None, &private, true),
            "a private open confirms even with auto-add on"
        );
    }

    #[test]
    fn auto_add_still_requires_confirmation_for_private_direct_handoffs() {
        let (settings, queue_file) = auto_add_test_settings(true, "private");
        let manager = DownloadManager::new(
            gio::ListStore::new::<crate::download::DownloadItem>(),
            settings.clone(),
        );
        let uri = "http://192.168.1.1/file.zip".parse::<url::Url>().unwrap();

        assert!(settings.auto_add_downloads());
        assert!(
            handoff_should_confirm(true, Some(true), &uri, settings.auto_add_downloads()),
            "auto-add must not bypass confirmation for a private-network target"
        );
        assert_eq!(
            manager.store().n_items(),
            0,
            "the private URL must not be queued by the automatic route"
        );
        drop(manager);
        let _ = std::fs::remove_file(queue_file);
    }

    #[test]
    fn open_requests_before_state_installation_are_retained_and_drained() {
        let pending = std::cell::RefCell::new(Vec::new());
        dispatch_open_files_or_defer(
            None,
            &pending,
            vec![gio::File::for_uri("grab://example.com/first.zip")],
        );
        dispatch_open_files_or_defer(
            None,
            &pending,
            vec![gio::File::for_uri("magnet:?xt=urn:btih:startup-intake")],
        );

        assert_eq!(pending.borrow().len(), 2);
        let drained = take_pending_open_files(&pending);
        assert_eq!(
            drained
                .iter()
                .map(|file| file.uri().to_string())
                .collect::<Vec<_>>(),
            vec![
                "grab://example.com/first.zip".to_string(),
                "magnet:?xt=urn:btih:startup-intake".to_string(),
            ]
        );
        assert!(pending.borrow().is_empty());
    }

    #[test]
    fn remote_torrent_url_detection() {
        let yes = [
            "https://example.com/ubuntu.torrent",
            "https://example.com/x/UBUNTU.TORRENT?a=1",
            "http://example.com:8080/a/b.torrent",
            "grab://example.com/x.torrent",
        ];
        for raw in yes {
            let normalized = normalize_grab_uri(raw);
            let uri = normalized.parse::<url::Url>().unwrap();
            assert!(is_remote_torrent_url(&uri), "input: {raw}");
        }
        let no = [
            "https://example.com/ubuntu.iso",
            "https://example.com/download?file=x.torrent",
            "https://example.com/torrent/x",
            "magnet:?xt=urn:btih:abc",
        ];
        for raw in no {
            let uri = raw.parse::<url::Url>().unwrap();
            assert!(!is_remote_torrent_url(&uri), "input: {raw}");
        }
    }

    #[test]
    fn queued_handoff_auth_expires_at_pairing_rotation() {
        assert!(handoff_authenticated_at_dispatch(true, 7, 7));
        assert!(
            !handoff_authenticated_at_dispatch(true, 7, 8),
            "a handoff validated before rotation must confirm again"
        );
        assert!(!handoff_authenticated_at_dispatch(false, 7, 7));
    }

    #[test]
    fn grab_uri_restores_https_scheme() {
        assert_eq!(
            normalize_grab_uri("grab://example.com/file.zip"),
            "https://example.com/file.zip"
        );
    }

    #[test]
    fn grab_uri_keeps_query_and_fragment() {
        assert_eq!(
            normalize_grab_uri("grab://example.com/watch?v=abc&t=42#frag"),
            "https://example.com/watch?v=abc&t=42#frag"
        );
    }

    #[test]
    fn grab_uri_keeps_port_and_path() {
        assert_eq!(
            normalize_grab_uri("grab://example.com:8080/a/b?x=1"),
            "https://example.com:8080/a/b?x=1"
        );
    }

    #[test]
    fn non_grab_uris_pass_through_unchanged() {
        for raw in [
            "https://example.com/file.zip",
            "http://example.com/file.zip",
            "magnet:?xt=urn:btih:abc",
            "file:///home/user/x.torrent",
            "not a uri at all",
        ] {
            assert_eq!(normalize_grab_uri(raw), raw, "input: {raw}");
        }
    }

    #[test]
    fn bare_grab_scheme_never_panics() {
        // Produces an unparseable URL that the open handler ignores.
        let out = normalize_grab_uri("grab://");
        assert!(out.parse::<url::Url>().is_err());
    }

    #[test]
    fn grab_uri_preserves_http_scheme() {
        // The original scheme is irretrievably lost if the extension strips
        // it: an http:// original must not silently become https://.
        assert_eq!(
            normalize_grab_uri("grab://http/example.com/file.zip"),
            "http://example.com/file.zip"
        );
    }

    #[test]
    fn grab_uri_preserves_https_scheme() {
        assert_eq!(
            normalize_grab_uri("grab://https/example.com/file.zip"),
            "https://example.com/file.zip"
        );
    }

    #[test]
    fn grab_uri_passes_magnet_through() {
        assert_eq!(
            normalize_grab_uri("grab://magnet:?xt=urn:btih:abc123"),
            "magnet:?xt=urn:btih:abc123"
        );
        // Scheme match is case-insensitive; the rest is untouched.
        assert_eq!(
            normalize_grab_uri("grab://MAGNET:?xt=urn:btih:abc123"),
            "magnet:?xt=urn:btih:abc123"
        );
    }

    #[test]
    fn grab_uri_unicode_prefix_never_panics() {
        // Byte index 7 splits the multi-byte 'é': must not panic, just miss
        // the magnet prefix and fall through to the https default.
        let out = normalize_grab_uri("grab://xxxxxx\u{e9}yyy");
        assert_eq!(out, "https://xxxxxx%C3%A9yyy");
    }

    #[test]
    fn remote_torrent_rejects_userinfo() {
        // grab: handoffs bypass the intake's normalization, so credentials
        // must be rejected here before they reach the HTTP client.
        for raw in [
            "https://user:pass@example.com/x.torrent",
            "https://:pass@example.com/x.torrent",
        ] {
            let uri = raw.parse::<url::Url>().unwrap();
            assert_eq!(
                check_remote_torrent_uri(&uri),
                Err(gettext("URLs with a username/password are not supported")),
                "input: {raw}"
            );
        }
        let ok = "https://example.com/x.torrent".parse::<url::Url>().unwrap();
        assert_eq!(check_remote_torrent_uri(&ok), Ok(()));
    }

    #[test]
    fn grab_handoff_confirm_matrix() {
        // These would enqueue on their own: the dialog must gate them.
        for raw in [
            "https://example.com/file.zip",
            "http://example.com/file.zip",
            "magnet:?xt=urn:btih:abc123",
            "https://example.com/x.torrent",
        ] {
            let uri = raw.parse::<url::Url>().unwrap();
            assert!(grab_handoff_needs_confirm(&uri), "input: {raw}");
        }
        // Video pages and stream manifests land on the New Download card,
        // whose Add button is already the user's confirmation.
        for raw in [
            "https://www.youtube.com/watch?v=x",
            "https://example.com/stream.m3u8",
            // Unlisted pages take the card too: it probes them with yt-dlp
            // exactly like a pasted URL, no per-site list involved.
            "https://example.com/room/some_stream",
            "https://example.com/get?id=123",
        ] {
            let uri = raw.parse::<url::Url>().unwrap();
            assert!(!grab_handoff_needs_confirm(&uri), "input: {raw}");
        }
    }

    /// Read one HTTP request's headers, then hand the socket back. Exiting
    /// with the request unread makes the kernel RST the connection, which
    /// would fail the fetch with "error sending request" instead of the
    /// intended outcome.
    fn read_request_headers(stream: &mut std::net::TcpStream) {
        use std::io::Read as _;
        let mut req = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    req.extend_from_slice(&buf[..n]);
                    if req.windows(4).any(|w| w == b"\r\n\r\n") {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }

    fn test_guarded_client(url: &str) -> crate::download_net::GuardedClient {
        crate::download_net::http_client_and_policy_for_manual_redirects(None, url)
            .expect("build test guarded client")
    }

    #[tokio::test]
    async fn torrent_fetch_returns_small_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::Write as _;
            let (mut stream, _) = listener.accept().unwrap();
            read_request_headers(&mut stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntiny"
            )
            .ok();
        });
        let out = fetch_remote_torrent_bytes_with_emulated(
            &test_guarded_client(&format!("http://{addr}/x.torrent")),
            reqwest::header::HeaderMap::new(),
            &format!("http://{addr}/x.torrent"),
            std::time::Duration::from_secs(30),
            None,
        )
        .await;
        assert_eq!(out, Ok(b"tiny".to_vec()));
    }

    #[tokio::test]
    async fn torrent_fetch_retries_forbidden_with_referer_only_emulation() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind torrent retry fixture");
        let address = listener.local_addr().expect("torrent fixture address");
        let server = tokio::spawn(async move {
            for (status, body) in [("403 Forbidden", Vec::new()), ("200 OK", b"tiny".to_vec())] {
                let (mut socket, _) = listener.accept().await.expect("accept torrent request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read torrent request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                if status == "200 OK" {
                    assert!(request.contains("referer: http://source.example.test/"));
                    assert!(
                        !request.contains("origin:"),
                        "plain .torrent retry must not send Origin: {request}"
                    );
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write torrent response");
                socket.write_all(&body).await.expect("write torrent body");
            }
        });

        let url = format!("http://{address}/source.torrent");
        let context = crate::referrer::RefererContext {
            source: "http://source.example.test/watch",
            target: &url,
        };
        let headers = crate::download_net::source_referer_headers(Some(context));
        let emulated =
            crate::download_emulation::EmulatedClient::new_navigation(None, None, Some(context))
                .expect("build navigation torrent retry client");
        let result = super::fetch_remote_torrent_bytes_with_emulated(
            &test_guarded_client(&url),
            headers,
            &url,
            std::time::Duration::from_secs(5),
            Some(&emulated),
        )
        .await;
        if result.is_err() {
            server.abort();
        } else {
            server.await.expect("both torrent requests served");
        }
        assert_eq!(result, Ok(b"tiny".to_vec()));
    }

    #[tokio::test]
    async fn torrent_fetch_times_out_on_tarpit() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let (mut stream, _) = listener.accept().unwrap();
            read_request_headers(&mut stream);
            // Headers consumed, then silence: the client's per-request
            // timeout must fire instead of hanging forever. The client
            // drops the connection when it times out, so read until EOF
            // instead of sleeping — the thread exits with the test
            // instead of lingering for the old 30s sleep.
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .ok();
            let mut buf = [0u8; 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        });
        let out = fetch_remote_torrent_bytes_with_emulated(
            &test_guarded_client(&format!("http://{addr}/x.torrent")),
            reqwest::header::HeaderMap::new(),
            &format!("http://{addr}/x.torrent"),
            std::time::Duration::from_millis(300),
            None,
        )
        .await;
        assert_eq!(out, Err(TorrentFetchError::TimedOut));
    }

    #[tokio::test]
    async fn torrent_fetch_times_out_when_body_stalls_after_headers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let (mut stream, _) = listener.accept().unwrap();
            read_request_headers(&mut stream);
            // Headers and a short body prefix arrive promptly; the response
            // then remains open without completing its declared body.
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\nx",
                )
                .unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .ok();
            let mut buf = [0u8; 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        });
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fetch_remote_torrent_bytes_with_emulated(
                &test_guarded_client(&format!("http://{addr}/x.torrent")),
                reqwest::header::HeaderMap::new(),
                &format!("http://{addr}/x.torrent"),
                std::time::Duration::from_millis(250),
                None,
            ),
        )
        .await
        .expect("the body read must finish within the test guard");
        assert_eq!(out, Err(TorrentFetchError::TimedOut));
    }

    #[tokio::test]
    async fn torrent_fetch_rejects_oversize_stream() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::Write as _;
            let (mut stream, _) = listener.accept().unwrap();
            read_request_headers(&mut stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 11534336\r\nConnection: close\r\n\r\n"
            )
            .ok();
            // 11 MiB of zeros; the client must bail at the 10 MiB cap.
            let zeros = [0u8; 65536];
            for _ in 0..176 {
                if stream.write_all(&zeros).is_err() {
                    break;
                }
            }
        });
        let out = fetch_remote_torrent_bytes_with_emulated(
            &test_guarded_client(&format!("http://{addr}/x.torrent")),
            reqwest::header::HeaderMap::new(),
            &format!("http://{addr}/x.torrent"),
            std::time::Duration::from_secs(30),
            None,
        )
        .await;
        assert_eq!(out, Err(TorrentFetchError::TooLarge));
    }

    /// Every metainfo `<release version="...">` entry, in file order.
    fn metainfo_release_versions(xml: &str) -> Vec<String> {
        let marker = "<release version=\"";
        let mut out = Vec::new();
        let mut rest = xml;
        while let Some(start) = rest.find(marker) {
            rest = &rest[start + marker.len()..];
            let end = rest.find('"').expect("release version closes");
            out.push(rest[..end].to_string());
            rest = &rest[end..];
        }
        assert!(!out.is_empty(), "metainfo has releases");
        out
    }

    /// One dot-separated prerelease identifier, ordered per semver: numeric
    /// identifiers compare by value and sort below alphanumeric ones, so
    /// `beta.10` outranks `beta.2` (a whole-string comparison gets this
    /// wrong: `'1' < '2'`).
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum PreId {
        Num(u64),
        Str(String),
    }

    /// Version tuple for comparison (numeric parts, stable flag, prerelease
    /// identifiers last).
    fn version_key(v: &str) -> (u32, u32, u32, bool, Vec<PreId>) {
        // AppStream uses '~' for prereleases (5.6.7~beta.3 < 5.6.7); Cargo uses '-'.
        let (core, suffix) = match v.split_once(['-', '+', '~']) {
            Some((c, s)) => (c, s),
            None => (v, ""),
        };
        let mut parts = core.split('.').map(|p| p.parse().unwrap_or(0));
        // A stable release outranks its own pre-releases: without the flag,
        // `4.4.0` and `4.4.0-beta.1` tie and `max_by_key` keeps the beta,
        // so beta history alongside a stable entry would fail the test below.
        // The identifiers break ties between pre-releases of the same core
        // (`4.4.4-beta.2` outranks `4.4.4-beta.1`); without them the older
        // beta wins the tie and the test below fails.
        let stable = suffix.is_empty();
        // `stable` already outranks any prerelease at the tuple level, and a
        // stable-vs-stable comparison never consults the identifiers, so the
        // empty suffix keeps its single empty identifier with no effect.
        let pre = suffix
            .split('.')
            .map(|id| {
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    PreId::Num(id.parse().unwrap_or(u64::MAX))
                } else {
                    PreId::Str(id.to_owned())
                }
            })
            .collect();
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            stable,
            pre,
        )
    }

    #[test]
    fn appstream_release_version_uses_tilde_for_prereleases_only() {
        assert_eq!(appstream_release_version("6.3.0-beta.1"), "6.3.0~beta.1");
        assert_eq!(appstream_release_version("6.3.0-alpha.2"), "6.3.0~alpha.2");
        assert_eq!(appstream_release_version("6.3.0-rc.3"), "6.3.0~rc.3");
        assert_eq!(appstream_release_version("6.2.2"), "6.2.2");
    }

    /// The About dialog (`from_appdata`) shows the newest metainfo release as
    /// the app version: a Cargo bump without a matching entry ships a stale one.
    #[test]
    fn metainfo_newest_release_matches_package_version() {
        let xml = include_str!("../data/io.github.linuxuser67.Grab.metainfo.xml.in");
        let newest = metainfo_release_versions(xml)
            .iter()
            .max_by_key(|v| version_key(v))
            .expect("at least one release")
            .clone();
        // Use the same AppStream spelling as the About dialog's release-note lookup.
        assert_eq!(newest, appstream_release_version(env!("CARGO_PKG_VERSION")));
    }

    /// The newest entry must also be first: `from_appdata` reads the leading
    /// `<release>`, so an out-of-order file shows the wrong version.
    #[test]
    fn metainfo_lists_newest_release_first() {
        let xml = include_str!("../data/io.github.linuxuser67.Grab.metainfo.xml.in");
        let versions = metainfo_release_versions(xml);
        // Normalize AppStream's '~' to Cargo's '-'.
        assert_eq!(
            versions.first().map(|s| s.replace('~', "-")).as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    /// Prerelease identifiers compare per semver: numeric ones by value, and
    /// below alphanumeric ones. A whole-string suffix comparison orders
    /// `beta.10` below `beta.2` (`'1' < '2'`).
    #[test]
    fn version_key_orders_prerelease_identifiers_numerically() {
        assert!(version_key("4.4.4-beta.10") > version_key("4.4.4-beta.2"));
        assert!(version_key("4.4.4-beta.2") > version_key("4.4.4-beta.1"));
        assert!(version_key("0.2.1-alpha.13") > version_key("0.2.1-alpha.5"));
        assert!(version_key("4.4.4") > version_key("4.4.4-beta.99"));
        assert!(version_key("4.4.4-beta.1") > version_key("4.4.3"));
        assert!(version_key("4.4.4-beta.1") < version_key("4.4.4-beta.1.1"));
    }

    #[test]
    fn handoff_should_confirm_respects_auto_add() {
        // Direct file via grab: needs confirm by default...
        let direct = "https://example.com/file.zip".parse::<url::Url>().unwrap();
        assert!(handoff_should_confirm(true, None, &direct, false));
        // ...but auto-add skips the dialog.
        // Mutation: drop the `!auto_add` → this assertion fails.
        assert!(!handoff_should_confirm(true, None, &direct, true));
        // Non-grab handoffs never confirm (not extension-driven).
        assert!(!handoff_should_confirm(false, None, &direct, false));
        // Video pages go to the card (its Add button is the confirmation).
        let video = "https://example.com/watch?v=1".parse::<url::Url>().unwrap();
        assert!(!handoff_should_confirm(true, None, &video, false));
    }

    #[test]
    fn handoff_approval_expires_at_the_deadline() {
        let now = std::time::Instant::now();
        assert!(!super::handoff_approval_expired(None));
        assert!(!super::handoff_approval_expired(Some(
            now + std::time::Duration::from_secs(1)
        )));
        assert!(super::handoff_approval_expired(Some(now)));
        assert!(super::handoff_approval_expired(Some(
            now - std::time::Duration::from_secs(1)
        )));
    }

    #[test]
    fn unpaired_extension_direct_handoff_always_confirms() {
        // Auto-add cannot silently queue an unauthenticated extension POST.
        let direct = "https://example.com/file.zip".parse::<url::Url>().unwrap();
        assert!(handoff_should_confirm(true, Some(false), &direct, true));
        assert!(handoff_should_confirm(true, Some(false), &direct, false));
        // A paired extension keeps the auto-add shortcut.
        assert!(!handoff_should_confirm(true, Some(true), &direct, true));
        // Card URLs already require the card's own Add button.
        let video = "https://example.com/watch?v=1".parse::<url::Url>().unwrap();
        assert!(!handoff_should_confirm(true, Some(false), &video, true));
        // A magnet has no card, so an unpaired caller must confirm it too.
        let magnet = "magnet:?xt=urn:btih:da39a3ee5e6b4b0d3255bfef95601890afd80709"
            .parse::<url::Url>()
            .unwrap();
        assert!(handoff_should_confirm(true, Some(false), &magnet, true));
    }

    #[test]
    fn handoff_private_host_always_confirms() {
        // A grab: link at the LAN always asks, even with auto-add on:
        // any web page can fire grab: links.
        // Mutation: drop the `private ||` → these assertions fail.
        for raw in [
            "http://192.168.1.1/file.zip",
            "http://10.0.0.9:8080/file.zip",
            "http://localhost/file.zip",
            "http://printer.local/file.zip",
            "http://[::1]/file.zip",
        ] {
            let uri = raw.parse::<url::Url>().unwrap();
            assert!(
                handoff_should_confirm(true, None, &uri, true),
                "input: {raw}"
            );
        }
        // Public hosts keep the old behavior: auto-add skips the dialog.
        let public = "https://example.com/file.zip".parse::<url::Url>().unwrap();
        assert!(!handoff_should_confirm(true, None, &public, true));
        // Magnets have no host: unchanged.
        let magnet = "magnet:?xt=urn:btih:da39a3ee5e6b4b0d3255bfef95601890afd80709"
            .parse::<url::Url>()
            .unwrap();
        assert!(handoff_should_confirm(true, None, &magnet, false));
        assert!(!handoff_should_confirm(true, None, &magnet, true));
    }
}
