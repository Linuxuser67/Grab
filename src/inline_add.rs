//! Inline New Download card: the whole add flow (link probing, the media
//! format selector, the playlist and torrent pickers) as a card pinned under
//! the header instead of a standalone dialog.
//!
//! The header `+` button (and the empty-state button, the `add-download`
//! action, and application-open URLs) reveal one card at the top of the main
//! window; the queue stays usable underneath. The card holds an
//! [`adw::NavigationView`]: the form page plus right-sliding playlist and
//! multi-file torrent picker pages (the gallery picker page is built in
//! inline_gallery.rs). Cancel, Escape, or a successful enqueue
//! collapses the card and resets the form, so reopening always starts fresh.
//!
//! Intake behavior is unchanged from the old dialog: probing with generation
//! freshness and twin suppression, the unlisted-URL and direct-file
//! fallbacks, the Drive fallback, clipboard prefill, probe cancellation on
//! close, preferred-quality preselection, and the select-all/none pickers.
//! By default, pasting or typing only syncs the form; lookup starts on Add
//! Download (or Enter). When auto-add is enabled, complete URLs are looked
//! up after an 800 ms quiet period before the download is submitted.

use crate::download::DownloadManager;
use crate::download_row::DownloadItem;
use crate::gallery_grid::GalleryGrid;
use crate::picker_context::PickerContext;
use crate::window_rows::{
    apply_scheduled_at, default_name_for, picker_enter_confirms, picker_header,
    selection_action_bar,
};
use adw::prelude::*;
use gettextrs::{gettext, ngettext};
use glib::object::Cast;
use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Default)]
struct PublicHostLeaseScope {
    generation: u64,
    hosts: Option<crate::download_net::PublicResolutionSet>,
}

impl PublicHostLeaseScope {
    fn activate(&mut self) {
        if self.hosts.is_none() {
            self.generation = self.generation.wrapping_add(1);
            self.hosts = Some(crate::download_net::PublicResolutionSet::default());
        }
    }

    fn close(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        drop(self.hosts.take());
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation && self.hosts.is_some()
    }

    /// Create a typed guard for requests that outlive the card.
    fn lease_guard(&self) -> crate::download_net::PublicResolutionLeaseGuard {
        self.hosts
            .as_ref()
            .map(crate::download_net::PublicResolutionSet::lease_guard)
            .unwrap_or_default()
    }
}

type PublicHostLeases = Rc<RefCell<PublicHostLeaseScope>>;

const PLAYLIST_FORMAT_PICKER_CLASS: &str = "grab-playlist-format-picker";

/// Card-owned lifetime for a playlist picker: selected children retain the
/// card's guarded-host scope until queue rows take over their own references.
#[derive(Clone)]
struct PlaylistPickerOwner {
    close_card: Rc<dyn Fn()>,
    public_host_leases: PublicHostLeases,
    generation: u64,
    referer: Option<String>,
    quality: String,
    audio_only: bool,
    login: Option<crate::download_auth::LoginCredentials>,
    login_remember: bool,
}

/// Tokio detaches a task when its JoinHandle is dropped. Own the abort handle
/// as well, so aborting the enclosing GLib lookup doesn't leave dual probes
/// running (and holding child processes) for a URL the user has already changed.
struct AbortTaskOnDrop(tokio::task::AbortHandle);

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Own one torrent-picker flow at a time. The file dialog is asynchronous, so
/// a second click can otherwise start another parse before the first enqueue.
struct TorrentPickerGuard(Rc<Cell<bool>>);

impl TorrentPickerGuard {
    fn acquire(in_flight: &Rc<Cell<bool>>) -> Option<Self> {
        if in_flight.replace(true) {
            None
        } else {
            Some(Self(Rc::clone(in_flight)))
        }
    }
}

impl Drop for TorrentPickerGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Where a submit came from: Enter, the Add button or tick icon, or auto-add.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubmitSource {
    /// Enter in the URL entry, or its embedded lookup icon.
    Enter,
    /// The URL row's primary action: Queue all for collections, Add for singles.
    Button,
    /// The explicit Select files button.
    SelectFiles,
    /// The debounced submit that auto-add fires after a lookup.
    Auto,
}

const fn playlist_queue_all_for_submit(source: SubmitSource) -> bool {
    matches!(source, SubmitSource::Button)
}

impl SubmitSource {
    const fn automatically_enqueues_manifest(self) -> bool {
        matches!(self, Self::Auto)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MagnetResolutionAction {
    OpenPicker,
    QueueAll,
}

fn magnet_resolution_action(source: SubmitSource, file_count: usize) -> MagnetResolutionAction {
    if matches!(source, SubmitSource::SelectFiles)
        || (file_count > 1 && !matches!(source, SubmitSource::Button))
    {
        MagnetResolutionAction::OpenPicker
    } else {
        MagnetResolutionAction::QueueAll
    }
}

/// Multi-file torrent picker opener: file name, raw bytes, parsed entries.
type TorrentPickerOpener = Rc<dyn Fn(String, Vec<u8>, Vec<crate::torrent::TorrentFileEntry>)>;

#[derive(Clone)]
enum TorrentPickerSource {
    File { bytes: Vec<u8> },
    Magnet { url: String },
}

/// Resolved torrent payload shown by the picker.
struct TorrentPickerSelection {
    file_name: String,
    source: TorrentPickerSource,
    entries: Vec<crate::torrent::TorrentFileEntry>,
}

/// Lowercase hex SHA-256 of a pasted link: what the "paste once" check stores
/// instead of the link (dconf is plain text and often synced or backed up).
fn paste_fingerprint(url: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(url.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A queued handoff keeps its URL, source page and caption candidates together.
type PendingUrl = (
    String,
    Option<String>,
    Vec<crate::extension_server::Caption>,
    Option<crate::extension_server::ManifestHint>,
);

/// Normalize a handoff URL once, as it enters the pending queue. The drain
/// writes this exact string into the entry, so the comparison after the idle
/// never has to re-normalize (or trim) the queued side.
fn queued_handoff_url(raw: &str) -> Option<String> {
    crate::download::normalize_url(raw.trim()).ok()
}

/// Starts the next queued link once the finished lookup's marker is cleared.
/// The start is deferred to an idle callback so it never re-enters the task
/// that is still unwinding, and it is skipped while a ready preview or picker
/// waits on the user, or while the card is closed (the queued links stay
/// queued instead of replacing it).
struct DrainPending {
    probe: Rc<RefCell<ProbeState>>,
    manifest: Rc<RefCell<Option<crate::manifest_intake::ManifestLookup>>>,
    pending: Rc<RefCell<VecDeque<PendingUrl>>>,
    open_state: Rc<OpenState>,
    start: Rc<dyn Fn(PendingUrl)>,
}

/// Pop the next queued handoff only while the card is open and the probe
/// pipeline is idle. Closing resets the probe state, so "not busy" alone would
/// let a URL queued while busy start (and auto-enqueue) after dismissal, with
/// no card to show it in.
fn take_next_pending(
    pending: &RefCell<VecDeque<PendingUrl>>,
    busy: bool,
    card_open: bool,
) -> Option<PendingUrl> {
    if busy || !card_open {
        return None;
    }
    pending.borrow_mut().pop_front()
}

/// The drained handoff is written into the entry and activated one idle later.
/// Queued URLs are normalized once by [`queued_handoff_url`], so the entry
/// holds exactly the queued text unless it moved on meanwhile (the card
/// closed, or a newer handoff was opened): activating would no-op or submit
/// the wrong URL, so put the popped handoff back at the front of the queue.
fn activate_drained_handoff(
    pending: &RefCell<VecDeque<PendingUrl>>,
    entry_text: &str,
    popped: PendingUrl,
) -> bool {
    if entry_text.trim() == popped.0 {
        return true;
    }
    pending.borrow_mut().push_front(popped);
    false
}

impl Drop for DrainPending {
    fn drop(&mut self) {
        if self.pending.borrow().is_empty() {
            return;
        }
        let (probe, manifest, pending, open_state, start) = (
            Rc::clone(&self.probe),
            Rc::clone(&self.manifest),
            Rc::clone(&self.pending),
            Rc::clone(&self.open_state),
            Rc::clone(&self.start),
        );
        glib::idle_add_local_once(move || {
            let busy = {
                let st = probe.borrow();
                st.inflight.is_some() || st.info.is_some() || manifest.borrow().is_some()
            };
            let next = take_next_pending(&pending, busy, open_state.is_open());
            if let Some(next) = next {
                start(next);
            }
        });
    }
}

/// Owns the in-flight probe marker: every exit clears it for the owning
/// generation, so a stale kick's marker never suppresses a re-kick.
struct InflightGuard {
    probe: Rc<RefCell<ProbeState>>,
    my: u64,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.probe.borrow_mut().finish(self.my);
    }
}

/// Pure resolve state for the video probe pipeline: generation counter,
/// in-flight marker, and the last resolved request (URL plus probe result,
/// tagged with the generation that produced it). GTK-free, so it unit-tests
/// without a display; shared behind one `Rc<RefCell<_>>`.
#[derive(Default)]
pub(crate) struct ProbeState {
    generation: u64,
    inflight: Option<(String, u64, bool)>,
    last_ok: String,
    /// Generation that produced `info`: a result from a superseded lookup
    /// stays on screen but is never submitted under the newer request.
    info_generation: u64,
    info: Option<crate::video::ProbeResult>,
}

impl ProbeState {
    /// Start a resolve for `url`: returns the new generation, or `None`
    /// when a probe is already in flight (the user must wait for the
    /// current lookup to finish before starting a new one).
    fn kick(&mut self, url: String, probe_unlisted: bool) -> Option<u64> {
        if inflight_suppresses(&self.inflight, &url, self.generation, probe_unlisted) {
            return None;
        }
        let my = self.generation + 1;
        self.generation = my;
        self.inflight = Some((url, my, probe_unlisted));
        Some(my)
    }

    /// Twin check without starting: is a resolve already running?
    fn is_inflight(&self, url: &str, probe_unlisted: bool) -> bool {
        inflight_suppresses(&self.inflight, url, self.generation, probe_unlisted)
    }

    /// Record a completed resolve under the request that owns it. The
    /// generation travels with the result, so a later kick can never mistake
    /// it for its own (even when the URL is unchanged).
    fn set_info(&mut self, my: u64, url: String, info: crate::video::ProbeResult) {
        self.info_generation = my;
        self.last_ok = url;
        self.info = Some(info);
    }

    /// The resolved preview only when it belongs to the current request:
    /// same URL and same generation. A newer kick makes an older completion
    /// stale even for the same URL.
    fn fresh_info(&self, url: &str) -> Option<crate::video::ProbeResult> {
        if self.info_generation != self.generation || self.last_ok != url {
            return None;
        }
        self.info.clone()
    }

    /// Clear the in-flight marker when it belongs to `my` generation; a
    /// stale generation leaves a newer kick's marker alone.
    fn finish(&mut self, my: u64) {
        if self
            .inflight
            .as_ref()
            .is_some_and(|(_, g, _)| *g == self.generation && *g == my)
        {
            self.inflight = None;
        }
    }

    /// Bump the generation so in-flight resolves go stale.
    fn bump_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    /// Collapse/close: cancel in-flight work and drop all probe state, so a
    /// non-video add after a video leaves no dead probe state behind.
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.inflight = None;
        self.last_ok.clear();
        self.info_generation = self.generation;
        self.info = None;
    }
}

/// Suppression: a probe is already in flight for the current generation. Any
/// new kick (same URL, different URL, or different probe mode) must wait —
/// a second probe would race the shared ProbeState and Add could grab the
/// first probe's title. A stale marker (older generation) never suppresses.
fn inflight_suppresses(
    marker: &Option<(String, u64, bool)>,
    _url: &str,
    generation: u64,
    _probe_unlisted: bool,
) -> bool {
    marker.as_ref().is_some_and(|(_, g, _)| *g == generation)
}

/// Item-count label for a probed collection, kind-aware ("3 stories"). The
/// playlist picker reuses the count label; the error stays a plain caption.
pub(crate) fn playlist_count_label(kind: crate::media_types::PlaylistKind, count: usize) -> String {
    let template = match kind {
        crate::media_types::PlaylistKind::Stories => {
            ngettext("{} story", "{} stories", count as u32)
        }
        crate::media_types::PlaylistKind::Highlights => {
            ngettext("{} highlight", "{} highlights", count as u32)
        }
        crate::media_types::PlaylistKind::Playlist => ngettext("{} item", "{} items", count as u32),
    };
    template.replace("{}", &count.to_string())
}

/// Collection-row count label for a gallery: total, plus the image/video
/// split when the gallery mixes both. Unknown extensions count in the total.
fn gallery_count_label(items: &[crate::gallery_probe::GalleryItem]) -> String {
    let total = items.len();
    if total >= crate::gallery_probe::GALLERY_PREVIEW_ITEM_LIMIT {
        return ngettext("At least {} file", "At least {} files", total as u32)
            .replace("{}", &total.to_string());
    }
    let mut images = 0usize;
    let mut videos = 0usize;
    for item in items {
        match crate::gallery_probe::GalleryContent::from_extension(&item.extension) {
            crate::gallery_probe::GalleryContent::Image => images += 1,
            crate::gallery_probe::GalleryContent::Video => videos += 1,
            crate::gallery_probe::GalleryContent::Unknown => {}
        }
    }
    let files = ngettext("{} file", "{} files", total as u32).replace("{}", &total.to_string());
    if images == 0 || videos == 0 {
        return files;
    }
    let images =
        ngettext("{} image", "{} images", images as u32).replace("{}", &images.to_string());
    let videos =
        ngettext("{} video", "{} videos", videos as u32).replace("{}", &videos.to_string());
    format!("{files} · {images} · {videos}")
}

/// Seconds as M:SS / H:MM:SS. Test-only since subtitles were dropped from
/// playlist rows (window_tests keeps the formatting pinned).
#[cfg(test)]
pub(crate) fn fmt_item_duration(secs: i64) -> String {
    let secs = secs.max(0) as u64;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// One media-format option: an exact pinnable format from the probe, the
/// Automatic row (the global preference, no pin) when nothing is pinnable,
/// or the Audio only row (no pin, audio-only download).
#[derive(Clone)]
pub(crate) struct FormatOption {
    /// Row title: the pin label ("1080p"), "Automatic", or "Audio only".
    label: String,
    /// Resolved yt-dlp format id; `None` for the Automatic and Audio only rows.
    format_id: Option<String>,
    /// True for the Audio only row.
    audio_only: bool,
}

/// Data returned by the backend lookup. It deliberately contains no GTK types:
/// build_add_card owns all presentation and state transitions.
struct VideoLookupResult {
    probe_json_key: crate::download::ProbeJsonKey,
    ytdlp_result: Result<
        (crate::video::ProbeResult, Option<serde_json::Value>),
        crate::video_tools::VideoError,
    >,
    gallery_error: Option<String>,
    native_fallback_reason: Option<String>,
}

enum MediaLookupOutcome {
    Manifest(Box<crate::manifest_intake::ManifestLookup>),
    DirectFile(String),
    Gallery(Vec<crate::gallery_probe::GalleryItem>),
    Video(Box<VideoLookupResult>),
}

enum MediaLookupFailure {
    MissingTools(String),
    Failed(String),
}

/// Direct media URLs and YouTube URLs do not need gallery-dl for routing.
/// Other pages retain dual probing so gallery collections stay discoverable.
fn needs_gallery_probe(url: &str) -> bool {
    !crate::gallery_probe::url_is_direct_media(url) && !crate::video_tools::is_youtube_url(url)
}

/// A video page always probes. Other HTTP(S) links probe only on an explicit
/// unlisted kick (Add/Enter/Retry) or the opt-in auto-add kick.
fn should_probe_url(url: &str, probe_unlisted: bool) -> bool {
    crate::video::is_video_page(url) || (probe_unlisted && crate::video::is_http_url(url))
}

const AUTO_ADD_LOOKUP_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(800);

/// Host whose public-resolution lease an auto-add lookup must hold before
/// it may probe, or `None` when no lease is needed (magnets and hosts the
/// lexical check already rejects). The lexical public-host check alone
/// cannot stop a public name resolving to loopback/LAN addresses; the
/// lease registers the host for GuardedResolver public-only filtering.
fn auto_add_lease_host(url: &str) -> Option<String> {
    if url.starts_with("magnet:?") {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    (host.contains('.') && crate::download_net::is_public_destination_host(host))
        .then(|| host.to_string())
}

/// Acquire and retain the auto-add host lease in the card's lease scope.
/// `false` refuses the auto-add lookup (manual Enter still works).
fn auto_add_lease(step: &VideoStep, url: &str) -> bool {
    let Some(host) = auto_add_lease_host(url) else {
        return true;
    };
    let Some(lease) = crate::download_net::acquire_public_resolution(&host) else {
        tracing::warn!(
            url_host = %host,
            "auto-add lookup refused: public-resolution lease unavailable"
        );
        return false;
    };
    let mut scope = step.public_host_leases.borrow_mut();
    scope.activate();
    if let Some(hosts) = scope.hosts.as_mut()
        && !hosts.contains(&host)
    {
        if hosts.len() >= crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION {
            // Drop the just-acquired lease with the refused return.
            return false;
        }
        hosts.insert(host, lease);
    }
    true
}

/// Only complete URLs are eligible for the auto-add debounce; partial input
/// and disabled auto-add never start a lookup as the user types.
fn should_auto_add_lookup(auto_add_enabled: bool, url: &str) -> bool {
    if !auto_add_enabled {
        return false;
    }
    if url.starts_with("magnet:?") {
        return true;
    }
    url::Url::parse(url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some_and(|host| {
                host.contains('.') && crate::download_net::is_public_destination_host(host)
            })
    })
}

/// A manifest URL must never be queued as a raw file when extraction fails.
///
/// A `.txt` endpoint is only an HLS guess unless a browser handoff
/// authenticated the hint, so a plain text response there stays downloadable.
fn plain_fallback_allowed(url: &str, authenticated_manifest_hint: bool) -> bool {
    if crate::video::is_video_page(url) || crate::video::is_stream_manifest_url(url) {
        return false;
    }
    if !crate::manifest_intake::supports(url) {
        return true;
    }
    !authenticated_manifest_hint && crate::manifest_intake::is_text_hls_endpoint_url(url)
}

/// Reuse a native manifest preview on submit when its protocol identity
/// came from a verified response MIME rather than the URL or browser handoff.
fn should_use_native_manifest_preview(
    raw_url: &str,
    preview_url: Option<&str>,
    content_type_identified: bool,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> bool {
    crate::manifest_intake::supports_with_hint(raw_url, manifest_hint)
        || (content_type_identified && preview_url == Some(raw_url))
}

fn append_native_fallback_reason(message: &str, native_reason: Option<&str>) -> String {
    match native_reason.filter(|reason| !reason.is_empty()) {
        Some(reason) => format!(
            "{message}\n\n{}: {reason}",
            gettext("Native HLS/DASH fallback")
        ),
        None => message.to_string(),
    }
}

/// Resolve media metadata by racing native HLS/DASH intake against extractor probes.
///
/// Dropping this future cancels native I/O and drops the extractor future; its
/// abort-on-drop guard terminates any active dual-probe subprocesses.
async fn lookup_media(
    url: String,
    browser: String,
    newest_first: bool,
    proxy: Option<crate::net_types::ResolvedProxy>,
    referer: Option<String>,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
    login: Option<crate::download_auth::LoginCredentials>,
) -> Result<MediaLookupOutcome, MediaLookupFailure> {
    let started = std::time::Instant::now();
    let host = crate::video_probe::page_host(&url);
    let result = lookup_media_inner(
        url,
        browser,
        newest_first,
        proxy,
        referer,
        manifest_hint,
        login,
    )
    .await;
    tracing::info!(
        url_host = %host,
        total_ms = started.elapsed().as_millis() as u64,
        result = match &result {
            Ok(MediaLookupOutcome::Manifest(..)) => "manifest",
            Ok(MediaLookupOutcome::DirectFile(_)) => "direct_file",
            Ok(MediaLookupOutcome::Gallery(_)) => "gallery",
            Ok(MediaLookupOutcome::Video(_)) => "video",
            Err(_) => "error",
        },
        lookup_winner = match &result {
            Ok(MediaLookupOutcome::Manifest(..) | MediaLookupOutcome::DirectFile(_)) => "native",
            Ok(_) => "extractors",
            Err(_) => "none",
        },
        "media lookup timing"
    );
    result
}

/// Outcome of racing native manifest intake against the established extractor path.
enum NativePriorityOutcome<M, T> {
    Native {
        manifest: M,
        native_ms: u64,
        extractor_future_dropped: bool,
    },
    Fallback {
        native_error: String,
        native_ms: u64,
        extractor_result: T,
    },
}

enum FirstLookupCompletion<M, T> {
    Native {
        result: Result<M, String>,
        native_ms: u64,
    },
    Extractors(T),
}

/// Race native intake against all extractor work while preserving native priority.
///
/// If the extractor path completes first, retain its result until native intake
/// finishes: a valid native plan must still win. When native wins, dropping the
/// extractor future triggers its abort-on-drop guard for any active subprocesses.
async fn prefer_native_manifest<M, N, E>(
    native_future: N,
    extractor_future: E,
) -> NativePriorityOutcome<M, E::Output>
where
    N: std::future::Future<Output = (Result<M, String>, u64)>,
    E: std::future::Future,
{
    tokio::pin!(native_future);
    tokio::pin!(extractor_future);

    // Native is deliberately first: if both futures are ready in the same poll,
    // a valid native plan must take precedence.
    let first_completion = tokio::select! {
        biased;

        (result, native_ms) = &mut native_future => FirstLookupCompletion::Native {
            result,
            native_ms,
        },

        extractor_result = &mut extractor_future => {
            FirstLookupCompletion::Extractors(extractor_result)
        }
    };

    match first_completion {
        FirstLookupCompletion::Native {
            result: Ok(manifest),
            native_ms,
        } => NativePriorityOutcome::Native {
            manifest,
            native_ms,
            extractor_future_dropped: true,
        },
        FirstLookupCompletion::Native {
            result: Err(native_error),
            native_ms,
        } => NativePriorityOutcome::Fallback {
            native_error,
            native_ms,
            extractor_result: extractor_future.await,
        },
        FirstLookupCompletion::Extractors(extractor_result) => {
            let (native_result, native_ms) = native_future.await;
            match native_result {
                Ok(manifest) => NativePriorityOutcome::Native {
                    manifest,
                    native_ms,
                    extractor_future_dropped: false,
                },
                Err(native_error) => NativePriorityOutcome::Fallback {
                    native_error,
                    native_ms,
                    extractor_result,
                },
            }
        }
    }
}

/// Preserve the native-intake diagnostic when the existing extractor path fails.
fn attach_native_fallback_reason(
    result: Result<MediaLookupOutcome, MediaLookupFailure>,
    native_error: String,
) -> Result<MediaLookupOutcome, MediaLookupFailure> {
    match result {
        Ok(MediaLookupOutcome::Video(mut video)) => {
            video.native_fallback_reason = Some(native_error);
            Ok(MediaLookupOutcome::Video(video))
        }
        Err(MediaLookupFailure::MissingTools(message)) => Err(MediaLookupFailure::MissingTools(
            append_native_fallback_reason(&message, Some(native_error.as_str())),
        )),
        Err(MediaLookupFailure::Failed(message)) => Err(MediaLookupFailure::Failed(
            append_native_fallback_reason(&message, Some(native_error.as_str())),
        )),
        other => other,
    }
}

enum OpaqueLookupDecision {
    DirectFile(String),
    Manifest(crate::extension_server::ManifestHint),
    Extractors(Result<MediaLookupOutcome, MediaLookupFailure>),
}

/// Race the direct-resource header probe against the established extractors.
///
/// A positive direct-file or manifest MIME result wins. MIME results are only
/// protocol candidates; the caller must still validate the manifest body.
async fn arbitrate_opaque_resource_lookup(
    direct_future: impl std::future::Future<
        Output = crate::direct_resource_intake::DirectResourceOutcome,
    >,
    extractor_future: impl std::future::Future<Output = Result<MediaLookupOutcome, MediaLookupFailure>>,
) -> OpaqueLookupDecision {
    use crate::direct_resource_intake::DirectResourceOutcome;

    tokio::pin!(direct_future);
    tokio::pin!(extractor_future);

    tokio::select! {
        direct = &mut direct_future => match direct {
            DirectResourceOutcome::DirectFile(content_type) => {
                OpaqueLookupDecision::DirectFile(content_type)
            },
            DirectResourceOutcome::Manifest(kind) => OpaqueLookupDecision::Manifest(kind),
            DirectResourceOutcome::Unknown => {
                OpaqueLookupDecision::Extractors(extractor_future.await)
            }
        },
        extractor_result = &mut extractor_future => {
            if matches!(extractor_result, Ok(MediaLookupOutcome::Gallery(_))) {
                // A definitive gallery result does not need a direct-resource
                // probe.
                OpaqueLookupDecision::Extractors(extractor_result)
            } else if matches!(&extractor_result, Ok(MediaLookupOutcome::Video(_))) {
                // Keep native MIME identification first when the probe is
                // already close, but do not hold a successful extractor result
                // for the entire three-second probe budget.
                match tokio::time::timeout(
                    std::time::Duration::from_millis(250),
                    &mut direct_future,
                )
                .await
                {
                    Ok(crate::direct_resource_intake::DirectResourceOutcome::DirectFile(content_type)) => {
                        OpaqueLookupDecision::DirectFile(content_type)
                    }
                    Ok(crate::direct_resource_intake::DirectResourceOutcome::Manifest(kind)) => {
                        OpaqueLookupDecision::Manifest(kind)
                    }
                    Ok(crate::direct_resource_intake::DirectResourceOutcome::Unknown) | Err(_) => {
                        OpaqueLookupDecision::Extractors(extractor_result)
                    }
                }
            } else {
                // An extractor failure is not enough evidence to prefer the
                // page URL. Give the bounded direct probe its full opportunity
                // to identify a direct file or native manifest.
                match direct_future.await {
                    DirectResourceOutcome::DirectFile(content_type) => {
                        OpaqueLookupDecision::DirectFile(content_type)
                    },
                    DirectResourceOutcome::Manifest(kind) => OpaqueLookupDecision::Manifest(kind),
                    DirectResourceOutcome::Unknown => {
                        OpaqueLookupDecision::Extractors(extractor_result)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod opaque_resource_arbitration_tests {
    use super::{
        MediaLookupFailure, MediaLookupOutcome, OpaqueLookupDecision, VideoLookupResult,
        arbitrate_opaque_resource_lookup,
    };
    use crate::direct_resource_intake::DirectResourceOutcome;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn pending_direct_probe(
        dropped: Arc<AtomicBool>,
    ) -> impl std::future::Future<Output = DirectResourceOutcome> {
        let drop_flag = DropFlag(dropped);
        async move {
            let _drop_flag = drop_flag;
            std::future::pending::<DirectResourceOutcome>().await
        }
    }

    #[tokio::test]
    async fn definitive_extractor_success_drops_the_losing_probe() {
        let dropped = Arc::new(AtomicBool::new(false));
        let result =
            arbitrate_opaque_resource_lookup(pending_direct_probe(dropped.clone()), async {
                Ok(MediaLookupOutcome::Gallery(Vec::new()))
            })
            .await;

        assert!(matches!(
            result,
            OpaqueLookupDecision::Extractors(Ok(MediaLookupOutcome::Gallery(_)))
        ));
        assert!(
            dropped.load(Ordering::SeqCst),
            "the unused direct probe must be cancelled"
        );
    }

    #[tokio::test]
    async fn successful_video_extractor_is_not_held_for_the_full_mime_probe_budget() {
        let video = VideoLookupResult {
            probe_json_key: (
                "https://cdn.example.test/playback".to_string(),
                "firefox".to_string(),
                None,
                crate::referrer::SourceIdentity::Absent,
            ),
            ytdlp_result: Ok((
                crate::video::ProbeResult::Single(crate::video::VideoInfo {
                    title: "fixture".into(),
                    page_url: "https://cdn.example.test/playback".into(),
                    formats: Vec::new().into_boxed_slice(),
                    is_live: false,
                    fetchable: true,
                }),
                None,
            )),
            gallery_error: None,
            native_fallback_reason: None,
        };
        let dropped = Arc::new(AtomicBool::new(false));
        let direct_drop = DropFlag(Arc::clone(&dropped));
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            arbitrate_opaque_resource_lookup(
                async move {
                    let _drop = direct_drop;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    DirectResourceOutcome::Unknown
                },
                async { Ok(MediaLookupOutcome::Video(Box::new(video))) },
            ),
        )
        .await;

        assert!(
            matches!(result, Ok(OpaqueLookupDecision::Extractors(Ok(_)))),
            "a successful video extraction must finish without waiting for the full MIME probe"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the extractor result should stay within the shorter direct-probe grace window"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "the abandoned MIME probe must be cancelled"
        );
    }

    #[tokio::test]
    async fn extractor_failure_waits_for_a_positive_direct_file_probe() {
        let result = arbitrate_opaque_resource_lookup(
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                DirectResourceOutcome::DirectFile("video/mp4".to_string())
            },
            async { Err(MediaLookupFailure::Failed("extractor failed".to_string())) },
        )
        .await;

        assert!(matches!(
            result,
            OpaqueLookupDecision::DirectFile(content_type) if content_type == "video/mp4"
        ));
    }

    #[tokio::test]
    async fn successful_video_extraction_waits_for_a_manifest_mime_probe() {
        let video = VideoLookupResult {
            probe_json_key: (
                "https://cdn.example.test/playback".to_string(),
                "firefox".to_string(),
                None,
                crate::referrer::SourceIdentity::Absent,
            ),
            ytdlp_result: Ok((
                crate::video::ProbeResult::Single(crate::video::VideoInfo {
                    title: "fixture".into(),
                    page_url: "https://cdn.example.test/playback".into(),
                    formats: Vec::new().into_boxed_slice(),
                    is_live: false,
                    fetchable: true,
                }),
                None,
            )),
            gallery_error: None,
            native_fallback_reason: None,
        };
        let result = arbitrate_opaque_resource_lookup(
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                DirectResourceOutcome::Manifest(crate::extension_server::ManifestHint::Hls)
            },
            async { Ok(MediaLookupOutcome::Video(Box::new(video))) },
        )
        .await;

        assert!(matches!(
            result,
            OpaqueLookupDecision::Manifest(crate::extension_server::ManifestHint::Hls)
        ));
    }

    #[tokio::test]
    async fn extractor_failure_waits_for_a_manifest_mime_probe() {
        let result = arbitrate_opaque_resource_lookup(
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                DirectResourceOutcome::Manifest(crate::extension_server::ManifestHint::Hls)
            },
            async { Err(MediaLookupFailure::Failed("extractor failed".to_string())) },
        )
        .await;

        assert!(matches!(
            result,
            OpaqueLookupDecision::Manifest(crate::extension_server::ManifestHint::Hls)
        ));
    }
}

/// Resolve native HLS/DASH manifests or opaque direct resources alongside
/// the established yt-dlp/gallery-dl lookup.
///
/// Known video pages and manifests avoid the direct-resource probe. Unknown
/// plain-fallback candidates use a bounded header request concurrently with
/// extractor discovery.
async fn lookup_media_inner(
    url: String,
    browser: String,
    newest_first: bool,
    proxy: Option<crate::net_types::ResolvedProxy>,
    referer: Option<String>,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
    login: Option<crate::download_auth::LoginCredentials>,
) -> Result<MediaLookupOutcome, MediaLookupFailure> {
    let text_hls_endpoint = crate::manifest_intake::is_text_hls_endpoint_url(&url);
    if manifest_hint.is_some() || text_hls_endpoint {
        let manifest_hint = manifest_hint.unwrap_or(crate::extension_server::ManifestHint::Hls);
        let host = crate::video_probe::page_host(&url);
        let native_started = std::time::Instant::now();
        let native_result = {
            let referer_context =
                referer
                    .as_deref()
                    .map(|source| crate::referrer::RefererContext {
                        source,
                        target: &url,
                    });
            crate::manifest_intake::lookup_with_hint(
                &url,
                proxy.as_ref(),
                referer_context,
                Some(manifest_hint),
            )
            .await
            .and_then(|lookup| {
                lookup.ok_or_else(|| {
                    gettext("The hinted URL did not resolve to a supported HLS or DASH manifest")
                })
            })
        };

        match native_result {
            Ok(manifest) => {
                tracing::info!(
                    url_host = %host,
                    native_ms = native_started.elapsed().as_millis() as u64,
                    lookup_winner = "native",
                    "protocol-hinted manifest lookup resolved natively"
                );
                return Ok(MediaLookupOutcome::Manifest(Box::new(manifest)));
            }
            Err(native_error) => {
                // Keep this path sequential: start extractor discovery only
                // after the bounded native preview/parser has failed.
                tracing::info!(
                    url_host = %host,
                    native_ms = native_started.elapsed().as_millis() as u64,
                    lookup_winner = "yt_dlp_fallback",
                    reason = %crate::backend_debug::redact_query_tokens(&native_error),
                    "protocol-hinted native manifest lookup failed; starting yt-dlp fallback"
                );
                let fallback = lookup_ytdlp_only_inner(
                    url,
                    browser,
                    newest_first,
                    proxy,
                    referer,
                    login.clone(),
                )
                .await;
                return attach_native_fallback_reason(fallback, native_error);
            }
        }
    }

    if !crate::manifest_intake::supports(&url) {
        let host = crate::video_probe::page_host(&url);
        if !plain_fallback_allowed(&url, manifest_hint.is_some()) {
            return lookup_extractors_inner(url, browser, newest_first, proxy, referer, login)
                .await;
        }

        // Unknown HTTP resources can still be direct files when their paths
        // have no extension. Probe response headers while the established
        // extractors run; never read the response body during classification.
        let direct_url = url.clone();
        let direct_proxy = proxy.clone();
        let direct_referer = referer.clone();
        let direct_future = async move {
            let referer_context =
                direct_referer
                    .as_deref()
                    .map(|source| crate::referrer::RefererContext {
                        source,
                        target: &direct_url,
                    });
            crate::direct_resource_intake::probe(&direct_url, direct_proxy, referer_context).await
        };
        let extractor_future = lookup_extractors_inner(
            url.clone(),
            browser.clone(),
            newest_first,
            proxy.clone(),
            referer.clone(),
            login.clone(),
        );
        return match arbitrate_opaque_resource_lookup(direct_future, extractor_future).await {
            OpaqueLookupDecision::DirectFile(content_type) => {
                Ok(MediaLookupOutcome::DirectFile(content_type))
            }
            OpaqueLookupDecision::Extractors(result) => result,
            OpaqueLookupDecision::Manifest(manifest_hint) => {
                let referer_context =
                    referer
                        .as_deref()
                        .map(|source| crate::referrer::RefererContext {
                            source,
                            target: &url,
                        });
                let native_started = std::time::Instant::now();
                let native_result = crate::manifest_intake::lookup_with_hint(
                    &url,
                    proxy.as_ref(),
                    referer_context,
                    Some(manifest_hint),
                )
                .await
                .and_then(|lookup| {
                    lookup.ok_or_else(|| {
                        gettext("The MIME-identified URL did not resolve to a supported HLS or DASH manifest")
                    })
                });
                match native_result {
                    Ok(mut manifest) => {
                        manifest.content_type_identified = true;
                        tracing::info!(
                            url_host = %host,
                            native_ms = native_started.elapsed().as_millis() as u64,
                            manifest_hint = ?manifest_hint,
                            lookup_winner = "native",
                            "MIME-identified manifest resolved natively"
                        );
                        Ok(MediaLookupOutcome::Manifest(Box::new(manifest)))
                    }
                    Err(native_error) => {
                        tracing::info!(
                            url_host = %host,
                            native_ms = native_started.elapsed().as_millis() as u64,
                            manifest_hint = ?manifest_hint,
                            lookup_winner = "yt_dlp_fallback",
                            reason = %crate::backend_debug::redact_query_tokens(&native_error),
                            "MIME-identified manifest failed body validation; starting yt-dlp fallback"
                        );
                        let fallback = lookup_ytdlp_only_inner(
                            url,
                            browser,
                            newest_first,
                            proxy,
                            referer,
                            login.clone(),
                        )
                        .await;
                        attach_native_fallback_reason(fallback, native_error)
                    }
                }
            }
        };
    }

    let host = crate::video_probe::page_host(&url);
    let native_started = std::time::Instant::now();
    let native_url = url.clone();
    let native_proxy = proxy.clone();
    let native_referer = referer.clone();
    let native_future = async move {
        let referer_context =
            native_referer
                .as_deref()
                .map(|source| crate::referrer::RefererContext {
                    source,
                    target: &native_url,
                });
        let result =
            crate::manifest_intake::lookup(&native_url, native_proxy.as_ref(), referer_context)
                .await
                .and_then(|manifest| {
                    manifest.ok_or_else(|| {
                        gettext("The URL did not resolve to a supported HLS or DASH manifest")
                    })
                });
        (result, native_started.elapsed().as_millis() as u64)
    };

    // Tool lookup is part of this future, so it starts as soon as native intake
    // first yields. It is not awaited as a prerequisite to the native request.
    let extractor_future =
        lookup_extractors_inner(url, browser, newest_first, proxy, referer, login);
    match prefer_native_manifest(native_future, extractor_future).await {
        NativePriorityOutcome::Native {
            manifest,
            native_ms,
            extractor_future_dropped,
        } => {
            tracing::info!(
                url_host = %host,
                native_ms,
                lookup_winner = "native",
                extractor_future_dropped,
                "concurrent media lookup arbitration"
            );
            Ok(MediaLookupOutcome::Manifest(Box::new(manifest)))
        }
        NativePriorityOutcome::Fallback {
            native_error,
            native_ms,
            extractor_result,
        } => {
            tracing::info!(
                url_host = %host,
                native_ms,
                lookup_winner = "extractors",
                extractor_future_dropped = false,
                native_error = %crate::backend_debug::redact_query_tokens(&native_error),
                "concurrent media lookup arbitration"
            );
            attach_native_fallback_reason(extractor_result, native_error)
        }
    }
}

/// Use only yt-dlp after a failed protocol-hinted native manifest preview.
/// Gallery-dl is deliberately excluded because this URL is already known to be
/// a candidate stream manifest, not a gallery/collection page.
async fn lookup_ytdlp_only_inner(
    url: String,
    browser: String,
    newest_first: bool,
    proxy: Option<crate::net_types::ResolvedProxy>,
    referer: Option<String>,
    login: Option<crate::download_auth::LoginCredentials>,
) -> Result<MediaLookupOutcome, MediaLookupFailure> {
    let youtube_bin = crate::video_tools::resolve_ytdlp_off_thread()
        .await
        .map_err(|error| MediaLookupFailure::MissingTools(error.to_string()))?;

    // Keep the metadata-cache key identical to the normal yt-dlp lookup.
    let key_url = crate::download::normalize_url(&url).unwrap_or_else(|_| url.clone());
    let probe_json_key = crate::download::probe_json_key(
        key_url,
        format!(
            "{}{}",
            browser,
            crate::download_auth::probe_identity_suffix(login.as_ref())
        ),
        proxy.as_ref().map(|proxy| proxy.cli_url.clone()),
        referer.as_deref(),
    );
    let login_config_guard = match &login {
        Some(l) => Some(
            crate::download_auth::StagedLoginConfig::for_ytdlp(l).map_err(|e| {
                MediaLookupFailure::Failed(format!(
                    "{}: {e}",
                    gettext("Could not stage sign-in credentials")
                ))
            })?,
        ),
        None => None,
    };
    let ytdlp_result = crate::video::fetch_video_infos(crate::video::VideoProbeRequest {
        youtube_bin,
        url,
        cookies_browser: browser,
        login_config: login_config_guard
            .as_ref()
            .map(|guard| guard.path().to_path_buf()),
        newest_first,
        fetch_proxy: proxy,
        referer,
        cancel: None,
    })
    .await;

    Ok(MediaLookupOutcome::Video(Box::new(VideoLookupResult {
        probe_json_key,
        ytdlp_result,
        gallery_error: None,
        native_fallback_reason: None,
    })))
}

/// Resolve tools and run the existing yt-dlp/gallery-dl lookup without changing
/// its routing, playlist, gallery-toggle, or failure semantics.
async fn lookup_extractors_inner(
    url: String,
    browser: String,
    newest_first: bool,
    proxy: Option<crate::net_types::ResolvedProxy>,
    referer: Option<String>,
    login: Option<crate::download_auth::LoginCredentials>,
) -> Result<MediaLookupOutcome, MediaLookupFailure> {
    let needs_gallery_tool = needs_gallery_probe(&url);
    let tool_started = std::time::Instant::now();
    let local_tools_result = crate::runtime::tokio_rt()
        .spawn_blocking(move || {
            let youtube = crate::video_tools::resolve_ytdlp();
            let gallery = needs_gallery_tool.then(crate::gallery_argv::resolve_tool);
            (youtube, gallery)
        })
        .await;
    let local_tools = match local_tools_result {
        Ok(tools) => tools,
        Err(error) => {
            tracing::info!(
                url_host = %crate::video_probe::page_host(&url),
                gallery_probe = needs_gallery_tool,
                tool_resolution_ms = tool_started.elapsed().as_millis() as u64,
                result = "error",
                "lookup tool resolution timing"
            );
            tracing::error!(error = %error, "lookup tool resolution task failed");
            return Err(MediaLookupFailure::Failed(gettext(
                "The lookup failed unexpectedly. Please try again.",
            )));
        }
    };
    let (youtube_result, gallery_result) = local_tools;
    tracing::info!(
        url_host = %crate::video_probe::page_host(&url),
        gallery_probe = needs_gallery_tool,
        tool_resolution_ms = tool_started.elapsed().as_millis() as u64,
        ytdlp_result = if youtube_result.is_ok() { "ok" } else { "unavailable" },
        gallery_result = match &gallery_result {
            None => "skipped",
            Some(Ok(_)) => "ok",
            Some(Err(_)) => "unavailable",
        },
        "lookup tool resolution timing"
    );
    let youtube_bin =
        youtube_result.map_err(|error| MediaLookupFailure::MissingTools(error.to_string()))?;
    let gallery_tool = match gallery_result {
        Some(Ok(path)) => Some(path),
        Some(Err(error)) => {
            tracing::debug!(error = %error, "gallery-dl unavailable; continuing with yt-dlp lookup");
            None
        }
        None => None,
    };

    // The raw JSON cache key must match the download conditions exactly.
    let key_url = crate::download::normalize_url(&url).unwrap_or_else(|_| url.clone());
    let probe_json_key = crate::download::probe_json_key(
        key_url,
        format!(
            "{}{}",
            browser,
            crate::download_auth::probe_identity_suffix(login.as_ref())
        ),
        proxy.as_ref().map(|p| p.cli_url.clone()),
        referer.as_deref(),
    );

    let (ytdlp_result, gallery_error) = if let Some(tool) = gallery_tool {
        let probe_url = url.clone();
        let probe_referer = referer.clone();
        let probe_browser = browser.clone();
        let probe_proxy = proxy.clone();
        let probe_youtube_bin = youtube_bin.clone();
        let probe_handle = crate::runtime::tokio_rt().spawn(async move {
            crate::inline_gallery::dual_probe(crate::inline_gallery::DualProbeCtx {
                url: &probe_url,
                referer: probe_referer,
                browser: probe_browser,
                login: login.clone(),
                newest_first,
                proxy: probe_proxy,
                youtube_bin: probe_youtube_bin,
                tool,
            })
            .await
        });
        let _abort_probe_on_drop = AbortTaskOnDrop(probe_handle.abort_handle());
        let outcome = probe_handle.await.map_err(|error| {
            tracing::error!(error = %error, "dual-backend probe task failed");
            MediaLookupFailure::Failed(gettext("The lookup failed unexpectedly. Please try again."))
        })?;
        let crate::inline_gallery::DualProbeOutcome::Complete { gallery, ytdlp } = outcome;

        let ytdlp_video = crate::inline_gallery::ytdlp_found_video(&ytdlp);
        let gallery_error = crate::inline_gallery::preferred_probe_error(ytdlp_video, &gallery)
            .map(|error| error.to_string());
        let playlist_entries = match &ytdlp {
            Ok((crate::video::ProbeResult::Playlist(playlist), _)) => playlist.total,
            _ => 0,
        };
        let routed = crate::gallery_probe::route_for_collection(
            ytdlp_video,
            playlist_entries,
            gallery.as_ref().ok().and_then(|items| items.as_deref()),
        );
        match routed {
            crate::gallery_probe::ProbeOutcome::VideoYtDlp => (ytdlp, gallery_error),
            crate::gallery_probe::ProbeOutcome::Gallery => {
                return Ok(MediaLookupOutcome::Gallery(
                    gallery.ok().flatten().unwrap_or_default(),
                ));
            }
            crate::gallery_probe::ProbeOutcome::None => (ytdlp, gallery_error),
        }
    } else {
        let login_config_guard = match &login {
            Some(l) => Some(
                crate::download_auth::StagedLoginConfig::for_ytdlp(l).map_err(|e| {
                    MediaLookupFailure::Failed(format!(
                        "{}: {e}",
                        gettext("Could not stage sign-in credentials")
                    ))
                })?,
            ),
            None => None,
        };
        (
            crate::video::fetch_video_infos(crate::video::VideoProbeRequest {
                youtube_bin,
                url: url.clone(),
                cookies_browser: browser,
                login_config: login_config_guard
                    .as_ref()
                    .map(|guard| guard.path().to_path_buf()),
                newest_first,
                fetch_proxy: proxy,
                referer,
                cancel: None,
            })
            .await,
            None,
        )
    };

    Ok(MediaLookupOutcome::Video(Box::new(VideoLookupResult {
        probe_json_key,
        ytdlp_result,
        gallery_error,
        native_fallback_reason: None,
    })))
}

/// The action represented by the URL entry's secondary icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UrlEntryAction {
    /// Submit the URL for a media lookup.
    Submit,
    /// Queue every file represented by the current collection.
    QueueAll,
}

/// Captions stay attached to the URL they came with while the card probes.
pub(crate) type UrlBoundCaptions = (String, Vec<crate::extension_server::Caption>);
pub(crate) type HandoffCaptionState = Rc<RefCell<Option<UrlBoundCaptions>>>;
pub(crate) type UrlBoundManifestHint = (String, crate::extension_server::ManifestHint);
pub(crate) type HandoffManifestHintState = Rc<RefCell<Option<UrlBoundManifestHint>>>;
type AddCardOpen = Rc<
    dyn Fn(
        Option<String>,
        Option<String>,
        Vec<crate::extension_server::Caption>,
        Option<crate::extension_server::ManifestHint>,
    ),
>;

/// The video preview block inside the form: exactly one state shows at a
/// time (ready rows, tools row, or the centered error card), driven by the
/// probe below.
pub(crate) struct VideoStep {
    /// The URL entry itself: its secondary icon is the lookup state machine
    /// (tick → spinner → none), shared with the helpers below.
    pub(crate) url_entry: gtk4::Entry,
    /// Browser source page bound to the exact URL currently in the entry.
    pub(crate) source_referer: Rc<RefCell<Option<(String, String)>>>,
    /// Browser caption candidates bound to that exact URL; never persisted.
    pub(crate) handoff_captions: HandoffCaptionState,
    /// Authenticated manifest hint bound to the exact URL; never persisted.
    pub(crate) handoff_manifest_hint: HandoffManifestHintState,
    /// Public-only hosts retained while this untrusted handoff card is open.
    public_host_leases: PublicHostLeases,
    /// Spinner paintable for the entry's secondary icon slot: GTK4 entries
    /// take paintables, not widgets, as icons. Animated by the entry's own
    /// frame clock (the established AdwSpinnerPaintable API).
    pub(crate) spinner_paintable: adw::SpinnerPaintable,
    /// A lookup is in flight for the current text. Any edit stales it (the
    /// probe generation bump discards its completion), so the changed
    /// handler clears this and the icon follows.
    pub(crate) looking_up: Cell<bool>,
    /// Revealer wrapping the URL-row actions: Select files and Queue all
    /// slide in from the left (SlideRight) once a collection resolves,
    /// before the gear and X controls. The transition uses GtkRevealer.
    pub(crate) action_revealer: gtk4::Revealer,
    /// Slide-down revealer wrapping the preview block's PreferencesGroup:
    /// the block animates in/out instead of snapping.
    pub(crate) group_revealer: gtk4::Revealer,
    pub(crate) name: adw::EntryRow,
    /// The name row's auto-seeded text and the request that seeded it. A
    /// seed is only that request's title while the row still holds it; the
    /// user's own edit no longer matches and always wins.
    pub(crate) auto_name: RefCell<Option<AutoName>>,
    pub(crate) revert: gtk4::Button,
    /// Optional per-download sign-in: the switch reveals the username and
    /// password rows. Card-local session state — read at probe/submit time,
    /// cleared on close and on URL edits (credentials belong to the URL
    /// they were typed for).
    pub(crate) signin_switch: adw::SwitchRow,
    pub(crate) login_username: adw::EntryRow,
    pub(crate) login_password: adw::PasswordEntryRow,
    pub(crate) login_remember: adw::SwitchRow,
    pub(crate) login_revealer: gtk4::Revealer,
    /// The whole sign-in section box; hidden until a need is established
    /// (see `signin_section_visible`).
    pub(crate) signin_box: gtk4::Box,
    /// A sign-in need has been established for the current URL (auth
    /// failure or keyring prefill); cleared on close and URL edits.
    pub(crate) signin_needed: Cell<bool>,
    /// Set while the card itself clears the credential rows (close, URL
    /// edit): switch handlers must not treat those programmatic toggles
    /// as the user choosing to forget the keyring entry.
    pub(crate) suppress_login_forget: Cell<bool>,
    /// Edit affordance shown while the credential rows are collapsed
    /// behind their summary (see `collapse_signin_if_complete`).
    pub(crate) login_edit_btn: gtk4::Button,
    /// Whether the credential rows are collapsed behind the summary row
    /// (credentials complete) rather than expanded for editing.
    pub(crate) login_collapsed: Cell<bool>,
    /// Whether the card is currently open. Late async completions (e.g. an
    /// enqueue error landing after close) must not flip switch state that
    /// would leak into the next open.
    pub(crate) card_open: Cell<bool>,
    /// Media-format selector for one resolved video.
    pub(crate) format: adw::ComboRow,
    /// Collection-wide quality selector for one yt-dlp playlist. Individual
    /// playlist entries can expose different formats, so this uses the shared
    /// quality ladder and persists one choice on the playlist owner.
    pub(crate) playlist_format: adw::ComboRow,
    /// Native HLS/DASH presentation and selected representation key.
    pub(crate) manifest: Rc<RefCell<Option<crate::manifest_intake::ManifestLookup>>>,
    pub(crate) manifest_choices: Rc<RefCell<Vec<crate::manifest_intake::ManifestChoice>>>,
    pub(crate) manifest_selection:
        Rc<RefCell<Option<crate::media_types::ManifestRepresentationKey>>>,
    pub(crate) manifest_format: adw::ComboRow,
    /// Audio choices and selected audio key for the active static presentation.
    pub(crate) manifest_audio_choices:
        Rc<RefCell<Vec<crate::manifest_intake::ManifestAudioChoice>>>,
    pub(crate) manifest_audio_selection: Rc<RefCell<Option<crate::media_types::ManifestAudioKey>>>,
    pub(crate) manifest_audio_format: adw::ComboRow,
    /// Index-aligned with the combo's model. Reset on every resolve.
    pub(crate) options: Rc<RefCell<Vec<FormatOption>>>,
    pub(crate) tools: adw::ActionRow,
    pub(crate) error: adw::ActionRow,
    /// Collection row under the URL bar: title, count subtitle, and the
    /// gallery media-type filter. Also carries picker enumeration errors.
    pub(crate) gallery_info: adw::ActionRow,
    /// Gallery media-type filter (All/Images/Videos), shown in the
    /// collection row for gallery-dl results only.
    pub(crate) gallery_filter: adw::ToggleGroup,
    /// Wrapper for the filter control; hidden for non-gallery previews.
    pub(crate) gallery_filter_wrap: gtk4::Box,
    /// Card holding the collection row directly under the URL bar.
    pub(crate) collection_group: adw::PreferencesGroup,
    /// True when the current preview is a gallery (not a video).
    pub(crate) is_gallery: Rc<Cell<bool>>,
    /// The gallery card state (filter, items) when is_gallery is true.
    pub(crate) gallery_card: Rc<RefCell<Option<crate::gallery_card::GalleryCard>>>,
    /// Prevent duplicate Queue All submissions while destination selection and enqueue are pending.
    pub(crate) gallery_queue_in_flight: Cell<bool>,
    /// Invalidates an asynchronous Queue All enqueue when the gallery preview is closed or replaced.
    pub(crate) gallery_queue_generation: Cell<u64>,
    /// URL-row Select files button: opens the relevant collection picker
    /// and is visible only when a result can resolve to multiple files.
    pub(crate) select_files_btn: gtk4::Button,
    /// Opener for the gallery picker, set at probe completion (where nav,
    /// manager, dest, etc. are in scope). The button invokes it if set.
    /// The nested Rc/RefCell/Option is the wiring cost of connecting the
    /// button (wired at VideoStep construction) to context available later.
    #[expect(
        clippy::type_complexity,
        reason = "nested Rc/RefCell/Option keeps the button wiring in one place"
    )]
    pub(crate) gallery_select_opener: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    /// Abort handle for the in-flight gallery file enumeration (picker).
    /// Aborted when the card closes, a new lookup starts, or the opener is
    /// invoked again — killing gallery-dl instead of letting it probe on.
    pub(crate) enumerate_abort: Rc<RefCell<Option<tokio::task::AbortHandle>>>,
    /// Generation of the enumeration above: a completed-but-superseded task
    /// stays quiet instead of flashing "Could not list files".
    pub(crate) enumerate_gen: Cell<u64>,
    /// Handle of the in-flight video lookup task (`kick_video` spawns it).
    /// Aborted when a newer kick or an edit supersedes it, or the card
    /// closes: dropping the task kills its probe children (kill_on_drop)
    /// instead of letting them run out their timeouts on a dead URL.
    pub(crate) lookup_abort: Rc<RefCell<Option<glib::JoinHandle<()>>>>,
    /// Action performed by the URL entry's secondary icon.
    pub(crate) step_action: Cell<UrlEntryAction>,
    /// Queue-all action for collections; reused as the labeled Add action
    /// for single-media results.
    pub(crate) add_btn: gtk4::Button,
}

/// Whether the entered credentials count as complete enough to collapse
/// the sign-in rows behind their summary. Username-only logins count.
fn signin_complete(username: &str, password: &str) -> bool {
    // Single completeness definition: exactly what an attempt requires.
    crate::download_auth::LoginCredentials::new(username.to_string(), password.to_string())
        .is_some()
}

/// One-line state summary for the Site sign-in switch row: the prompt
/// while off/empty, the username (plus saved state) once set.
fn signin_summary(username: &str, remember: bool, switch_on: bool) -> String {
    let user = username.trim();
    if !switch_on || user.is_empty() {
        return gettext("Username and password for this download");
    }
    if remember {
        format!("{user} · saved in keyring")
    } else {
        user.to_string()
    }
}

/// Credentials typed in the card's sign-in rows, when the switch is on and
/// the pair validates. `None` keeps the anonymous attempt. Session-only:
/// callers attach the result to the queued row, never to persisted state.
/// Validate the card's sign-in rows for an attempt: `Ok(None)` when
/// sign-in is off (or on but untouched — no intent expressed), `Ok(Some)`
/// for a valid pair, `Err` naming the rejected rule so callers can show
/// it instead of silently attempting anonymously.
fn validate_step_login(
    switch_on: bool,
    username: &str,
    password: &str,
) -> Result<
    Option<crate::download_auth::LoginCredentials>,
    crate::download_auth::LoginCredentialError,
> {
    if !switch_on {
        return Ok(None);
    }
    if username.trim().is_empty() && password.is_empty() {
        return Ok(None);
    }
    crate::download_auth::LoginCredentials::try_new(username.to_string(), password.to_string())
        .map(Some)
}

/// Localized reason a credential pair was rejected, for the card error row.
fn login_error_text(error: crate::download_auth::LoginCredentialError) -> String {
    use crate::download_auth::LoginCredentialError::*;
    match error {
        EmptyUsername => gettext("Enter a username to sign in"),
        UsernameTooLong => gettext("Username is too long"),
        UsernameChars => gettext("Username can't contain spaces or control characters"),
        PasswordTooLong => gettext("Password is too long"),
        PasswordControls => gettext("Password can't contain control characters or newlines"),
    }
}

pub(crate) fn step_login(step: &VideoStep) -> Option<crate::download_auth::LoginCredentials> {
    if !step.signin_switch.is_active() {
        return None;
    }
    crate::download_auth::LoginCredentials::new(
        step.login_username.text().to_string(),
        step.login_password.text().to_string(),
    )
}

/// Refresh the Site sign-in row subtitle from the current field state.
fn sync_signin_summary(step: &VideoStep) {
    let summary = signin_summary(
        &step.login_username.text(),
        step.login_remember.is_active(),
        step.signin_switch.is_active(),
    );
    step.signin_switch.set_subtitle(&summary);
}

/// Collapse the credential rows behind their summary once complete
/// (HIG progressive disclosure): the switch row stays, showing who is
/// signed in; the edit button reopens without toggling the setting off.
fn collapse_signin_if_complete(step: &VideoStep) {
    if !step.signin_switch.is_active() || step.login_collapsed.get() {
        return;
    }
    if signin_complete(&step.login_username.text(), &step.login_password.text()) {
        step.login_collapsed.set(true);
        step.login_revealer.set_reveal_child(false);
        step.login_edit_btn.set_visible(true);
        sync_signin_summary(step);
    }
}

/// Reopen the credential rows from their collapsed summary state.
fn expand_signin(step: &VideoStep) {
    if !step.signin_switch.is_active() {
        step.login_collapsed.set(false);
        step.login_edit_btn.set_visible(false);
        return;
    }
    sync_signin_section_visibility(step);
    step.login_collapsed.set(false);
    step.login_revealer.set_visible(true);
    step.login_revealer.set_reveal_child(true);
    step.login_edit_btn.set_visible(false);
    step.login_username.grab_focus();
}

/// Persist the card's credentials to the keyring when the user opted in
/// with the Remember switch. Fire-and-forget on the main context:
/// failures leave the session-only attempt untouched.
pub(crate) fn remember_step_login(step: &VideoStep) {
    collapse_signin_if_complete(step);
    if !step.signin_switch.is_active() || !step.login_remember.is_active() {
        return;
    }
    let Some(login) = step_login(step) else {
        return;
    };
    let Some(host) = crate::secret_login::origin_key(step.url_entry.text().trim()) else {
        return;
    };
    glib::spawn_future_local(async move {
        crate::secret_login::store(&host, &login).await;
    });
}

/// Forget the keyring entry for `host` (default: the URL entry's current
/// host) and `username`, when a username is known.
fn forget_step_login(step: &VideoStep, host: Option<String>, username: String) {
    let Some(host) = host.or_else(|| crate::secret_login::origin_key(step.url_entry.text().trim()))
    else {
        return;
    };
    glib::spawn_future_local(async move {
        crate::secret_login::forget(&host, &username).await;
    });
}

/// Wipe the sign-in fields, forgetting the keyring entry for the
/// previous URL, so credentials typed for one URL can never be
/// submitted to another.
fn wipe_step_credentials(step: &VideoStep, previous_url: &str) {
    let old_username = step.login_username.text().to_string();
    let old_host = crate::secret_login::origin_key(previous_url);
    step.suppress_login_forget.set(true);
    step.signin_needed.set(false);
    step.signin_switch.set_active(false);
    sync_signin_section_visibility(step);
    step.login_remember.set_active(false);
    step.login_username.set_text("");
    step.login_password.set_text("");
    step.suppress_login_forget.set(false);
    forget_step_login(step, old_host, old_username);
}

/// A browser-handoff value (referer, captions, manifest hint) applies only
/// while its bound URL is the one being submitted: a lookup for another URL
/// must never inherit it.
fn value_for_url<'a, T>(bound: Option<&'a (String, T)>, url: &str) -> Option<&'a T> {
    bound
        .filter(|(bound_url, _)| bound_url == url)
        .map(|(_, value)| value)
}

/// Copy captions only when the preview still belongs to the exact URL.
fn handoff_captions_for_url(step: &VideoStep, url: &str) -> Vec<crate::extension_server::Caption> {
    value_for_url(step.handoff_captions.borrow().as_ref(), url)
        .cloned()
        .unwrap_or_default()
}

/// Read a native manifest hint only while it is bound to the exact current URL.
fn handoff_manifest_hint_for_url(
    step: &VideoStep,
    url: &str,
) -> Option<crate::extension_server::ManifestHint> {
    value_for_url(step.handoff_manifest_hint.borrow().as_ref(), url).copied()
}

/// Pair the collection's hidden button with the URL-entry queue-all action.
fn set_queue_all_action(step: &VideoStep) {
    step.add_btn.set_visible(false);
    step.step_action.set(UrlEntryAction::QueueAll);
}

/// Pair a visible Add button with ordinary URL submission.
fn set_submit_action(step: &VideoStep) {
    step.add_btn.set_visible(true);
    step.step_action.set(UrlEntryAction::Submit);
}

/// The URL entry's secondary icon: exactly one state shows at a time.
/// The tick submits the URL; while looking up it morphs into a spinner in
/// place (browser-address-bar style); once the URL-row actions appear beside
/// the entry — or the preview block shows an error/tools recovery action —
/// the entry carries no icon. Collections replace the circular button with
/// an arrow inside the entry that queues every item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryIcon {
    Tick,
    Spinner,
    QueueAll,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryIconState {
    has_text: bool,
    looking_up: bool,
    add_shown: bool,
    blocked: bool,
    action: UrlEntryAction,
}

/// Derive the entry icon from named card state. Pure so it's unit-testable
/// (widget creation segfaults headless, so CI can't cover the GTK calls).
fn entry_icon_for(state: EntryIconState) -> EntryIcon {
    if state.looking_up {
        EntryIcon::Spinner
    } else if state.blocked {
        EntryIcon::None
    } else if state.action == UrlEntryAction::QueueAll {
        EntryIcon::QueueAll
    } else if state.has_text && !state.add_shown {
        EntryIcon::Tick
    } else {
        EntryIcon::None
    }
}

/// Records `text` as the latest entry text; false when it repeats. GTK emits
/// `changed` even when `set_text` writes the identical string (verified on
/// 4.24), so a programmatic write (handoff, queued drain) would otherwise read
/// as an edit: it wiped a resolved collection and re-armed auto-add, running
/// the lookup again.
fn text_is_new(last: &mut String, text: &str) -> bool {
    if *last == text {
        return false;
    }
    last.clear();
    last.push_str(text);
    true
}

/// True when `text` is a settled edit that invalidates a live lookup for
/// `last`. Empty is not decidable synchronously: GTK emits it transiently
/// while replacing text, so a real clear is handled by the 0 ms `apply`.
fn edit_invalidates_lookup(last: &str, text: &str, looking_up: bool) -> bool {
    looking_up && !text.is_empty() && text != last
}

/// True when a settled URL edit must wipe sign-in credentials typed for
/// the previous URL, whether or not a lookup was in flight.
fn settled_edit_wipes_credentials(last: &str, text: &str) -> bool {
    if text == last {
        return false;
    }
    match (
        crate::secret_login::origin_key(last),
        crate::secret_login::origin_key(text),
    ) {
        (Some(last_origin), Some(new_origin)) => last_origin != new_origin,
        // If either side is not a URL with a usable origin, fail closed:
        // a text change must not carry credentials into an unknown target.
        _ => true,
    }
}

/// Flip the lookup state and lock editing while it resolves. An accidental
/// keystroke would otherwise edit the URL, and any edit bumps the generation
/// and aborts the probe. `set_editable` (not `set_sensitive`) keeps the text
/// readable, selectable and copyable; the spinner cancels in place, and
/// Escape or the card's X still close.
fn set_looking_up(v: &VideoStep, looking_up: bool) {
    v.looking_up.set(looking_up);
    v.url_entry.set_editable(!looking_up);
}

/// Apply the derived icon state to the URL entry.
pub(crate) fn sync_entry_icon(v: &VideoStep) {
    let icon = entry_icon_for(EntryIconState {
        has_text: !v.url_entry.text().trim().is_empty(),
        looking_up: v.looking_up.get(),
        add_shown: v.action_revealer.reveals_child(),
        blocked: v.error.is_visible() || v.tools.is_visible(),
        action: v.step_action.get(),
    });
    let pos = gtk4::EntryIconPosition::Secondary;
    match icon {
        EntryIcon::Tick => {
            v.url_entry
                .set_icon_from_icon_name(pos, Some("object-select-symbolic"));
            v.url_entry.set_icon_activatable(pos, true);
            v.url_entry
                .set_icon_tooltip_text(pos, Some(&gettext("Look up")));
        }
        EntryIcon::QueueAll => {
            // The arrow GNOME puts inside the lock-screen entry.
            v.url_entry
                .set_icon_from_icon_name(pos, Some("go-next-symbolic"));
            v.url_entry.set_icon_activatable(pos, true);
            let tooltip = v
                .add_btn
                .tooltip_text()
                .unwrap_or_else(|| gettext("Queue all files").into());
            v.url_entry
                .set_icon_tooltip_text(pos, Some(tooltip.as_str()));
        }
        EntryIcon::Spinner => {
            v.url_entry
                .set_icon_from_paintable(pos, Some(&v.spinner_paintable));
            // The entry is locked while it resolves, so the spinner is the
            // cancel affordance (closing the card would lose the URL).
            v.url_entry.set_icon_activatable(pos, true);
            v.url_entry
                .set_icon_tooltip_text(pos, Some(&gettext("Cancel lookup")));
        }
        EntryIcon::None => {
            v.url_entry
                .set_icon_from_paintable(pos, None::<&gtk4::gdk::Paintable>);
            v.url_entry.set_icon_tooltip_text(pos, None);
        }
    }
}

pub(crate) fn hide_video_step(v: &VideoStep) {
    // Closing or replacing a gallery invalidates any pending Queue All enqueue.
    v.gallery_queue_generation
        .set(v.gallery_queue_generation.get().wrapping_add(1));
    v.gallery_queue_in_flight.set(false);
    // Slide the preview block closed; the child-revealed handler hides the
    // revealer once the animation finishes, so no dead spacing remains.
    v.group_revealer.set_reveal_child(false);
    // NOTE: the action revealer is NOT touched here: its visibility is
    // owned by the submit/lookup flow (ready states reveal; close_card hides).
    // Hiding it here would interrupt the existing SlideRight transition.
    // NOTE: the entry icon is NOT touched here either: the caller owns the
    // lookup state (show_video_loading sets the spinner, the terminal
    // states clear it) and sync_entry_icon derives the icon from it.
    v.select_files_btn.set_sensitive(true);
    v.name.set_visible(false);
    v.revert.set_visible(false);
    v.format.set_visible(false);
    v.playlist_format.set_visible(false);
    v.manifest_format.set_visible(false);
    v.manifest_audio_format.set_visible(false);
    v.tools.set_visible(false);
    v.error.set_visible(false);
    v.collection_group.set_visible(false);
    v.gallery_info.set_visible(false);
    v.select_files_btn.set_visible(false);
    v.gallery_filter_wrap.set_visible(false);
    v.is_gallery.set(false);
    v.step_action.set(UrlEntryAction::Submit);
    v.gallery_card.borrow_mut().take();
    // NOTE: the URL actions keep their current appearance while the revealer
    // slides out; resetting their styles here would flash a different icon
    // during the transition.
}

/// Clear a native manifest preview and its transient selection.
fn clear_manifest_preview(step: &VideoStep) {
    step.manifest.borrow_mut().take();
    step.manifest_choices.borrow_mut().clear();
    step.manifest_selection.borrow_mut().take();
    step.manifest_format
        .set_model(Some(&gtk4::StringList::new(&[])));
    step.manifest_audio_choices.borrow_mut().clear();
    step.manifest_audio_selection.borrow_mut().take();
    step.manifest_audio_format
        .set_model(Some(&gtk4::StringList::new(&[])));
    step.manifest_audio_format.set_visible(false);
}

/// Refresh the audio picker for the selected video representation.
fn refresh_manifest_audio_picker(
    step: &VideoStep,
    video_key: Option<&crate::media_types::ManifestRepresentationKey>,
) {
    let choices = video_key
        .and_then(|key| {
            step.manifest
                .borrow()
                .as_ref()
                .map(|manifest| manifest.audio_choices(key))
        })
        .unwrap_or_default();
    let selected_index =
        crate::manifest_intake::ManifestLookup::preferred_audio_choice_index(&choices);
    step.manifest_audio_choices.replace(choices);
    step.manifest_audio_selection.replace(
        step.manifest_audio_choices
            .borrow()
            .get(selected_index)
            .map(|choice| choice.key.clone()),
    );
    let labels = step
        .manifest_audio_choices
        .borrow()
        .iter()
        .map(|choice| choice.label.clone())
        .collect::<Vec<_>>();
    let label_refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
    step.manifest_audio_format
        .set_model(Some(&gtk4::StringList::new(&label_refs)));
    step.manifest_audio_format
        .set_selected(u32::try_from(selected_index).unwrap_or_default());
    step.manifest_audio_format
        .set_visible(step.manifest_audio_choices.borrow().len() > 1);
}

/// Infer the selected video representation's container using the same transient
/// metadata that enqueue uses to rewrite the destination filename.
fn selected_manifest_output_container(
    step: &VideoStep,
) -> Option<crate::media_types::ManifestContainer> {
    let manifest = step.manifest.borrow();
    let selection = step.manifest_selection.borrow();
    let audio = step.manifest_audio_selection.borrow();
    let manifest = manifest.as_ref()?;
    let selection = selection.as_ref()?;
    manifest
        .selected_source(selection, audio.as_ref(), None)
        .and_then(|source| source.output_container)
}

/// A name row value auto-filled from one lookup. The generation and URL are
/// the request identity: another request (even for the same URL) must never
/// submit this title, while the row still holds the seeded text unchanged.
pub(crate) struct AutoName {
    generation: u64,
    url: String,
    text: String,
}

/// True when the row holds another request's untouched auto-seed.
fn name_is_foreign(auto: Option<&AutoName>, current: &str, generation: u64, url: &str) -> bool {
    auto.is_some_and(|auto| {
        auto.text == current && (auto.generation != generation || auto.url != url)
    })
}

/// The name to submit for the request `(generation, url)`: the row text
/// unless it is another request's untouched auto-seed, in which case the
/// caller falls back to its own title default.
fn submitted_name<'a>(
    auto: Option<&AutoName>,
    current: &'a str,
    generation: u64,
    url: &str,
) -> Option<&'a str> {
    let current = current.trim();
    (!current.is_empty() && !name_is_foreign(auto, current, generation, url)).then_some(current)
}

/// Seed the name row from the request `(generation, url)`: replaces an
/// untouched seed from another request and never clobbers a user edit.
fn seed_auto_name(step: &VideoStep, generation: u64, url: &str, seeded: String) {
    let current = step.name.text();
    let current = current.trim();
    let foreign = name_is_foreign(step.auto_name.borrow().as_ref(), current, generation, url);
    if current.is_empty() || foreign {
        step.name.set_text(&seeded);
        *step.auto_name.borrow_mut() = Some(AutoName {
            generation,
            url: url.to_string(),
            text: seeded,
        });
    }
}

/// Keep the preview filename synchronized with the selected manifest variant.
/// HLS masters use known MP4-compatible CODECS metadata; missing or unknown
/// codec declarations retain the Matroska default without fetching child playlists.
fn refresh_manifest_filename(step: &VideoStep, generation: Option<u64>) {
    let source_url = step
        .manifest
        .borrow()
        .as_ref()
        .map(|manifest| manifest.source_url.clone());
    let Some(source_url) = source_url else {
        return;
    };
    let container = selected_manifest_output_container(step)
        .unwrap_or(crate::media_types::ManifestContainer::Mkv);
    let current = step.name.text();
    let current = current.trim();
    let auto = step.auto_name.borrow();
    let same_request = generation.is_some_and(|generation| {
        auto.as_ref().is_some_and(|auto| {
            auto.generation == generation && auto.url == source_url && auto.text == current
        })
    });
    let foreign = generation
        .is_some_and(|generation| name_is_foreign(auto.as_ref(), current, generation, &source_url));
    // A non-empty name nobody auto-seeded here is the user's own: keep its stem.
    let user_owned = !current.is_empty() && !same_request && !foreign;
    drop(auto);
    let requested_name = crate::download::DownloadManager::manifest_filename_for_container(
        user_owned.then_some(current),
        &source_url,
        container,
    );
    step.name.set_text(&requested_name);
    if let Some(generation) = generation
        && !user_owned
    {
        *step.auto_name.borrow_mut() = Some(AutoName {
            generation,
            url: source_url,
            text: requested_name,
        });
    }
}

/// Show a parsed manifest and enable Add for the validated representation.
fn show_manifest_ready(
    step: &VideoStep,
    lookup_add: &Rc<RefCell<Option<gtk4::Button>>>,
    manifest: Option<crate::manifest_intake::ManifestLookup>,
    preferred_quality: &str,
    generation: u64,
) {
    if let Some(manifest) = manifest {
        step.manifest.replace(Some(manifest));
    }
    hide_video_step(step);

    let manifest_state = step.manifest.borrow();
    let Some(manifest) = manifest_state.as_ref() else {
        return;
    };
    let choices = manifest.choices();
    let selected_index =
        crate::manifest_intake::preferred_choice_index(&choices, preferred_quality);
    let selected_video_key = choices.get(selected_index).map(|choice| choice.key.clone());
    step.manifest_selection.replace(selected_video_key.clone());
    step.manifest_choices.replace(choices);

    let labels = step
        .manifest_choices
        .borrow()
        .iter()
        .map(|choice| choice.label.clone())
        .collect::<Vec<_>>();
    let label_refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
    step.manifest_format
        .set_model(Some(&gtk4::StringList::new(&label_refs)));
    step.manifest_format
        .set_selected(u32::try_from(selected_index).unwrap_or_default());
    step.manifest_format.set_visible(true);
    drop(manifest_state);
    refresh_manifest_audio_picker(step, selected_video_key.as_ref());
    refresh_manifest_filename(step, Some(generation));
    step.name.set_visible(true);
    // The existing revert action is tied to yt-dlp title metadata.
    step.revert.set_visible(false);

    // Native rows keep the source URL and selected key as durable queue metadata.
    step.action_revealer.set_visible(true);
    step.action_revealer.set_reveal_child(true);
    step.add_btn.set_icon_name("");
    step.add_btn.remove_css_class("circular");
    step.add_btn
        .set_tooltip_text(Some(&gettext("Add download")));
    step.add_btn
        .update_property(&[gtk4::accessible::Property::Label(&gettext("Add download"))]);
    step.add_btn.set_label(&gettext("Add"));
    set_submit_action(step);
    set_looking_up(step, false);
    set_lookup_add(lookup_add, true);

    // Keep the picker inside the existing animated preview card.
    step.group_revealer.set_visible(true);
    step.group_revealer.set_reveal_child(true);
    sync_entry_icon(step);
}

/// Abort the in-flight gallery file enumeration, if any. The generation
/// bump makes the superseded task stay quiet instead of flashing an error.
pub(crate) fn abort_enumeration(step: &VideoStep) {
    step.enumerate_gen
        .set(step.enumerate_gen.get().wrapping_add(1));
    if let Some(handle) = step.enumerate_abort.borrow_mut().take() {
        handle.abort();
    }
}

/// Abort the in-flight video lookup, if any: superseding it (a newer kick,
/// an edit that stales it, the card closing) drops the lookup task and its
/// probe children instead of letting them run out their timeouts. Safe from
/// inside the task (close paths): glib defers the source destruction until
/// the current dispatch returns.
pub(crate) fn abort_lookup(step: &VideoStep) {
    if let Some(handle) = step.lookup_abort.borrow_mut().take() {
        handle.abort();
    }
}

/// Clear the video preview block back to a pristine state: `close_card`
/// calls this so a non-video add after a video leaves no dead probe state
/// in memory. Hiding alone is not enough — the name row keeps its text,
/// the format rows keep their widgets, and the tools/error rows keep
/// their subtitles.
fn reset_video_step(step: &VideoStep) {
    // No enumeration or lookup survives a close: kill gallery-dl and the
    // probe children instead of letting them run on for a dead card.
    abort_enumeration(step);
    abort_lookup(step);
    step.handoff_captions.borrow_mut().take();
    step.handoff_manifest_hint.borrow_mut().take();
    step.auto_name.borrow_mut().take();
    clear_manifest_preview(step);
    // Drop the format options and the current pick.
    step.options.borrow_mut().clear();
    step.format.set_model(Some(&gtk4::StringList::new(&[])));
    // Name row and the tools/error subtitles keep their last text when
    // only hidden; clear them so nothing stale survives.
    step.name.set_text("");
    // Credentials never survive a close: the password must not sit in the
    // hidden rows waiting for the next card session. Suppressed forgets:
    // closing the card is not the user asking to un-remember the keyring.
    step.suppress_login_forget.set(true);
    step.card_open.set(false);
    step.login_collapsed.set(false);
    step.login_edit_btn.set_visible(false);
    step.signin_needed.set(false);
    step.signin_switch.set_active(false);
    sync_signin_section_visibility(step);
    step.login_remember.set_active(false);
    step.login_username.set_text("");
    step.login_password.set_text("");
    step.suppress_login_forget.set(false);
    step.tools.set_subtitle("");
    step.error.set_subtitle("");
    hide_video_step(step);
    // No lookup survives a close: clear the flag (and unlock the entry)
    // before the entry text is cleared below (its changed handler would
    // otherwise keep the spinner).
    set_looking_up(step, false);
    sync_entry_icon(step);
    // Slide the URL-row action group out: card is closing, gear + X slide back.
    step.action_revealer.set_reveal_child(false);
}

fn show_video_loading(v: &VideoStep) {
    hide_video_step(v);
    clear_manifest_preview(v);
    // A new lookup supersedes any in-flight file enumeration: kill it.
    abort_enumeration(v);
    // The tick morphs into a spinner in place (browser-address-bar style):
    // no separate indicator beside the entry, no layout shift.
    set_looking_up(v, true);
    sync_entry_icon(v);
    // Screen-reader announcement: the spinner alone is silent. Announced on
    // the entry itself — no persistent label change, the entry keeps its name.
    // A static label alone is never spoken: `announce` voices the state change.
    // (gtk-rs names GTK's polite tier `Medium`; there is no `Polite` variant.)
    let looking_up = gettext("Looking up…");
    v.url_entry
        .announce(&looking_up, gtk4::AccessibleAnnouncementPriority::Medium);
}

fn show_video_ready(v: &VideoStep) {
    hide_video_step(v);
    set_looking_up(v, false);
    // Ensure the action revealer is visible: the fresh-preview path reaches
    // here without a show_video_loading (no new lookup to reveal it).
    v.action_revealer.set_visible(true);
    v.action_revealer.set_reveal_child(true);
    v.select_files_btn.set_visible(false);
    v.add_btn.set_icon_name("");
    v.add_btn.remove_css_class("circular");
    v.add_btn.set_tooltip_text(Some(&gettext("Add download")));
    v.add_btn
        .update_property(&[gtk4::accessible::Property::Label(&gettext("Add download"))]);
    v.add_btn.set_label(&gettext("Add"));
    set_submit_action(v);
    v.name.set_visible(true);
    v.revert.set_visible(true);
    v.format.set_visible(true);
    // Reveal after the rows are shown: set_visible(true) first so the
    // SlideDown has a mapped widget to animate (see slide_down_revealer).
    v.group_revealer.set_visible(true);
    v.group_revealer.set_reveal_child(true);
    sync_entry_icon(v);
}

fn show_video_tools_missing(v: &VideoStep, message: &str) {
    hide_video_step(v);
    set_looking_up(v, false);
    // Lookup failed: nothing to add. Slide the Add button out (the
    // child-revealed handler hides it once the animation finishes); the
    // entry carries no icon — Install in the tools row owns recovery.
    v.action_revealer.set_reveal_child(false);
    v.tools.set_subtitle(message);
    v.tools.set_visible(true);
    // Reveal after the row is shown: set_visible(true) first so the
    // SlideDown has a mapped widget to animate (see slide_down_revealer).
    v.group_revealer.set_visible(true);
    v.group_revealer.set_reveal_child(true);
    sync_entry_icon(v);
}

/// Whether the sign-in section is shown at all: only once a need is
/// established (an auth-classified failure or a remembered login). The
/// common anonymous download never shows it. The switch on/off state
/// only governs the credential rows (the revealer), never the box —
/// the switch lives inside the box and must stay reachable.
fn signin_section_visible(needed: bool) -> bool {
    needed
}

/// Apply `signin_section_visible` to the section box.
fn sync_signin_section_visibility(step: &VideoStep) {
    let visible = signin_section_visible(step.signin_needed.get());
    step.signin_box.set_visible(visible);
}

/// Whether an error should auto-reveal the sign-in section: the failure
/// warrants a username/password prompt (see
/// `userpass_signin_warranted`) and the user has not already opened it.
fn should_auto_reveal_signin(message: &str, switch_on: bool) -> bool {
    userpass_signin_warranted(message, switch_on)
}

/// Whether a failure warrants prompting for username/password at all:
/// only when the site/backend actually authenticates that way (never
/// for cookies-only, OAuth, or API-key sites).
fn userpass_signin_warranted(message: &str, switch_on: bool) -> bool {
    !switch_on
        && crate::download_auth::signin_kind_for(message)
            == Some(crate::download_auth::SigninKind::UsernamePassword)
}

pub(crate) fn show_video_error(v: &VideoStep, message: &str) {
    // Classify on the original text (the appended hint contains no needle).
    let reveal_signin = should_auto_reveal_signin(message, v.signin_switch.is_active());
    let auth_required = crate::download_auth::signin_kind_for(message)
        == Some(crate::download_auth::SigninKind::UsernamePassword);
    // Auth-demanding probe failures get the sign-in guidance appended.
    let message = crate::download_auth::with_auth_hint(message.to_string());
    hide_video_step(v);
    set_looking_up(v, false);
    // Lookup failed: nothing to add. Slide the Add button out (the
    // child-revealed handler hides it once the animation finishes); the
    // entry carries no icon — Retry in the error row owns recovery.
    v.action_revealer.set_reveal_child(false);
    v.error.set_subtitle(&message);
    v.error.set_visible(true);
    // Reveal after the row is shown: set_visible(true) first so the
    // SlideDown has a mapped widget to animate (see slide_down_revealer).
    v.group_revealer.set_visible(true);
    v.group_revealer.set_reveal_child(true);
    sync_entry_icon(v);
    // Login-walled pages prompt in place: when the failure says sign-in is
    // required and the section is still off, reveal it and focus Username
    // so the user can enter credentials and Retry. (The switch handler
    // reveals the rows; keyring prefill establishes the same need.)
    // Gated on the card being open: a late error landing after close must
    // not flip switch state into the next open.
    if v.card_open.get() && reveal_signin {
        v.signin_needed.set(true);
        v.signin_switch.set_active(true);
        sync_signin_section_visibility(v);
        v.login_username.grab_focus();
    } else if v.card_open.get() && v.login_collapsed.get() && auth_required {
        // Wrong credentials behind the summary: reopen for correction
        // instead of silently replaying them on Retry.
        expand_signin(v);
    }
}

/// Desensitize the form's Add button while a lookup is in flight (a dead
/// button says so upfront). Every terminal state re-enables it.
pub(crate) fn set_lookup_add(cell: &Rc<RefCell<Option<gtk4::Button>>>, enabled: bool) {
    if let Some(b) = cell.borrow().as_ref() {
        b.set_sensitive(enabled);
    }
}

/// Rebuild the format options from a fresh resolve (tallest first, the
/// preference preselects the closest row) or a single Automatic row when
/// nothing is pinnable. Selection resets — a pin must never carry over.
fn rebuild_format_options(step: &Rc<VideoStep>, info: &crate::video::VideoInfo, preferred: &str) {
    let mut options = Vec::new();
    for opt in &info.formats {
        options.push(FormatOption {
            label: opt.label.to_string(),
            format_id: Some(opt.id.to_string()),
            audio_only: false,
        });
    }
    if options.is_empty() {
        options.push(FormatOption {
            label: gettext("Automatic"),
            format_id: None,
            audio_only: false,
        });
    }
    options.push(FormatOption {
        label: gettext("Audio only"),
        format_id: None,
        audio_only: true,
    });
    let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
    step.format.set_model(Some(&gtk4::StringList::new(&labels)));
    // Options before selection: set_selected fires notify::selected, and the
    // handler reads the options vec.
    *step.options.borrow_mut() = options;
    // default_quality_index is over info.formats; options may be just
    // [Automatic] when nothing is pinnable, so clamp.
    let index = crate::video::default_quality_index(&info.formats, preferred)
        .min(step.options.borrow().len().saturating_sub(1));
    step.format.set_selected(index as u32);
}

/// Retain public-only policy for a resolved child of an untrusted handoff
/// for as long as the Add card remains open.
fn inherit_public_resolution_for_card(step: &VideoStep, parent_url: &str, child_url: &str) -> bool {
    let mut lease_scope = step.public_host_leases.borrow_mut();
    let Some(hosts) = lease_scope.hosts.as_mut() else {
        // The card was closed while this lookup or picker was in flight.
        return false;
    };
    hosts.inherit(parent_url, child_url).is_ok()
}

/// Whether the combo's current pick is the Audio only row.
fn source_referer_for(step: &VideoStep, submitted_url: &str) -> Option<String> {
    value_for_url(step.source_referer.borrow().as_ref(), submitted_url).cloned()
}

/// Permit the transfer-time backend switch only for an opaque URL or `.txt`
/// text-HLS endpoint whose exact browser handoff carried an authenticated hint.
fn should_fallback_to_ytdlp_on_retryable_failure(url: &str, authenticated_hint: bool) -> bool {
    authenticated_hint
        && (crate::manifest_intake::is_text_hls_endpoint_url(url)
            || crate::manifest_intake::is_opaque_manifest_url(url))
}

fn selected_audio_only(step: &VideoStep) -> bool {
    let selected = step.format.selected() as usize;
    step.options
        .borrow()
        .get(selected)
        .map(|o| o.audio_only)
        .unwrap_or(false)
}

/// Enqueue inputs for a probed single: when the row should start and which
/// lookup request produced the title being submitted.
#[derive(Clone, Copy)]
struct SubmitOptions {
    scheduled_at: Option<i64>,
    generation: u64,
}

fn submit_probed_single(
    manager: &Rc<DownloadManager>,
    dest: &Rc<RefCell<String>>,
    close_card: &Rc<dyn Fn()>,
    step: &Rc<VideoStep>,
    lookup_add: &Rc<RefCell<Option<gtk4::Button>>>,
    v: &crate::video::VideoInfo,
    options: SubmitOptions,
) {
    let scheduled_at = options.scheduled_at;
    let generation = options.generation;
    let submitted_url = step.url_entry.text().to_string();
    if !inherit_public_resolution_for_card(step, &submitted_url, &v.page_url) {
        show_video_error(
            step,
            &gettext("The resolved media page could not be verified as a public destination."),
        );
        set_lookup_add(lookup_add, true);
        return;
    }
    // A name auto-seeded by another request is not this video's title: fall
    // back to the title default instead of submitting the other lookup's name.
    let typed = submitted_name(
        step.auto_name.borrow().as_ref(),
        step.name.text().as_str(),
        generation,
        &submitted_url,
    )
    .unwrap_or_default()
    .to_string();
    let audio_only = selected_audio_only(step);
    // Default name from the video title and id; the intake sanitizes it.
    let settings = manager.settings();
    let auto = typed
        .is_empty()
        .then(|| default_name_for(settings, &v.title, audio_only));
    let name = if typed.is_empty() {
        auto
    } else {
        Some(typed.clone())
    };
    // Exact picks pin the format with its height as fallback, so a dropped pin still
    // degrades to the chosen height; audio-only rows drop the pin, and Automatic (no
    // pin) falls back to the global preference. Options and rows share one order.
    let selected = step.format.selected() as usize;
    let format_id = step
        .options
        .borrow()
        .get(selected)
        .and_then(|o| o.format_id.clone());
    let format_id = if audio_only { None } else { format_id };
    let quality = match format_id.clone() {
        Some(id) => v
            .formats
            .iter()
            .find(|opt| id.as_str() == &*opt.id)
            .map(|opt| crate::video::quality_for_height(opt.height).to_string())
            .unwrap_or_else(|| manager.settings().video_quality()),
        None => manager.settings().video_quality(),
    };
    let page_url = v.page_url.clone();
    let referer = source_referer_for(step, &submitted_url);
    let is_live = v.is_live;
    let enqueue_manager = Rc::clone(manager);
    let error_step = Rc::clone(step);
    let error_lookup_add = Rc::clone(lookup_add);
    // close_card drops the card's guarded-host lease, but the queued row only
    // claims its own policy inside the enqueue; keep the lease alive until then.
    let host_lease = step.public_host_leases.borrow().lease_guard();
    let login = match validate_step_login(
        step.signin_switch.is_active(),
        &step.login_username.text(),
        &step.login_password.text(),
    ) {
        Ok(login) => login,
        Err(e) => {
            show_video_error(step, &login_error_text(e));
            set_lookup_add(lookup_add, true);
            return;
        }
    };
    remember_step_login(step);
    enqueue_and_close_async(
        dest,
        close_card,
        scheduled_at,
        move |d| async move {
            let _host_lease = host_lease;
            let result = enqueue_manager
                .enqueue_video_async_batched(
                    &page_url,
                    d.as_deref(),
                    name.as_deref(),
                    crate::media_types::VideoChoices {
                        quality,
                        audio_only,
                        video_format_id: format_id,
                        is_live,
                        playlist_item_id: None,
                    },
                    referer.as_deref(),
                )
                .await;
            // Attach before the batch guard drops: the scheduler must not
            // spawn the first attempt anonymously.
            if let Ok((item, _guard)) = &result {
                item.set_login_credentials(login.clone());
            }
            result
        },
        move |e| {
            show_video_error(&error_step, e);
            set_lookup_add(&error_lookup_add, true);
        },
    );
}

/// Shared UI state for submitting the result of a fresh video-page probe.
struct VideoSubmitContext<'a> {
    manager: &'a Rc<DownloadManager>,
    dest: &'a Rc<RefCell<String>>,
    close_card: &'a Rc<dyn Fn()>,
    step: &'a Rc<VideoStep>,
    lookup_add: &'a Rc<RefCell<Option<gtk4::Button>>>,
    nav: &'a adw::NavigationView,
    /// Request identity of the probe being submitted.
    generation: u64,
}

/// Dispatch a fresh preview to its submit path: singles keep their chosen
/// format, while collections queue their resolved entries. The caller's
/// freshness gate stays.
fn submit_probe(
    context: &VideoSubmitContext<'_>,
    probe: crate::video::ProbeResult,
    scheduled_at: Option<i64>,
    queue_all: bool,
) {
    let manager = context.manager;
    let dest = context.dest;
    let close_card = context.close_card;
    let step = context.step;
    let lookup_add = context.lookup_add;
    let nav = context.nav;
    let generation = context.generation;
    match probe {
        crate::video::ProbeResult::Single(v) => {
            submit_probed_single(
                manager,
                dest,
                close_card,
                step,
                lookup_add,
                &v,
                SubmitOptions {
                    scheduled_at,
                    generation,
                },
            );
        }
        crate::video::ProbeResult::Playlist(pl) => {
            // Preserve the untrusted handoff policy if yt-dlp canonicalized
            // the collection URL to another hostname.
            let submitted_url = step.url_entry.text().to_string();
            if !inherit_public_resolution_for_card(step, &submitted_url, &pl.page_url) {
                show_video_error(
                    step,
                    &gettext(
                        "The resolved collection could not be verified as a public destination.",
                    ),
                );
                set_lookup_add(lookup_add, true);
                return;
            }
            // Collections queue through one playlist owner. Its quality and
            // audio-only choice applies to the entire yt-dlp process, not to
            // individual entries in the file picker.
            let (quality, audio_only) =
                selected_playlist_format(step, &manager.settings().video_quality());
            let login = match validate_step_login(
                step.signin_switch.is_active(),
                &step.login_username.text(),
                &step.login_password.text(),
            ) {
                Ok(login) => login,
                Err(e) => {
                    show_video_error(step, &login_error_text(e));
                    set_lookup_add(lookup_add, true);
                    return;
                }
            };
            push_playlist_items_page(
                nav,
                manager.clone(),
                dest.clone(),
                PlaylistPickerOwner {
                    close_card: close_card.clone(),
                    public_host_leases: Rc::clone(&step.public_host_leases),
                    generation: step.public_host_leases.borrow().generation,
                    referer: source_referer_for(step, &submitted_url),
                    quality,
                    audio_only,
                    login,
                    login_remember: step.login_remember.is_active(),
                },
                pl,
                scheduled_at,
                queue_all,
            );
        }
    }
}

/// Queue a gallery without a second extraction pass. Reuse an exact count
/// only when the fast preview completed below its cap; capped previews remain
/// indeterminate until the download completes cleanly.
fn submit_gallery_all(
    manager: &Rc<DownloadManager>,
    dest: &Rc<RefCell<String>>,
    close_card: &Rc<dyn Fn()>,
    step: &Rc<VideoStep>,
    lookup_add: &Rc<RefCell<Option<gtk4::Button>>>,
    scheduled_at: Option<i64>,
) {
    if step.gallery_queue_in_flight.get() {
        return;
    }
    let (page_url, title, filter, file_count) = match step.gallery_card.borrow().as_ref() {
        Some(card) => {
            let filter = *card.filter.borrow();
            (
                card.url().to_string(),
                step.gallery_info.title().to_string(),
                filter,
                card.exact_file_count(),
            )
        }
        None => {
            show_video_error(
                step,
                &gettext("The gallery preview is no longer available."),
            );
            set_lookup_add(lookup_add, true);
            return;
        }
    };
    let submitted_url = step.url_entry.text().trim().to_string();
    if !inherit_public_resolution_for_card(step, &submitted_url, &page_url) {
        show_video_error(
            step,
            &gettext("The gallery could not be verified as a public destination."),
        );
        set_lookup_add(lookup_add, true);
        return;
    }

    // No second extraction pass: reuse a total only when the fast preview
    // completed below its cap; capped previews remain indeterminate.
    let login = match validate_step_login(
        step.signin_switch.is_active(),
        &step.login_username.text(),
        &step.login_password.text(),
    ) {
        Ok(login) => login,
        Err(e) => {
            show_video_error(step, &login_error_text(e));
            set_lookup_add(lookup_add, true);
            return;
        }
    };
    let generation = step.gallery_queue_generation.get().wrapping_add(1);
    step.gallery_queue_generation.set(generation);
    step.gallery_queue_in_flight.set(true);
    // Keep inherited handoff hosts registered through destination inspection;
    // queue insertion claims its own public-only leases before the card closes.
    let enqueue_host_lease_guard = step.public_host_leases.borrow().lease_guard();

    let referer = source_referer_for(step, &submitted_url);
    remember_step_login(step);
    let settings = manager.settings();
    let job = crate::gallery_argv::GalleryJob {
        item_id: 0,
        page_url,
        referer,
        title,
        file_count,
        dest_dir: std::path::PathBuf::from("."),
        filter,
        cookies_browser: settings.cookies_browser().to_string(),
        login,
        speed_limit: crate::gallery_runner::gallery_speed_limit(settings),
        range: None,
        file_rows: Vec::new(),
    };
    let enqueue_manager = Rc::clone(manager);
    let enqueue_step = Rc::clone(step);
    let error_step = Rc::clone(step);
    let error_lookup_add = Rc::clone(lookup_add);
    let close_step = Rc::clone(step);
    let close_card = Rc::clone(close_card);
    let close_card_after_queue: Rc<dyn Fn()> = Rc::new(move || {
        if close_step.gallery_queue_generation.get() == generation {
            close_step.gallery_queue_in_flight.set(false);
        }
        close_card();
    });
    enqueue_and_close_async(
        dest,
        &close_card_after_queue,
        scheduled_at,
        move |directory| async move {
            let _host_lease_guard = enqueue_host_lease_guard;
            if enqueue_step.gallery_queue_generation.get() != generation
                || !enqueue_step.gallery_queue_in_flight.get()
                || !enqueue_step.is_gallery.get()
            {
                return Err(gettext("The gallery preview is no longer available."));
            }
            let mut job = job;
            job.dest_dir = std::path::PathBuf::from(directory.unwrap_or_else(|| ".".to_string()));
            enqueue_manager.enqueue_gallery_async_batched(&job).await
        },
        move |error| {
            if error_step.gallery_queue_generation.get() != generation {
                return;
            }
            error_step.gallery_queue_in_flight.set(false);
            show_video_error(&error_step, error);
            set_lookup_add(&error_lookup_add, true);
        },
    );
}

/// Report a failed plain-queue fallback on the form: drop the stale probe, log, show the error, re-enable Add.
fn fallback_plain_failed(
    probe: &Rc<RefCell<ProbeState>>,
    step: &Rc<VideoStep>,
    lookup_add: &Rc<RefCell<Option<gtk4::Button>>>,
    url: &str,
    error: &str,
) {
    probe.borrow_mut().info.take();
    tracing::warn!(
        host = %crate::video_probe::page_host(url),
        error = %crate::backend_debug::redact_query_tokens(error),
        "plain fallback failed"
    );
    show_video_error(step, error);
    set_lookup_add(lookup_add, true);
}

/// The destination borrow lives only for the enqueue call: a `dest.borrow()`
/// temporary in a `match` scrutinee would live into the arms, and
/// `close_card()` re-borrows the same cell mutably to reset the destination —
/// panicking with "RefCell already borrowed" on every successful Add.
#[cfg(test)]
pub(crate) fn enqueue_and_close(
    manager: &Rc<DownloadManager>,
    dest: &Rc<RefCell<String>>,
    close_card: &Rc<dyn Fn()>,
    scheduled_at: Option<i64>,
    enqueue: impl FnOnce(Option<&str>) -> Result<DownloadItem, String>,
    on_err: impl FnOnce(&str),
) {
    // Batch guard defers start_next until the Scheduled status is set:
    // without it, the still-Queued item would spawn immediately.
    let _guard = manager.batch_guard();
    let result = {
        let d = dest.borrow();
        enqueue(Some(&d))
    };
    match result {
        Ok(item) => {
            apply_scheduled_at(&item, scheduled_at);
            close_card()
        }
        Err(e) => on_err(&e),
    }
}

pub(crate) fn enqueue_and_close_async<F>(
    dest: &Rc<RefCell<String>>,
    close_card: &Rc<dyn Fn()>,
    scheduled_at: Option<i64>,
    enqueue: impl FnOnce(Option<String>) -> F + 'static,
    on_err: impl FnOnce(&str) + 'static,
) where
    F: std::future::Future<Output = Result<(DownloadItem, crate::download::BatchGuard), String>>
        + 'static,
{
    let dest = Rc::clone(dest);
    let close_card = Rc::clone(close_card);
    glib::spawn_future_local(async move {
        // Own the destination value before awaiting; close_card re-borrows the
        // destination when it resets the form after a successful enqueue.
        let destination = Some(dest.borrow().clone());
        // Preparation runs without a batch open. The intake API opens one only
        // for its synchronous commit and returns the guard so scheduling is set
        // before the queue is allowed to start the row.
        match enqueue(destination).await {
            Ok((item, guard)) => {
                apply_scheduled_at(&item, scheduled_at);
                close_card();
                drop(guard);
            }
            Err(error) => on_err(&error),
        }
    });
}

struct PlainQueueMetadata<'a> {
    captions: Vec<crate::extension_server::Caption>,
    media_mime_type: Option<&'a str>,
}

/// Queue a probed link as a plain file and collapse the card: the fallback when
/// extraction finds no playable media on an unlisted page. `Err` when plain intake rejects the URL.
async fn queue_plain(
    manager: &Rc<DownloadManager>,
    dest: &Rc<RefCell<String>>,
    close_card: &Rc<dyn Fn()>,
    url: &str,
    referer: Option<String>,
    metadata: PlainQueueMetadata<'_>,
    scheduled_at: Option<i64>,
) -> Result<(), String> {
    let destination = Some(dest.borrow().clone());
    // Batch guard defers start_next until the Scheduled status is set.
    let (item, guard) = manager
        .enqueue_async_batched_with_media_mime_type(
            url,
            destination.as_deref(),
            None,
            referer.as_deref(),
            metadata.media_mime_type,
        )
        .await?;
    item.set_handoff_captions(metadata.captions);
    apply_scheduled_at(&item, scheduled_at);
    close_card();
    drop(guard);
    Ok(())
}

struct PlaylistImportRequest {
    manager: Rc<DownloadManager>,
    guarded_child_hosts: PublicHostLeases,
    owner_generation: u64,
    base_dir: String,
    title: String,
    group_title: String,
    page_url: String,
    referer: Option<String>,
    existing_destination: Option<String>,
    chosen: Vec<(usize, crate::media_types::PlaylistItem)>,
    scheduled_at: Option<i64>,
    quality: String,
    audio_only: bool,
    login: Option<crate::download_auth::LoginCredentials>,
    login_remember: bool,
}

struct PlaylistImportOutcome {
    accepted_indices: Vec<usize>,
    skipped_by_host_limit: usize,
}

/// Create or inspect the playlist's dedicated destination away from the GTK
/// context because the selected download folder may be a network mount.
async fn prepare_playlist_destination(
    existing_destination: Option<String>,
    base_dir: String,
    title: String,
) -> Result<String, String> {
    match gio::spawn_blocking(move || {
        let dir = match existing_destination {
            Some(dir) => dir,
            None => crate::file_names::collection_subdir(&base_dir, &title)?,
        };
        let path = std::path::Path::new(&dir);
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotADirectory));
        }
        crate::video_staging::try_dir_file_names(path).map(|_| ())?;
        Ok::<_, std::io::Error>(dir)
    })
    .await
    {
        Ok(Ok(dir)) => Ok(dir),
        Ok(Err(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Err(gettext("The playlist destination folder is invalid"))
        }
        Ok(Err(error)) => {
            tracing::warn!("playlist import directory listing failed: {error}");
            Err(gettext("Could not inspect the download folder"))
        }
        Err(error) => {
            tracing::warn!("playlist import dir setup failed: {error:?}");
            Err(gettext("Could not prepare the download folder"))
        }
    }
}

fn playlist_host_limit_suffix(skipped: usize) -> String {
    ngettext(
        "{n} item was also skipped because the collection exceeded the limit of {limit} distinct hosts.",
        "{n} items were also skipped because the collection exceeded the limit of {limit} distinct hosts.",
        skipped as u32,
    )
    .replace("{n}", &skipped.to_string())
    .replace(
        "{limit}",
        &crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION.to_string(),
    )
}

fn playlist_host_limit_notice(skipped: usize) -> String {
    ngettext(
        "Skipped {n} selected item because the collection exceeded the limit of {limit} distinct hosts.",
        "Skipped {n} selected items because the collection exceeded the limit of {limit} distinct hosts.",
        skipped as u32,
    )
    .replace("{n}", &skipped.to_string())
    .replace(
        "{limit}",
        &crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION.to_string(),
    )
}

/// Apply the selected entries to one playlist owner. This async helper performs
/// filesystem inspection on a blocking worker; its queue mutations still run
/// on the caller's GLib context.
async fn import_playlist_selection(
    request: PlaylistImportRequest,
) -> Result<Option<PlaylistImportOutcome>, String> {
    let PlaylistImportRequest {
        manager,
        guarded_child_hosts,
        owner_generation,
        base_dir,
        title,
        group_title,
        page_url,
        referer,
        existing_destination,
        chosen,
        scheduled_at,
        quality,
        audio_only,
        login,
        login_remember,
    } = request;

    let dir = prepare_playlist_destination(existing_destination, base_dir, title).await?;

    // The card may have been closed while the blocking directory inspection
    // ran. Its lease scope is set to None on close; do not let this stale
    // picker enqueue or reacquire policy entries.
    if !guarded_child_hosts.borrow().is_current(owner_generation) {
        return Ok(None);
    }

    // Keep the import atomic: the one owner and all its passive children enter
    // the queue together, then the scheduler sees one playlist job.
    let _batch = manager.batch_guard();
    let mut failed: Option<String> = None;
    let mut skipped_by_host_limit = 0usize;
    let mut accepted_indices = Vec::with_capacity(chosen.len());
    let mut playlist_files = Vec::with_capacity(chosen.len());

    for (index, entry) in &chosen {
        let item_page_url = crate::video_probe::story_segment_url(&page_url, &entry.id)
            .unwrap_or_else(|| entry.page_url.to_string());
        let inheritance = {
            let mut lease_scope = guarded_child_hosts.borrow_mut();
            if lease_scope.generation != owner_generation {
                Err(crate::download_net::CollectionHostError::UnsafeDestination)
            } else {
                match lease_scope.hosts.as_mut() {
                    Some(seen_hosts) => seen_hosts.inherit(&page_url, &item_page_url),
                    None => Err(crate::download_net::CollectionHostError::UnsafeDestination),
                }
            }
        };

        match inheritance {
            Ok(()) => {}
            Err(crate::download_net::CollectionHostError::TooManyDistinctHosts) => {
                skipped_by_host_limit += 1;
                continue;
            }
            Err(crate::download_net::CollectionHostError::PolicyCapReached) => {
                failed = Some(gettext(
                    "Grab reached its limit for simultaneously protected public download hosts. Retry after another transfer finishes.",
                ));
                break;
            }
            Err(crate::download_net::CollectionHostError::UnsafeDestination) => {
                failed = Some(gettext(
                    "A selected item was rejected because its destination could not be verified as public.",
                ));
                break;
            }
        }

        playlist_files.push(crate::media_types::VideoPlaylistFile {
            id: entry.id.to_string(),
            title: entry.title.to_string(),
            page_url: item_page_url,
            status: crate::download_store::DownloadStatus::Queued,
            progress: 0.0,
            path: None,
        });
        accepted_indices.push(*index);
    }

    if let Some(error) = failed {
        return Err(if skipped_by_host_limit > 0 {
            format!(
                "{error} {}",
                playlist_host_limit_suffix(skipped_by_host_limit)
            )
        } else {
            error
        });
    }

    if !playlist_files.is_empty() {
        let login_host = crate::secret_login::origin_key(&page_url);
        let owner =
            manager.enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
                page_url,
                title: group_title,
                dest_dir: dir,
                files: playlist_files,
                quality,
                audio_only,
                referer,
            })?;
        // Attach while the import's batch guard still defers the spawn.
        owner.set_login_credentials(login.clone());
        if login_remember
            && let Some(login) = login.clone()
            && let Some(host) = login_host
        {
            glib::spawn_future_local(async move {
                crate::secret_login::store(&host, &login).await;
            });
        }
        apply_scheduled_at(&owner, scheduled_at);
    }

    Ok(Some(PlaylistImportOutcome {
        accepted_indices,
        skipped_by_host_limit,
    }))
}

/// Report an import error, restoring the picker for queue-all's off-screen flow.
fn show_playlist_import_error(
    error_caption: &gtk4::Label,
    add_btn: &gtk4::Button,
    nav: &adw::NavigationView,
    picker_page: &adw::NavigationPage,
    queue_all: bool,
    message: &str,
) {
    error_caption.set_text(message);
    error_caption.set_visible(true);
    add_btn.set_sensitive(true);
    if queue_all && crate::window_rows::form_is_visible(nav) {
        nav.push(picker_page);
    }
}

fn push_playlist_items_page(
    nav: &adw::NavigationView,
    manager: Rc<DownloadManager>,
    dest_dir: Rc<RefCell<String>>,
    owner: PlaylistPickerOwner,
    playlist: crate::media_types::PlaylistInfo,
    scheduled_at: Option<i64>,
    queue_all: bool,
) {
    // Only the form opens a picker: auto-add can resolve a playlist while the
    // user is already in the gallery or torrent picker, and a second page
    // would stack on it.
    if !crate::window_rows::form_is_visible(nav) {
        return;
    }

    let count = playlist.items.len();
    let truncated = crate::video_probe::playlist_truncated(&playlist);
    let titles = playlist
        .items
        .iter()
        .map(|item| item.title.to_string())
        .collect::<Vec<_>>();
    let grid = GalleryGrid::new();
    grid.append(&titles);

    let list_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .build();
    list_box.set_margin_top(12);
    list_box.set_margin_bottom(12);
    list_box.set_margin_start(12);
    list_box.set_margin_end(12);
    if truncated {
        let notice = gtk4::Label::builder()
            .label(
                gettext("Showing the first {n} of {total}")
                    .replace("{n}", &count.to_string())
                    .replace("{total}", &playlist.total.to_string()),
            )
            .css_classes(["dimmed", "caption"])
            .halign(gtk4::Align::Start)
            .build();
        list_box.append(&notice);
    }
    list_box.append(grid.widget());
    let error_caption = gtk4::Label::builder()
        .label("")
        .css_classes(["error", "caption"])
        .halign(gtk4::Align::Start)
        .visible(false)
        .build();
    list_box.append(&error_caption);

    let toolbar = adw::ToolbarView::new();
    let format_picker = playlist_format_picker(&owner.quality, owner.audio_only);
    let format_picker_widget: gtk4::Widget = format_picker.clone().upcast();
    let (header, _count_label) = picker_header(
        nav,
        &playlist.title,
        &playlist_count_label(playlist.kind, count),
        Some(&format_picker_widget),
    );
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&list_box));
    let (action_bar, select_all_btn, select_none_btn, add_btn) = selection_action_bar();
    toolbar.add_bottom_bar(&action_bar);
    let picker_page = adw::NavigationPage::builder()
        .tag("playlist")
        .title(&*playlist.title)
        .child(&toolbar)
        .build();
    picker_enter_confirms(&picker_page, &add_btn);

    grid.wire_selection_bar(&select_all_btn, &select_none_btn, &add_btn, |n| {
        ngettext("_Queue {} item", "_Queue {} items", n as u32).replace("{}", &n.to_string())
    });

    let nav_on_error = nav.downgrade();
    let picker_page_on_error = picker_page.downgrade();
    let guarded_child_hosts = Rc::clone(&owner.public_host_leases);
    let owner_generation = owner.generation;
    let referer = owner.referer.clone();
    let close_card_on_success = Rc::downgrade(&owner.close_card);
    let preferred_quality = owner.quality.clone();
    let format_picker_for_import = format_picker.downgrade();
    let grid_for_import = grid.clone();
    let error_caption_for_import = error_caption.downgrade();
    add_btn.connect_clicked(move |add_btn| {
        // Enter emits clicked directly, bypassing sensitivity, so guard against
        // a second import while the previous selection is being committed.
        if !add_btn.is_sensitive() {
            return;
        }
        // Weak captures where the handler would otherwise keep the picker
        // page alive: it lives on the page's Add button. The grid stays
        // strong, but it holds only a weak Add button (wire_selection_bar),
        // so it is released together with this handler.
        let Some(format_picker) = format_picker_for_import.upgrade() else {
            return;
        };
        let Some(error_caption) = error_caption_for_import.upgrade() else {
            return;
        };
        let Some(nav) = nav_on_error.upgrade() else {
            return;
        };
        let Some(picker_page) = picker_page_on_error.upgrade() else {
            return;
        };
        let Some(close_card) = close_card_on_success.upgrade() else {
            return;
        };

        let picked: std::collections::HashSet<usize> =
            grid_for_import.selected_indices().into_iter().collect();
        let chosen: Vec<(usize, crate::media_types::PlaylistItem)> = playlist
            .items
            .iter()
            .enumerate()
            .filter(|(index, _)| picked.contains(index))
            .map(|(index, item)| (index, item.clone()))
            .collect();
        if chosen.is_empty() {
            error_caption.set_text(&gettext("Select at least one item"));
            error_caption.set_visible(true);
            return;
        }

        // Re-imports use the original owner folder even if the extractor's
        // collection title has changed since the first selection.
        let page_url = playlist.page_url.clone();
        let (quality, audio_only) =
            selected_playlist_format_row(&format_picker, &preferred_quality);
        let request = PlaylistImportRequest {
            manager: manager.clone(),
            guarded_child_hosts: guarded_child_hosts.clone(),
            owner_generation,
            base_dir: manager.resolve_dir(Some(&dest_dir.borrow())),
            title: playlist.title.to_string(),
            group_title: playlist.title.to_string(),
            page_url: page_url.to_string(),
            referer: referer.clone(),
            existing_destination: manager.video_playlist_destination_for_url(&page_url),
            chosen,
            scheduled_at,
            quality,
            audio_only,
            login: owner.login.clone(),
            login_remember: owner.login_remember,
        };

        // Disable the button while the import is in flight.
        add_btn.set_sensitive(false);
        let grid = grid_for_import.clone();
        let add_btn = add_btn.clone();
        glib::spawn_future_local(async move {
            match import_playlist_selection(request).await {
                Err(error) => show_playlist_import_error(
                    &error_caption,
                    &add_btn,
                    &nav,
                    &picker_page,
                    queue_all,
                    &error,
                ),
                Ok(None) => {}
                Ok(Some(outcome)) => {
                    for index in outcome.accepted_indices {
                        grid.unselect(index);
                    }
                    if outcome.skipped_by_host_limit > 0 {
                        show_playlist_import_error(
                            &error_caption,
                            &add_btn,
                            &nav,
                            &picker_page,
                            queue_all,
                            &playlist_host_limit_notice(outcome.skipped_by_host_limit),
                        );
                    } else {
                        close_card();
                    }
                }
            }
        });
    });

    if queue_all {
        // GalleryGrid::append selects every entry. Reuse the importer while
        // keeping the picker off-screen unless an error needs user attention.
        add_btn.emit_clicked();
    } else {
        // Explicit Select files mode requires confirmation.
        nav.push(&picker_page);
    }
}

/// Torrent intake presents a selection page when the user explicitly requests one.
fn push_torrent_picker_page(
    context: PickerContext<'_>,
    scheduled_at: Rc<Cell<Option<i64>>>,
    selection: TorrentPickerSelection,
) {
    let PickerContext {
        nav,
        manager,
        dest_dir,
        close_card,
    } = context;
    let TorrentPickerSelection {
        file_name,
        source,
        entries,
    } = selection;
    if !crate::window_rows::form_is_visible(nav) {
        return;
    }

    // The file count lives in the compact header; the group needs no title.
    let file_count = ngettext("{} file", "{} files", entries.len() as u32)
        .replace("{}", &entries.len().to_string());
    // Rows carry the display path; the old pill loop never rendered the
    // size sub either.
    let titles = entries
        .iter()
        .map(|e| e.display_path.clone())
        .collect::<Vec<_>>();
    let grid = GalleryGrid::new();
    grid.append(&titles);

    let list_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .build();
    // HIG padding between the grid and the scrolled viewport edges.
    list_box.set_margin_top(12);
    list_box.set_margin_bottom(12);
    list_box.set_margin_start(12);
    list_box.set_margin_end(12);
    // Same natural-height, capped-scrolling behavior as the playlist picker;
    // captions stay outside the scroll area.
    list_box.append(grid.widget());
    let error_caption = gtk4::Label::builder()
        .label("")
        .css_classes(["error", "caption"])
        .halign(gtk4::Align::Start)
        .visible(false)
        .build();
    list_box.append(&error_caption);

    let toolbar = adw::ToolbarView::new();
    // Same compact header as the playlist picker: back + file name + count.
    let (header, _count_label) = picker_header(nav, &file_name, &file_count, None);
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&list_box));
    // HIG selection mode: the selection's actions live in a bottom
    // action bar, not the header. Back pops the page (cancels).
    let (action_bar, select_all_btn, select_none_btn, add_btn) = selection_action_bar();
    toolbar.add_bottom_bar(&action_bar);
    let picker_page = adw::NavigationPage::builder()
        .tag("torrent")
        .title(&file_name)
        .child(&toolbar)
        .build();
    picker_enter_confirms(&picker_page, &add_btn);

    // All files are selected initially; the user can deselect before Add.
    // Same as the playlist picker: the action counts the live selection.
    grid.wire_selection_bar(&select_all_btn, &select_none_btn, &add_btn, |n| {
        ngettext("_Add {} file", "_Add {} files", n as u32).replace("{}", &n.to_string())
    });

    {
        let close_card = Rc::downgrade(&close_card);
        let grid = grid.clone();
        let error_caption = error_caption.downgrade();
        add_btn.connect_clicked(move |add_btn| {
            // Weak refs: this handler lives on the Add button inside the
            // picker page, so strong captures would cycle through the page.
            let Some(close_card) = close_card.upgrade() else {
                return;
            };
            let Some(error_caption) = error_caption.upgrade() else {
                return;
            };
            let selected: Vec<usize> = grid.selected_indices();
            if selected.is_empty() {
                error_caption.set_text(&gettext("Select at least one file"));
                error_caption.set_visible(true);
                return;
            }
            // All files are selected by default, so None queues the whole
            // torrent without applying an only-files filter.
            let only = (selected.len() < grid.len()).then_some(selected);
            let error_caption_on_error = error_caption.clone();
            add_btn.set_sensitive(false);
            let add_btn_on_error = add_btn.clone();
            let enqueue_manager = Rc::clone(&manager);
            let enqueue_name = file_name.clone();
            let enqueue_source = source.clone();
            enqueue_and_close_async(
                &dest_dir,
                &close_card,
                scheduled_at.get(),
                move |d| async move {
                    match enqueue_source {
                        TorrentPickerSource::File { bytes } => {
                            enqueue_manager
                                .enqueue_torrent_file_async_batched(
                                    bytes,
                                    &enqueue_name,
                                    d.as_deref(),
                                    only,
                                )
                                .await
                        }
                        TorrentPickerSource::Magnet { url } => {
                            if enqueue_manager.has_nonterminal_url(&url) {
                                return Err(gettext("Torrent is already in the queue"));
                            }
                            // A removed row can leave a staged filter behind;
                            // clear it before applying this confirmation's choice.
                            crate::torrent::drop_selection(&url);
                            if let Some(selection) = only {
                                crate::torrent::stage_selection(&url, selection);
                            }
                            let result = enqueue_manager
                                .enqueue_async_batched(
                                    &url,
                                    d.as_deref(),
                                    Some(&enqueue_name),
                                    None,
                                )
                                .await;
                            if result.is_err() {
                                crate::torrent::drop_selection(&url);
                            }
                            result
                        }
                    }
                },
                move |e| {
                    add_btn_on_error.set_sensitive(true);
                    error_caption_on_error.set_text(e);
                    error_caption_on_error.set_visible(true);
                },
            );
        });
    }

    // Explicit file selection always requires confirmation, even for one file.
    nav.push(&picker_page);
}

fn wire_torrent_picker(
    torrent_btn: &gtk4::Button,
    manager: Rc<DownloadManager>,
    dest_dir: Rc<RefCell<String>>,
    close_card: Rc<dyn Fn()>,
    nav: &adw::NavigationView,
    torrent_row: adw::ActionRow,
    scheduled_at: Rc<Cell<Option<i64>>>,
) {
    let nav_weak = nav.downgrade();
    let torrent_row_weak = torrent_row.downgrade();
    let close_card_weak = Rc::downgrade(&close_card);
    let scheduled_at_c = Rc::clone(&scheduled_at);
    let picker_in_flight = Rc::new(Cell::new(false));
    let picker_in_flight_c = Rc::clone(&picker_in_flight);
    torrent_btn.connect_clicked(move |torrent_btn| {
        let Some(picker_guard) = TorrentPickerGuard::acquire(&picker_in_flight_c) else {
            return;
        };
        // Weak captures: the handler lives on the form's torrent button, so
        // strong refs to the widgets around it would cycle through the page.
        let Some(nav) = nav_weak.upgrade() else {
            return;
        };
        let Some(torrent_row) = torrent_row_weak.upgrade() else {
            return;
        };
        let Some(close_card) = close_card_weak.upgrade() else {
            return;
        };
        let torrent_btn = torrent_btn.clone();
        let m = manager.clone();
        let dd = dest_dir.clone();
        let scheduled_at = Rc::clone(&scheduled_at_c);
        // A fresh pick clears the previous row-level error.
        clear_field_error(&torrent_row);
        glib::spawn_future_local(async move {
            let _picker_guard = picker_guard;
            let filter = gtk4::FileFilter::new();
            filter.set_name(Some(&gettext("Torrent files")));
            filter.add_mime_type("application/x-bittorrent");
            filter.add_pattern("*.torrent");
            let filters = gio::ListStore::new::<gtk4::FileFilter>();
            filters.append(&filter);
            let picker = gtk4::FileDialog::builder()
                .title(gettext("Choose torrent file"))
                .accept_label(gettext("Add Torrent"))
                .filters(&filters)
                .build();
            let Ok(file) = picker.open_future(None::<&gtk4::Window>).await else {
                return; // dismissed
            };
            let name = file
                .basename()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "download.torrent".to_string());
            let Some(path) = file.path() else {
                set_field_error(&torrent_row, &gettext("Could not read that .torrent file"));
                return;
            };
            // Read and parse off the GTK thread: a large multi-file torrent
            // must not stall the main loop.
            let loaded =
                gio::spawn_blocking(move || crate::torrent::load_torrent_file(&path)).await;
            let (bytes, _, entries) = match loaded {
                Ok(Ok(data)) => data,
                Ok(Err(e)) => {
                    set_field_error(&torrent_row, &e.to_string());
                    return;
                }
                Err(e) => {
                    tracing::warn!(error = ?e, "torrent read/parse worker failed");
                    set_field_error(&torrent_row, &gettext("Could not read that .torrent file"));
                    return;
                }
            };
            if entries.len() <= 1 {
                torrent_btn.set_sensitive(false);
                let enqueue_manager = Rc::clone(&m);
                let torrent_btn_on_error = torrent_btn.clone();
                enqueue_and_close_async(
                    &dd,
                    &close_card,
                    scheduled_at.get(),
                    move |d| async move {
                        enqueue_manager
                            .enqueue_torrent_file_async_batched(bytes, &name, d.as_deref(), None)
                            .await
                    },
                    move |e| {
                        torrent_btn_on_error.set_sensitive(true);
                        set_field_error(&torrent_row, e);
                    },
                );
                return;
            }
            push_torrent_picker_page(
                PickerContext {
                    nav: &nav,
                    manager: m,
                    dest_dir: dd,
                    close_card,
                },
                scheduled_at,
                TorrentPickerSelection {
                    file_name: name,
                    source: TorrentPickerSource::File { bytes },
                    entries,
                },
            );
        });
    });
}

/// Validation error state lives on the field itself: the error class +
/// tooltip for sighted users, and an accessible description so screen readers
/// announce it too (tooltips are never announced). Set and cleared together —
/// a stale description must never outlive the visible error.
fn set_field_error(field: &impl IsA<gtk4::Widget>, message: &str) {
    let field = field.upcast_ref::<gtk4::Widget>();
    field.add_css_class("error");
    field.set_tooltip_text(Some(message));
    field.update_property(&[gtk4::accessible::Property::Description(message)]);
}

fn clear_field_error(field: &impl IsA<gtk4::Widget>) {
    let field = field.upcast_ref::<gtk4::Widget>();
    field.remove_css_class("error");
    field.set_tooltip_text(None);
    field.update_property(&[gtk4::accessible::Property::Description("")]);
}

fn show_video_playlist(
    v: &VideoStep,
    playlist: &crate::media_types::PlaylistInfo,
    preferred_quality: &str,
) {
    // The card selector configures Queue All; the picker repeats the choice so
    // Select files and auto-add can change it before confirmation.
    hide_video_step(v);
    set_looking_up(v, false);
    let labels = playlist_format_labels();
    let label_refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
    v.playlist_format
        .set_model(Some(&gtk4::StringList::new(&label_refs)));
    let selected = crate::media_types::quality_index(preferred_quality);
    v.playlist_format
        .set_selected(u32::try_from(selected).unwrap_or(0));
    v.playlist_format.set_visible(true);
    v.group_revealer.set_visible(true);
    v.group_revealer.set_reveal_child(true);
    v.select_files_btn.set_label(&gettext("Select files"));
    v.select_files_btn.set_sensitive(true);
    v.select_files_btn.set_visible(true);
    let queue_label = if crate::video_probe::playlist_truncated(playlist) {
        gettext("Queue first {shown} of {total} items")
            .replace("{shown}", &playlist.items.len().to_string())
            .replace("{total}", &playlist.total.to_string())
    } else {
        gettext("Queue all items")
    };
    v.add_btn.set_label("");
    v.add_btn.set_icon_name("object-select-symbolic");
    v.add_btn.add_css_class("circular");
    v.add_btn.set_tooltip_text(Some(&queue_label));
    v.add_btn
        .update_property(&[gtk4::accessible::Property::Label(&queue_label)]);
    set_queue_all_action(v);
    v.action_revealer.set_visible(true);
    v.action_revealer.set_reveal_child(true);
    sync_entry_icon(v);
}

/// Build the shared playlist-format labels in model order.
fn playlist_format_labels() -> Vec<String> {
    let mut labels = crate::video::quality_labels();
    labels.push(gettext("Audio only"));
    labels
}

/// Create the compact playlist format dropdown from the current card choice.
fn playlist_format_picker(preferred_quality: &str, audio_only: bool) -> gtk4::DropDown {
    let labels = playlist_format_labels();
    let label_refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
    let picker = gtk4::DropDown::from_strings(&label_refs);
    let selected = if audio_only {
        crate::media_types::VIDEO_QUALITY_VALUES.len()
    } else {
        crate::media_types::quality_index(preferred_quality)
    };
    picker.set_selected(u32::try_from(selected).unwrap_or(0));
    picker.set_size_request(128, -1);
    let accessible_label = gettext("Media format");
    picker.set_tooltip_text(Some(&accessible_label));
    picker.update_property(&[gtk4::accessible::Property::Label(&accessible_label)]);
    picker.add_css_class(PLAYLIST_FORMAT_PICKER_CLASS);
    picker
}

/// Map the collection quality combo to the persisted playlist job choice.
/// Audio-only does not use a quality cap, so retain the current preference.
fn playlist_format_choice(index: usize, preferred_quality: &str) -> (String, bool) {
    // Keep the full shared quality ladder, including Best, followed by
    // Audio only. An invalid/unselected index preserves the saved preference.
    let audio_index = crate::media_types::VIDEO_QUALITY_VALUES.len();
    let audio_only = index == audio_index;
    let quality_index = if index < audio_index {
        index
    } else {
        crate::media_types::quality_index(preferred_quality)
    };
    let quality = crate::media_types::quality_value(quality_index);
    (quality.to_string(), audio_only)
}

fn selected_playlist_format_row(
    picker: &gtk4::DropDown,
    preferred_quality: &str,
) -> (String, bool) {
    let selected = usize::try_from(picker.selected()).unwrap_or(usize::MAX);
    playlist_format_choice(selected, preferred_quality)
}

fn selected_playlist_format(step: &VideoStep, preferred_quality: &str) -> (String, bool) {
    let selected = usize::try_from(step.playlist_format.selected()).unwrap_or(usize::MAX);
    playlist_format_choice(selected, preferred_quality)
}

/// The New Download card's open state, decoupled from the widgets: every
/// flip notifies one listener, so the header `+` toggle mirrors closes
/// from Escape, a successful add, or the toggle itself — not just its own
/// clicks. Widget-free so the notify-on-flip protocol is unit-testable
/// (widget creation segfaults headless, so CI can't cover it there).
/// Fired on every open-state flip with the new state.
type OnFlip = Rc<dyn Fn(bool)>;

#[derive(Default)]
struct OpenState {
    open: Cell<bool>,
    on_flip: RefCell<Option<OnFlip>>,
}

impl OpenState {
    /// Set the state; the listener fires only on an actual flip, so a
    /// redundant open (focus grab on an already-open card) stays silent.
    fn set(&self, open: bool) {
        if self.open.get() == open {
            return;
        }
        self.open.set(open);
        if let Some(cb) = self.on_flip.borrow().as_ref() {
            cb(open);
        }
    }

    fn is_open(&self) -> bool {
        self.open.get()
    }

    /// The single state mirror (the header toggle). Replaces any previous.
    fn set_on_flip(&self, cb: impl Fn(bool) + 'static) {
        *self.on_flip.borrow_mut() = Some(Rc::new(cb));
    }
}

/// Handle for the inline New Download card: the widget to pin under the
/// header plus the open/toggle entry points the header button, the
/// empty-state button, the `add-download` action, and application-open URLs
/// all share. Cheap to clone; all state lives in the captured `Rc`s.
#[derive(Clone)]
pub struct AddCard {
    widget: gtk4::Widget,
    nav: adw::NavigationView,
    public_host_leases: PublicHostLeases,
    open: AddCardOpen,
    toggle: Rc<dyn Fn()>,
    open_torrent_picker: TorrentPickerOpener,
    state: Rc<OpenState>,
}

impl AddCard {
    /// The card widget, placed above the view stack in the window content.
    pub fn widget(&self) -> &gtk4::Widget {
        &self.widget
    }

    /// The card's navigation stack (form plus picker pages), so the window
    /// can react to a picker page becoming visible.
    pub fn navigation(&self) -> &adw::NavigationView {
        &self.nav
    }

    /// Reveal a browser URL with its validated, session-only metadata.
    /// Each candidate is bound to the exact URL and never persisted.
    pub(crate) fn open_with_captions(
        &self,
        initial_url: Option<String>,
        referer: Option<String>,
        captions: Vec<crate::extension_server::Caption>,
        manifest_hint: Option<crate::extension_server::ManifestHint>,
    ) {
        let referer = referer.as_deref().and_then(crate::referrer::origin_only);
        self.public_host_leases.borrow_mut().activate();
        (self.open)(initial_url, referer, captions, manifest_hint)
    }

    /// Shared toggle for every New Download affordance (header `+`,
    /// Ctrl+N, the empty-state pill): reveal a fresh card, or retract the
    /// open one (which resets it, like the header toggle/Escape).
    pub fn toggle(&self) {
        (self.toggle)()
    }

    /// Whether the card is currently revealed.
    pub fn is_open(&self) -> bool {
        self.state.is_open()
    }

    /// Mirror the card's open state onto the header `+` toggle: fires on
    /// every flip, whichever path caused it.
    pub fn set_on_state_changed(&self, cb: impl Fn(bool) + 'static) {
        self.state.set_on_flip(cb);
    }

    /// Transfer an untrusted browser-handoff host lease to this card.
    /// It is released together with all other card leases on close/reset.
    pub(crate) fn retain_public_resolution_lease(
        &self,
        lease: Arc<crate::download_net::PublicResolutionLease>,
    ) {
        let host = lease.host().to_string();
        let mut scope = self.public_host_leases.borrow_mut();
        scope.activate();
        if let Some(hosts) = scope.hosts.as_mut()
            && !hosts.contains(&host)
        {
            // One caller (e.g. sequential unauthenticated handoffs on
            // the still-open card) must not grow this scope without
            // bound and starve the process-wide registry. The refused
            // lease drops here, releasing its global reference.
            if hosts.len() >= crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION {
                tracing::warn!(host = %host, "card public-host lease scope is full; refusing additional handoff host");
                return;
            }
            hosts.insert(host, lease);
        }
    }

    /// Push the multi-file torrent picker for an already-read .torrent
    /// (drag-and-drop / Open With), revealing the card first.
    pub fn open_torrent_picker(
        &self,
        file_name: String,
        bytes: Vec<u8>,
        entries: Vec<crate::torrent::TorrentFileEntry>,
    ) {
        self.public_host_leases.borrow_mut().activate();
        (self.open_torrent_picker)(file_name, bytes, entries)
    }
}

/// A SlideDown revealer that owns its visibility: starts hidden, and hides
/// Itself once the slide-up finishes (a collapsed revealer keeps occupying
/// the parent box's spacing otherwise). Callers reveal with
/// `set_visible(true)` + `set_reveal_child(true)` and collapse with
/// `set_reveal_child(false)`; the child-revealed handler below does the
/// rest. Used by the options, preview-block, and schedule sections (vertical
/// slides) and the URL-row action slot (horizontal slide).
fn slide_revealer(transition: gtk4::RevealerTransitionType) -> gtk4::Revealer {
    let revealer = gtk4::Revealer::builder()
        .transition_type(transition)
        .reveal_child(false)
        .build();
    revealer.set_visible(false);
    revealer.connect_child_revealed_notify(|r| {
        r.set_visible(r.is_child_revealed());
    });
    revealer
}

/// Slide-down variant of [`slide_revealer`] for the vertical sections.
fn slide_down_revealer() -> gtk4::Revealer {
    slide_revealer(gtk4::RevealerTransitionType::SlideDown)
}

/// Controls belonging to the URL-entry row and its adjacent options revealer.
struct UrlControls {
    url_bar: gtk4::Box,
    url_entry: gtk4::Entry,
    spinner_paintable: adw::SpinnerPaintable,
    select_files_btn: gtk4::Button,
    add_btn: gtk4::Button,
    action_revealer: gtk4::Revealer,
    cancel_btn: gtk4::Button,
    opts_revealer: gtk4::Revealer,
}

fn build_url_controls() -> UrlControls {
    // URL bar: plain GtkEntry (entry styling, 6px corners) with the action
    // buttons beside it — AdwEntryRow would render card styling (12px).
    // The tick lives inside the entry as the secondary icon (the established
    // GtkEntry icon API): it looks up the URL. The collection actions slide
    // in after lookup through the existing GtkRevealer transition.
    let url_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    let url_entry = gtk4::Entry::builder()
        .placeholder_text(gettext("Paste a download link"))
        .hexpand(true)
        .build();
    url_entry.set_input_purpose(gtk4::InputPurpose::Url);
    // Tick icon inside the entry: managed by sync_entry_icon (tick while
    // idle with text, spinner paintable while looking up, none otherwise).
    // Icon-press submits like Enter. Entry starts empty, so no icon initially.
    url_bar.append(&url_entry);
    // Spinner paintable for the entry's secondary icon slot, animated by
    // the entry's own frame clock.
    let spinner_paintable = adw::SpinnerPaintable::new(Some(&url_entry));
    // Multi-file collections expose two actions: a text Select files button
    // followed by the circular Queue all button. Single-media results hide
    // Select files and turn the latter into the normal labeled Add action.
    let select_files_btn = gtk4::Button::builder()
        .label(gettext("Select files"))
        .css_classes(["suggested-action"])
        .tooltip_text(gettext("Choose which files to download"))
        .valign(gtk4::Align::Center)
        .visible(false)
        .build();
    select_files_btn
        .update_property(&[gtk4::accessible::Property::Label(&gettext("Select files"))]);
    let add_btn = gtk4::Button::builder()
        .icon_name("object-select-symbolic")
        .tooltip_text(gettext("Queue all files"))
        .css_classes(["suggested-action", "circular"])
        .valign(gtk4::Align::Center)
        .build();
    add_btn.update_property(&[gtk4::accessible::Property::Label(&gettext(
        "Queue all files",
    ))]);
    // Keep the existing SlideRight GtkRevealer: the two collection actions
    // appear together, before the gear and close controls.
    let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    actions.append(&select_files_btn);
    actions.append(&add_btn);
    let action_revealer = slide_revealer(gtk4::RevealerTransitionType::SlideRight);
    action_revealer.set_child(Some(&actions));
    url_bar.append(&action_revealer);
    // Gear toggle for the download options: the HIG settings icon
    // (emblem-system-symbolic), bound to the options revealer below.
    let opts_toggle = gtk4::ToggleButton::builder()
        .icon_name("emblem-system-symbolic")
        .tooltip_text(gettext("Download options"))
        .valign(gtk4::Align::Center)
        .build();
    opts_toggle.update_property(&[gtk4::accessible::Property::Label(&gettext(
        "Download options",
    ))]);
    url_bar.append(&opts_toggle);
    // Dismissal X: closes the card (the header `+` toggle and Escape do the
    // same; the X is the in-row affordance).
    let cancel_btn = gtk4::Button::builder()
        .icon_name("window-close-symbolic")
        .css_classes(["flat", "circular"])
        .tooltip_text(gettext("Cancel"))
        .valign(gtk4::Align::Center)
        .build();
    cancel_btn.update_property(&[gtk4::accessible::Property::Label(&gettext("Cancel"))]);
    url_bar.append(&cancel_btn);

    // Download options live in a revealer directly under the URL row: the
    // card opens compact, one tap on the gear reveals file name, torrent,
    // and destination inline.
    let opts_revealer = slide_down_revealer();
    // Explicit handler (not a property binding): visible comes first so
    // the slide-down still animates — a reveal set while hidden would
    // just snap open — and the revealer is only hidden once the slide-up
    // finishes, since hiding it eagerly would kill that animation too.
    {
        let revealer = opts_revealer.clone();
        opts_toggle.connect_toggled(move |toggle| {
            let active = toggle.is_active();
            if active {
                revealer.set_visible(true);
            }
            revealer.set_reveal_child(active);
        });
    }

    UrlControls {
        url_bar,
        url_entry,
        spinner_paintable,
        select_files_btn,
        add_btn,
        action_revealer,
        cancel_btn,
        opts_revealer,
    }
}

const SUPPORT_TOOLS_INSTALL_BUTTON_CLASS: &str = "grab-support-tools-install";

/// Build the video/gallery preview group and its state shared by lookup handlers.
fn build_video_preview(
    url_entry: &gtk4::Entry,
    spinner_paintable: adw::SpinnerPaintable,
    action_revealer: &gtk4::Revealer,
    select_files_btn: &gtk4::Button,
    add_btn: &gtk4::Button,
    public_host_leases: PublicHostLeases,
) -> (
    Rc<VideoStep>,
    gtk4::Revealer,
    gtk4::Button,
    gtk4::Button,
    gtk4::Box,
) {
    // Video preview block: hidden until a lookup runs; exactly one state shows.
    // HIG AdwPreferencesGroup: title/description are built-in, rows get the
    // 12px internal margins natively.
    let video_group = adw::PreferencesGroup::new();
    let video_name = adw::EntryRow::builder().title(gettext("File name")).build();
    let video_revert_btn = gtk4::Button::builder()
        .icon_name("edit-undo-symbolic")
        .css_classes(["flat"])
        .tooltip_text(gettext("Revert to Title"))
        .valign(gtk4::Align::Center)
        .build();
    video_revert_btn.update_property(&[gtk4::accessible::Property::Label(&gettext(
        "Revert to Title",
    ))]);
    video_name.add_suffix(&video_revert_btn);
    video_group.add(&video_name);
    // Native manifest representation selector. Choices are ordered highest-first;
    // the configured quality preference selects the closest representation.
    let manifest_format = adw::ComboRow::builder()
        .title(gettext("Video variant"))
        .build();
    manifest_format.set_visible(false);
    video_group.add(&manifest_format);
    let manifest_audio_format = adw::ComboRow::builder()
        .title(gettext("Audio track"))
        .build();
    manifest_audio_format.set_visible(false);
    video_group.add(&manifest_audio_format);
    let video_format = adw::ComboRow::builder()
        .title(gettext("Media format"))
        .build();
    video_group.add(&video_format);
    let playlist_format = adw::ComboRow::builder()
        .title(gettext("Media format"))
        .build();
    playlist_format.set_visible(false);
    video_group.add(&playlist_format);
    let video_tools = adw::ActionRow::builder()
        .title(gettext("Support tools"))
        // Subtitles carry raw tool errors: never parse them as Pango markup.
        .use_markup(false)
        .build();
    let video_install_btn = gtk4::Button::builder()
        .label(gettext("Install"))
        .valign(gtk4::Align::Center)
        .tooltip_text(gettext("Download the yt-dlp support tools"))
        .build();
    video_install_btn.add_css_class(SUPPORT_TOOLS_INSTALL_BUTTON_CLASS);
    // Whole-row click hits Install (same pattern as the torrent row below).
    video_tools.set_activatable_widget(Some(&video_install_btn));
    video_tools.add_suffix(&video_install_btn);
    video_group.add(&video_tools);
    // Probe-error state: an ActionRow in the group (4.4.4 pattern) — the
    // message goes in the subtitle, Retry is a suffix.
    // Subtitles carry raw tool errors: never parse them as Pango markup.
    let video_error = adw::ActionRow::builder()
        .title(gettext("Couldn't load the media preview"))
        .use_markup(false)
        .build();
    let video_retry_btn = gtk4::Button::builder()
        .label(gettext("Retry"))
        .valign(gtk4::Align::Center)
        .build();
    video_error.add_suffix(&video_retry_btn);
    video_error.set_visible(false);
    video_group.add(&video_error);
    // Collection row under the URL bar: the gallery title and its file
    // counts, with the media-type filter beside them. Hidden for videos.
    let gallery_info = adw::ActionRow::builder()
        .title(gettext("Gallery"))
        .use_markup(false)
        .build();
    gallery_info.set_visible(false);
    // Gallery-dl filter (All/Images/Videos): queue-all and the file picker
    // both read the card's filter, so this control only exposes that state.
    let gallery_filter = adw::ToggleGroup::new();
    for (name, label) in [
        ("all", gettext("All")),
        ("images", gettext("Images")),
        ("videos", gettext("Videos")),
    ] {
        let toggle = adw::Toggle::builder().name(name).label(&label).build();
        gallery_filter.add(toggle);
    }
    gallery_filter.set_active_name(Some("all"));
    gallery_filter
        .dynamic_cast_ref::<gtk4::Accessible>()
        .expect("AdwToggleGroup implements GtkAccessible")
        .update_property(&[gtk4::accessible::Property::Label(&gettext(
            "Filter gallery by type",
        ))]);
    // The wrapper owns visibility; the group stays visible inside it.
    let filter_wrap = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    filter_wrap.set_valign(gtk4::Align::Center);
    filter_wrap.append(&gallery_filter);
    filter_wrap.set_visible(false);
    gallery_info.add_suffix(&filter_wrap);
    let collection_group = adw::PreferencesGroup::new();
    collection_group.add(&gallery_info);
    collection_group.set_visible(false);
    // Optional per-download sign-in, in the form itself (HIG: labeled entry
    // rows grouped by purpose). The whole section stays hidden until a
    // need is established (auth failure or a remembered login); the
    // switch then reveals the credential rows the way the schedule
    // switch reveals its pickers.
    let signin_switch = adw::SwitchRow::builder()
        .title(gettext("Site sign-in"))
        .subtitle(gettext("Username and password for this download"))
        .build();
    // Reopen affordance for the collapsed summary state (see
    // `collapse_signin_if_complete`); hidden until credentials complete.
    let login_edit_btn = gtk4::Button::builder()
        .icon_name("document-edit-symbolic")
        .css_classes(["flat"])
        .tooltip_text(gettext("Edit sign-in"))
        .valign(gtk4::Align::Center)
        .visible(false)
        .build();
    login_edit_btn.update_property(&[gtk4::accessible::Property::Label(&gettext("Edit sign-in"))]);
    signin_switch.add_suffix(&login_edit_btn);
    let signin_group = adw::PreferencesGroup::new();
    signin_group.add(&signin_switch);
    let login_username = adw::EntryRow::builder().title(gettext("Username")).build();
    let login_password = adw::PasswordEntryRow::builder()
        .title(gettext("Password"))
        .build();
    // Opt-in persistence: off by default, the credentials live only for
    // this download row unless the user asks the keyring to keep them.
    let login_remember = adw::SwitchRow::builder()
        .title(gettext("Remember in keyring"))
        .subtitle(gettext("Save for this site on this device"))
        .build();
    let signin_fields = adw::PreferencesGroup::new();
    signin_fields.add(&login_username);
    signin_fields.add(&login_password);
    signin_fields.add(&login_remember);
    let login_revealer = slide_down_revealer();
    login_revealer.set_child(Some(&signin_fields));
    login_revealer.set_visible(false);
    let signin_box = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    signin_box.append(&signin_group);
    signin_box.append(&login_revealer);
    signin_box.set_visible(false);
    // The preview block slides down like the options section: the revealer
    // owns show/hide.
    let video_revealer = slide_down_revealer();
    video_revealer.set_child(Some(&video_group));
    let step = Rc::new(VideoStep {
        url_entry: url_entry.clone(),
        source_referer: Rc::new(RefCell::new(None)),
        handoff_captions: Rc::new(RefCell::new(None)),
        handoff_manifest_hint: Rc::new(RefCell::new(None)),
        public_host_leases,
        spinner_paintable,
        looking_up: Cell::new(false),
        action_revealer: action_revealer.clone(),
        group_revealer: video_revealer.clone(),
        name: video_name,
        auto_name: RefCell::new(None),
        revert: video_revert_btn,
        signin_switch,
        login_username,
        login_password,
        login_remember,
        login_revealer,
        signin_box: signin_box.clone(),
        signin_needed: Cell::new(false),
        suppress_login_forget: Cell::new(false),
        login_edit_btn,
        login_collapsed: Cell::new(false),
        card_open: Cell::new(false),
        format: video_format,
        playlist_format,
        manifest: Rc::new(RefCell::new(None)),
        manifest_choices: Rc::new(RefCell::new(Vec::new())),
        manifest_selection: Rc::new(RefCell::new(None)),
        manifest_format,
        manifest_audio_choices: Rc::new(RefCell::new(Vec::new())),
        manifest_audio_selection: Rc::new(RefCell::new(None)),
        manifest_audio_format,
        options: Rc::new(RefCell::new(Vec::new())),
        tools: video_tools,
        error: video_error,
        gallery_info,
        gallery_filter,
        gallery_filter_wrap: filter_wrap,
        collection_group,
        is_gallery: Rc::new(Cell::new(false)),
        step_action: Cell::new(UrlEntryAction::Submit),
        gallery_card: Rc::new(RefCell::new(None)),
        gallery_queue_in_flight: Cell::new(false),
        gallery_queue_generation: Cell::new(0),
        select_files_btn: select_files_btn.clone(),
        gallery_select_opener: Rc::new(RefCell::new(None)),
        enumerate_abort: Rc::new(RefCell::new(None)),
        enumerate_gen: Cell::new(0),
        lookup_abort: Rc::new(RefCell::new(None)),
        add_btn: add_btn.clone(),
    });

    (
        step,
        video_revealer,
        video_install_btn,
        video_retry_btn,
        signin_box,
    )
}

/// Connect the controls whose behavior is local to the video/gallery preview.
fn wire_video_preview(step: Rc<VideoStep>) {
    // Sign-in switch reveals the credential rows (schedule-picker pattern);
    // switching off wipes them so no password lingers in a hidden field,
    // and forgets the keyring entry for the typed user.
    {
        let step_weak = Rc::downgrade(&step);
        step.signin_switch.connect_active_notify(move |sw| {
            let Some(step) = step_weak.upgrade() else {
                return;
            };
            let active = sw.is_active();
            if active {
                step.login_revealer.set_visible(true);
                step.login_revealer
                    .set_reveal_child(!step.login_collapsed.get());
                step.login_edit_btn.set_visible(step.login_collapsed.get());
            } else {
                step.login_collapsed.set(false);
                step.login_edit_btn.set_visible(false);
                step.login_revealer.set_reveal_child(false);
            }
            sync_signin_section_visibility(&step);
            sync_signin_summary(&step);
            if !active {
                let username = step.login_username.text().to_string();
                step.login_username.set_text("");
                step.login_password.set_text("");
                if !step.suppress_login_forget.get() {
                    forget_step_login(&step, None, username);
                }
            }
        });
    }
    // Remember off means "don't keep this": drop the stored entry for the
    // current host+user. The fields stay for this attempt either way.
    {
        let step_weak = Rc::downgrade(&step);
        step.login_remember.connect_active_notify(move |sw| {
            let Some(step) = step_weak.upgrade() else {
                return;
            };
            sync_signin_summary(&step);
            if sw.is_active() || step.suppress_login_forget.get() {
                return;
            }
            let username = step.login_username.text().to_string();
            forget_step_login(&step, None, username);
        });
    }
    // Edit button reopens the collapsed summary; leaving the whole
    // revealed section with complete credentials collapses it again;
    // typing refreshes the summary subtitle live.
    {
        let step_weak = Rc::downgrade(&step);
        step.login_edit_btn.connect_clicked(move |_| {
            if let Some(step) = step_weak.upgrade() {
                expand_signin(&step);
            }
        });
    }
    {
        let step_weak = Rc::downgrade(&step);
        let focus = gtk4::EventControllerFocus::new();
        focus.connect_leave(move |_| {
            if let Some(step) = step_weak.upgrade() {
                collapse_signin_if_complete(&step);
            }
        });
        // On the whole revealed section, not the password row: leaving for
        // the Remember switch inside the section must not collapse it.
        step.login_revealer.add_controller(focus);
    }
    {
        let step_weak = Rc::downgrade(&step);
        step.login_username.connect_changed(move |_| {
            if let Some(step) = step_weak.upgrade() {
                sync_signin_summary(&step);
            }
        });
    }
    {
        let step_weak = Rc::downgrade(&step);
        step.login_password.connect_changed(move |_| {
            if let Some(step) = step_weak.upgrade() {
                sync_signin_summary(&step);
            }
        });
    }
    // Pre-fill from the keyring once the URL settles (debounced): only into
    // untouched fields, and cancelled by any later edit.
    {
        let step_weak = Rc::downgrade(&step);
        let generation = Rc::new(Cell::new(0u64));
        step.url_entry.connect_changed(move |entry| {
            let my = generation.get().wrapping_add(1);
            generation.set(my);
            let Some(step) = step_weak.upgrade() else {
                return;
            };
            let Some(host) = crate::secret_login::origin_key(entry.text().trim()) else {
                return;
            };
            let generation_c = Rc::clone(&generation);
            let step_c = Rc::clone(&step);
            glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
                glib::spawn_future_local(async move {
                    let Some(login) = crate::secret_login::lookup(&host).await else {
                        return;
                    };
                    // Fill only untouched fields: emptiness is the guard, so
                    // an auto-reveal that landed first (probe already failed)
                    // does not suppress a saved login still in flight.
                    if generation_c.get() != my
                        || !step_c.login_username.text().is_empty()
                        || !step_c.login_password.text().is_empty()
                    {
                        return;
                    }
                    step_c.login_username.set_text(login.username());
                    step_c.login_password.set_text(login.password());
                    step_c.login_remember.set_active(true);
                    step_c.signin_needed.set(true);
                    step_c.signin_switch.set_active(true);
                    sync_signin_section_visibility(&step_c);
                    // Never collapse under an active editor: focus-leave or
                    // submit collapses later if the fields stay untouched.
                    if !step_c.login_revealer.is_focus() {
                        collapse_signin_if_complete(&step_c);
                    }
                });
            });
        });
    }
    // Keep both selections aligned with their ComboRows. Changing video
    // representation resets audio to that representation's default rendition.
    {
        let step_weak = Rc::downgrade(&step);
        let manifest_format = step.manifest_format.clone();
        let choices = Rc::clone(&step.manifest_choices);
        let selection = Rc::clone(&step.manifest_selection);
        manifest_format.connect_selected_notify(move |row| {
            let selected_key = choices
                .borrow()
                .get(row.selected() as usize)
                .map(|choice| choice.key.clone());
            selection.replace(selected_key.clone());
            if let Some(step) = step_weak.upgrade() {
                refresh_manifest_audio_picker(&step, selected_key.as_ref());
                // The combo only renames the manifest already shown: keep the
                // request identity that seeded the name.
                let generation = step
                    .auto_name
                    .borrow()
                    .as_ref()
                    .map(|auto| auto.generation);
                refresh_manifest_filename(&step, generation);
            }
        });
    }
    {
        let choices = Rc::clone(&step.manifest_audio_choices);
        let selection = Rc::clone(&step.manifest_audio_selection);
        step.manifest_audio_format
            .connect_selected_notify(move |row| {
                let selected_key = choices
                    .borrow()
                    .get(row.selected() as usize)
                    .map(|choice| choice.key.clone());
                selection.replace(selected_key);
            });
    }
    // Keep the selected filter in the gallery card. Queue All reuses the
    // preview count only when the preview is complete; capped previews stay
    // indeterminate. Changing this toggle never starts a background count.
    {
        let card_rc = step.gallery_card.clone();
        step.gallery_filter
            .connect_active_name_notify(move |toggle| {
                let filter = match toggle.active_name().as_deref() {
                    Some("images") => crate::gallery_argv::GalleryFilter::ImagesOnly,
                    Some("videos") => crate::gallery_argv::GalleryFilter::VideosOnly,
                    _ => crate::gallery_argv::GalleryFilter::All,
                };
                if let Some(card) = card_rc.borrow().as_ref() {
                    *card.filter.borrow_mut() = filter;
                }
            });
    }
}

/// Controls for the optional torrent, destination, and scheduled-download rows.
struct DownloadOptionsUi {
    content: gtk4::Box,
    torrent_btn: gtk4::Button,
    torrent_row: adw::ActionRow,
    dest_label: gtk4::Label,
    dest_btn: gtk4::Button,
    schedule_switch: adw::SwitchRow,
}

fn build_download_options(
    manager: &Rc<DownloadManager>,
    scheduled_at: &Rc<Cell<Option<i64>>>,
) -> DownloadOptionsUi {
    // Download options: HIG AdwPreferencesGroup, no header — the rows
    // speak for themselves. Rows get the 12px internal margins natively.
    let group = adw::PreferencesGroup::new();

    // Torrent and save location sit behind the gear toggle: the common
    // case is a bare URL, so the card opens compact.
    let torrent_btn = gtk4::Button::builder()
        .label(gettext("Choose…"))
        .tooltip_text(gettext("Choose a .torrent file"))
        .valign(gtk4::Align::Center)
        .build();
    let torrent_row = adw::ActionRow::builder()
        .title(gettext("Torrent file"))
        .activatable_widget(&torrent_btn)
        .build();
    torrent_row.add_suffix(&torrent_btn);
    group.add(&torrent_row);

    let dest_label = gtk4::Label::builder()
        .label(manager.effective_download_dir())
        .halign(gtk4::Align::Start)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .css_classes(["dimmed", "caption"])
        .hexpand(true)
        .build();
    let dest_btn = gtk4::Button::builder()
        .label(gettext("Choose…"))
        .tooltip_text(gettext("Choose download folder"))
        .valign(gtk4::Align::Center)
        .build();
    let dest_row = adw::ActionRow::builder().title(gettext("Save to")).build();
    dest_row.add_suffix(&dest_label);
    dest_row.add_suffix(&dest_btn);
    dest_row.set_activatable_widget(Some(&dest_btn));
    group.add(&dest_row);

    // Schedule: switch row reveals date/time pickers. The timestamp is shared
    // with the enqueue paths via the `scheduled_at` cell defined at the top
    // of `build_add_card`.
    let schedule_switch = adw::SwitchRow::builder()
        .title(gettext("Schedule download"))
        .subtitle(gettext("Start at a specific time"))
        .build();
    group.add(&schedule_switch);

    // Revealed schedule rows live in their own PreferencesGroup: AdwActionRow
    // and AdwSpinRow must be placed in a GtkListBox (which PreferencesGroup
    // provides), not a plain GtkBox — Adwaita warns otherwise.
    let schedule_group = adw::PreferencesGroup::new();
    let schedule_revealer = slide_down_revealer();
    schedule_revealer.set_child(Some(&schedule_group));

    // Date picker: MenuButton opens a popover with GtkCalendar (HIG: no text
    // entry for dates). GTK/libadwaita provide no stock date picker, so this
    // composes native primitives — MenuButton, not a hand-wired Button+Popover.
    let calendar = gtk4::Calendar::new();
    let date_popover = gtk4::Popover::new();
    date_popover.set_child(Some(&calendar));
    let date_btn = gtk4::MenuButton::builder()
        .label(gettext("Choose date…"))
        .popover(&date_popover)
        .valign(gtk4::Align::Center)
        .build();
    let date_row = adw::ActionRow::builder().title(gettext("Date")).build();
    date_row.add_suffix(&date_btn);
    date_row.set_activatable_widget(Some(&date_btn));
    schedule_group.add(&date_row);

    // Time pickers: hour/minute spin rows (HIG: SpinRow for numbers).
    let hour_spin = adw::SpinRow::builder()
        .title(gettext("Hour"))
        .adjustment(&gtk4::Adjustment::new(12.0, 0.0, 23.0, 1.0, 5.0, 0.0))
        .build();
    let minute_spin = adw::SpinRow::builder()
        .title(gettext("Minute"))
        .adjustment(&gtk4::Adjustment::new(0.0, 0.0, 59.0, 1.0, 5.0, 0.0))
        .build();
    schedule_group.add(&hour_spin);
    schedule_group.add(&minute_spin);

    // Update the shared timestamp when date/time changes or the switch toggles.
    {
        let calendar_c = calendar.clone();
        let hour_spin_c = hour_spin.clone();
        let minute_spin_c = minute_spin.clone();
        let date_btn_c = date_btn.clone();
        let scheduled_at_c = Rc::clone(scheduled_at);
        let update: Rc<dyn Fn()> = Rc::new(move || {
            let dt = calendar_c.date();
            let hour = hour_spin_c.value() as i32;
            let minute = minute_spin_c.value() as i32;
            // Build a local DateTime from the calendar date + spin time.
            if let Ok(scheduled) = glib::DateTime::from_local(
                dt.year(),
                dt.month(),
                dt.day_of_month(),
                hour,
                minute,
                0.0,
            ) {
                let ts = scheduled.to_unix();
                scheduled_at_c.set(Some(ts));
                // Untranslated format: translators must not touch `%` verbs,
                // and the label must show the picked time, not just the date.
                date_btn_c.set_label(&scheduled.format("%Y-%m-%d %H:%M").unwrap_or_default());
            }
        });
        {
            let update = Rc::clone(&update);
            calendar.connect_day_selected(move |_| update());
        }
        {
            let update = Rc::clone(&update);
            hour_spin.connect_changed(move |_| update());
        }
        {
            let update = Rc::clone(&update);
            minute_spin.connect_changed(move |_| update());
        }
        let scheduled_at_c2 = Rc::clone(scheduled_at);
        let schedule_revealer_c = schedule_revealer.clone();
        schedule_switch.connect_active_notify(move |sw| {
            let active = sw.is_active();
            if active {
                // Visible before revealing so the slide-down still animates.
                schedule_revealer_c.set_visible(true);
            }
            schedule_revealer_c.set_reveal_child(active);
            if active {
                update();
            } else {
                scheduled_at_c2.set(None);
            }
        });
    }
    // The schedule rows are their own card under the options: separate
    // PreferencesGroups get the 12px box spacing instead of touching.
    // Stays inside opts_revealer so the gear toggle collapses it together
    // with the other options.
    let opts_box = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    opts_box.append(&group);
    opts_box.append(&schedule_revealer);
    // The whole schedule section hides when the preference is off: a hidden
    // switch can't be toggled, so no new scheduled downloads can be created
    // while the scheduler is disabled. Weak settings ref: settings must not
    // keep the card alive.
    {
        let settings_w = manager.settings().downgrade();
        let switch_c = schedule_switch.clone();
        let revealer_c = schedule_revealer.clone();
        let scheduled_at_c = Rc::clone(scheduled_at);
        let sync = Rc::new(move || {
            if let Some(s) = settings_w.upgrade() {
                let enabled = crate::settings::AppSettings::from(s).scheduled_downloads_enabled();
                switch_c.set_visible(enabled);
                // Only visible while the switch is on: a collapsed revealer
                // would otherwise leave a dead 12px gap under the card.
                revealer_c.set_visible(enabled && switch_c.is_active());
                if !enabled {
                    scheduled_at_c.set(None);
                    switch_c.set_active(false);
                }
            }
        });
        sync();
        let sync_c = Rc::clone(&sync);
        manager.settings().connect_changed(
            Some(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS),
            move |_, _| sync_c(),
        );
    }

    DownloadOptionsUi {
        content: opts_box,
        torrent_btn,
        torrent_row,
        dest_label,
        dest_btn,
        schedule_switch,
    }
}

/// Shared state required by the asynchronous video metadata lookup callback.
struct VideoLookupContext {
    probe: Rc<RefCell<ProbeState>>,
    step: Rc<VideoStep>,
    url_entry: gtk4::Entry,
    manager: Rc<DownloadManager>,
    dest_dir: Rc<RefCell<String>>,
    close_card: Rc<dyn Fn()>,
    scheduled_at: Rc<Cell<Option<i64>>>,
    pending_url: Rc<RefCell<VecDeque<PendingUrl>>>,
    open_state: Rc<OpenState>,
    nav: adw::NavigationView,
    lookup_add: Rc<RefCell<Option<gtk4::Button>>>,
}

type VideoLookupKick = Rc<dyn Fn(bool, SubmitSource)>;

/// Create the non-blocking video lookup callback, including stale-result handling.
fn build_video_lookup_kicker(context: VideoLookupContext) -> VideoLookupKick {
    let VideoLookupContext {
        probe,
        step,
        url_entry,
        manager,
        dest_dir,
        close_card,
        scheduled_at,
        pending_url,
        open_state,
        nav,
        lookup_add,
    } = context;
    // Video resolve machinery: metadata lookup that never blocks the main
    // loop, started only by an explicit Add/Enter press. The probe state's
    // generation drops stale completions; every async touch re-checks the
    // generation.
    {
        let probe = Rc::clone(&probe);
        let step2 = step.clone();
        let url_entry2 = url_entry.clone();
        let settings2 = manager.settings().clone();
        let lookup_add_kick = lookup_add.clone();
        let manager_kick = manager.clone();
        let dest_kick = dest_dir.clone();
        let close_kick = close_card.clone();
        let scheduled_at_kick = Rc::clone(&scheduled_at);
        let pending_kick = Rc::clone(&pending_url);
        let open_state_kick = Rc::clone(&open_state);
        let nav_kick = nav.clone();
        Rc::new(move |probe_unlisted: bool, submit_source: SubmitSource| {
            // Twin suppression: a resolve for this URL is already running for the
            // current generation (Add pressed twice is the usual trigger) — don't
            // spawn a second yt-dlp, the twin would lose the generation race anyway.
            // The marker carries the owning generation so a stale marker never
            // suppresses a re-kick, plus the unlisted-probe flag.
            let url = url_entry2.text().trim().to_string();
            let Some(my) = probe.borrow_mut().kick(url, probe_unlisted) else {
                return;
            };
            let (
                probe_b,
                step_b,
                url_b,
                settings_b,
                lookup_add_b,
                manager_b,
                dest_b,
                close_b,
                scheduled_at_b,
                pending_b,
                nav_b,
                open_b,
            ) = (
                probe.clone(),
                step2.clone(),
                url_entry2.clone(),
                settings2.clone(),
                lookup_add_kick.clone(),
                manager_kick.clone(),
                dest_kick.clone(),
                close_kick.clone(),
                scheduled_at_kick.clone(),
                pending_kick.clone(),
                nav_kick.clone(),
                open_state_kick.clone(),
            );
            let lookup = glib::spawn_future_local(async move {
                // Declared BEFORE the guard so it drops AFTER it (reverse
                // declaration order): every exit, early returns included, starts
                // the next queued link with the in-flight marker already clear.
                let _drain = DrainPending {
                    probe: Rc::clone(&probe_b),
                    manifest: Rc::clone(&step_b.manifest),
                    pending: Rc::clone(&pending_b),
                    open_state: Rc::clone(&open_b),
                    start: {
                        let url_entry = url_b.clone();
                        let source_referer = Rc::clone(&step_b.source_referer);
                        let handoff_captions = Rc::clone(&step_b.handoff_captions);
                        let handoff_manifest_hint = Rc::clone(&step_b.handoff_manifest_hint);
                        let pending = Rc::clone(&pending_b);
                        Rc::new(move |popped: PendingUrl| {
                            let (next, referer, captions, manifest_hint) = popped.clone();
                            url_entry.set_text(&next);
                            *source_referer.borrow_mut() =
                                referer.map(|referer| (next.clone(), referer));
                            *handoff_captions.borrow_mut() = Some((next.clone(), captions));
                            *handoff_manifest_hint.borrow_mut() =
                                manifest_hint.map(|hint| (next.clone(), hint));
                            // Submit one idle later: the changed handler settles
                            // on a 0 ms timeout, and submitting in this turn reads
                            // the previous URL's state while the deferred edit
                            // aborts the kick. Re-queue if the entry moved on in
                            // between instead of losing the handoff.
                            let entry = url_entry.clone();
                            let pending = Rc::clone(&pending);
                            glib::idle_add_local_once(move || {
                                let text = entry.text();
                                if activate_drained_handoff(&pending, text.as_str(), popped) {
                                    entry.activate();
                                }
                            });
                        })
                    },
                };
                // Owns the in-flight marker: every exit below clears it for
                // this generation (a stale generation leaves a newer marker).
                let _guard = InflightGuard {
                    probe: Rc::clone(&probe_b),
                    my,
                };
                let url = url_b.text().trim().to_string();
                // Manifest URLs use the same policy as other unlisted HTTP(S)
                // links: explicit Add/Enter/Retry, or the configured auto-add
                // kick after its 800 ms debounce. Non-HTTP schemes never probe.
                let probing = should_probe_url(&url, probe_unlisted);
                if url.is_empty() || (!crate::video::is_video_page(&url) && !probing) {
                    // A stale probe for another URL must not linger: editing to a fresh
                    // URL would show the old preview.
                    let stale = probe_b.borrow().fresh_info(&url).is_none();
                    if stale {
                        hide_video_step(&step_b);
                        probe_b.borrow_mut().info.take();
                        set_lookup_add(&lookup_add_b, true);
                    }
                    return;
                }
                let fresh_manifest = step_b
                    .manifest
                    .borrow()
                    .as_ref()
                    .is_some_and(|manifest| manifest.source_url == url);
                if fresh_manifest {
                    show_manifest_ready(
                        &step_b,
                        &lookup_add_b,
                        None,
                        &settings_b.video_quality(),
                        my,
                    );
                    return;
                }
                let fresh = probe_b.borrow().fresh_info(&url);
                if let Some(fresh) = fresh {
                    // A fresh playlist resolve hides the format picker (pins
                    // don't apply across items); a single shows it — unless
                    // auto-add is on, which submits single videos immediately
                    // with the pre-selected quality.
                    match fresh {
                        crate::video::ProbeResult::Playlist(pl) => {
                            show_video_playlist(&step_b, &pl, &settings_b.video_quality())
                        }
                        crate::video::ProbeResult::Single(v) => {
                            if settings_b.auto_add_downloads() {
                                submit_probed_single(
                                    &manager_b,
                                    &dest_b,
                                    &close_b,
                                    &step_b,
                                    &lookup_add_b,
                                    &v,
                                    SubmitOptions {
                                        scheduled_at: scheduled_at_b.get(),
                                        generation: my,
                                    },
                                );
                            } else {
                                show_video_ready(&step_b);
                            }
                        }
                    }
                    set_lookup_add(&lookup_add_b, true);
                    return;
                }
                // Metadata lookup runs with yt-dlp alone. FFmpeg/ffprobe are
                // required only when a real download is queued, not for preview.
                // Resolve local executable paths on Tokio's blocking pool rather
                // than scanning PATH from GTK's main context.
                show_video_loading(&step_b);
                set_lookup_add(&lookup_add_b, false);
                // Invalid manual proxy fails the lookup loudly, matching
                // the row behavior: no silent direct extraction.
                let proxy = match crate::download::DownloadOptions::from_settings(&settings_b)
                    .proxy_config()
                {
                    Ok(proxy) => proxy,
                    Err(e) => {
                        if probe_b.borrow().generation != my {
                            return;
                        }
                        show_video_error(&step_b, &e);
                        set_lookup_add(&lookup_add_b, true);
                        return;
                    }
                };
                let browser = settings_b.cookies_browser();
                let browser_for_cache = browser.clone();
                let newest_first = settings_b.video_codec_newest();
                // Native preview uses Tokio timers and Tokio-backed I/O. The
                // outer card flow is polled by GLib, so run this entire backend
                // lookup as a Tokio task and keep GTK updates on this context.
                let lookup_url = url.clone();
                let source_referer = source_referer_for(&step_b, &lookup_url);
                let manifest_hint = handoff_manifest_hint_for_url(&step_b, &lookup_url);
                let authenticated_manifest_hint = should_fallback_to_ytdlp_on_retryable_failure(
                    &lookup_url,
                    manifest_hint.is_some(),
                );
                // Keep the browser-handoff DNS policy alive until the detached
                // Tokio lookup has actually stopped, even when card close
                // aborts the outer GLib future.
                let lookup_host_lease_guard = step_b.public_host_leases.borrow().lease_guard();
                let login = match validate_step_login(
                    step_b.signin_switch.is_active(),
                    &step_b.login_username.text(),
                    &step_b.login_password.text(),
                ) {
                    Ok(login) => login,
                    Err(e) => {
                        show_video_error(&step_b, &login_error_text(e));
                        set_lookup_add(&lookup_add_b, true);
                        return;
                    }
                };
                // Snapshot for error scrubbing: the fields stay editable
                // during lookup, so the sink must not re-read them.
                let login_snapshot = login.clone();
                remember_step_login(&step_b);
                let lookup_task =
                    crate::runtime::tokio_rt().spawn(lookup_host_lease_guard.hold(lookup_media(
                        lookup_url,
                        browser,
                        newest_first,
                        proxy,
                        source_referer.clone(),
                        manifest_hint,
                        login,
                    )));
                let _abort_lookup_on_drop = AbortTaskOnDrop(lookup_task.abort_handle());
                let outcome = match lookup_task.await {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        tracing::error!(%error, "media lookup task failed");
                        Err(MediaLookupFailure::Failed(gettext(
                            "The lookup failed unexpectedly. Please try again.",
                        )))
                    }
                };
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(MediaLookupFailure::MissingTools(message)) => {
                        if probe_b.borrow().generation != my {
                            return;
                        }
                        probe_b.borrow_mut().info.take();
                        show_video_tools_missing(&step_b, &message);
                        set_lookup_add(&lookup_add_b, true);
                        return;
                    }
                    Err(MediaLookupFailure::Failed(message)) => {
                        if probe_b.borrow().generation != my {
                            return;
                        }
                        show_video_error(&step_b, &message);
                        set_lookup_add(&lookup_add_b, true);
                        return;
                    }
                };
                // The URL may have changed while tools were being resolved or
                // probed. Only the owning generation may render this result.
                if probe_b.borrow().generation != my {
                    return;
                }
                // The inline enqueues below (queue_plain) may close the card,
                // which drops the card's guarded-host lease before the queued
                // row claims its own; keep it alive across the await.
                let _enqueue_host_lease = step_b.public_host_leases.borrow().lease_guard();
                let (ytdlp_result, gallery_error, probe_json_key, native_fallback_reason) =
                    match outcome {
                        MediaLookupOutcome::DirectFile(media_mime_type) => {
                            if let Err(error) = queue_plain(
                                &manager_b,
                                &dest_b,
                                &close_b,
                                &url,
                                source_referer.clone(),
                                PlainQueueMetadata {
                                    captions: handoff_captions_for_url(&step_b, &url),
                                    media_mime_type: Some(&media_mime_type),
                                },
                                scheduled_at_b.get(),
                            )
                            .await
                            {
                                tracing::warn!(
                                    host = %crate::video_probe::page_host(&url),
                                    error = %crate::backend_debug::redact_query_tokens(&error),
                                    "direct resource enqueue failed"
                                );
                                show_video_error(&step_b, &error);
                                set_lookup_add(&lookup_add_b, true);
                            }
                            return;
                        }
                        MediaLookupOutcome::Manifest(manifest) => {
                            let manifest = *manifest;
                            let content_type_identified = manifest.content_type_identified;
                            let preferred_quality = settings_b.video_quality();
                            let subtitle_language = settings_b.subtitle_language();
                            let mut preferred_source = manifest
                                .preferred_source(&preferred_quality, Some(&subtitle_language));
                            if let Some(source) = preferred_source.as_mut() {
                                source.authenticated_manifest_hint = authenticated_manifest_hint;
                                source.content_type_identified = content_type_identified;
                            }
                            show_manifest_ready(
                                &step_b,
                                &lookup_add_b,
                                Some(manifest),
                                &preferred_quality,
                                my,
                            );

                            if submit_source.automatically_enqueues_manifest()
                                && settings_b.auto_add_downloads()
                            {
                                if let Some(source) = preferred_source {
                                    let filename = submitted_name(
                                        step_b.auto_name.borrow().as_ref(),
                                        step_b.name.text().as_str(),
                                        my,
                                        &url,
                                    )
                                    .unwrap_or_default()
                                    .to_string();
                                    let captions = handoff_captions_for_url(&step_b, &url);
                                    let enqueue_manager = Rc::clone(&manager_b);
                                    let error_step = Rc::clone(&step_b);
                                    let error_lookup_add = Rc::clone(&lookup_add_b);
                                    let host_lease =
                                        step_b.public_host_leases.borrow().lease_guard();
                                    enqueue_and_close_async(
                                        &dest_b,
                                        &close_b,
                                        scheduled_at_b.get(),
                                        move |directory| async move {
                                            let _host_lease = host_lease;
                                            enqueue_manager
                                                .enqueue_manifest_async_batched(
                                                    source,
                                                    directory.as_deref(),
                                                    Some(&filename),
                                                    source_referer.as_deref(),
                                                    captions,
                                                )
                                                .await
                                        },
                                        move |error| {
                                            show_video_error(&error_step, error);
                                            set_lookup_add(&error_lookup_add, true);
                                        },
                                    );
                                } else {
                                    show_video_error(
                                        &step_b,
                                        &gettext(
                                            "Could not identify a unique stream representation for automatic download.",
                                        ),
                                    );
                                    set_lookup_add(&lookup_add_b, true);
                                }
                            }
                            return;
                        }
                        MediaLookupOutcome::Gallery(items) => {
                            // Queue creation stays behind the full picker because
                            // the dual probe may cap the file list.
                            let card = crate::gallery_card::GalleryCard::new(items, url.clone());
                            let title = crate::gallery_probe::collection_title(&card.items, &url);
                            tracing::info!(
                                preview_items = card.file_count(),
                                "gallery-dl preview items await user selection"
                            );
                            show_gallery_ready(&step_b, card, &title);
                            set_lookup_add(&lookup_add_b, true);
                            if settings_b.auto_add_downloads() {
                                let opener = step_b.gallery_select_opener.borrow().clone();
                                if let Some(open) = opener {
                                    open();
                                }
                            }
                            return;
                        }
                        MediaLookupOutcome::Video(result) => {
                            let VideoLookupResult {
                                probe_json_key,
                                ytdlp_result,
                                gallery_error,
                                native_fallback_reason,
                            } = *result;
                            (
                                ytdlp_result,
                                gallery_error,
                                probe_json_key,
                                native_fallback_reason,
                            )
                        }
                    };
                match ytdlp_result {
                    Err(e) => {
                        if probe_b.borrow().generation != my {
                            return;
                        }
                        // Drive serves videos and plain files behind the same share URLs, but
                        // yt-dlp's Drive extractor is playback-API-only: PDFs, docs and zips
                        // fail it with HTTP 400. Those fall back to a direct export download;
                        // anything else keeps the error row with retry.
                        if let Some(direct) = crate::video::drive_direct_url(&url)
                            && {
                                let msg = e.to_string().to_ascii_lowercase();
                                msg.contains("400") || msg.contains("bad request")
                            }
                        {
                            match queue_plain(
                                &manager_b,
                                &dest_b,
                                &close_b,
                                &direct,
                                source_referer.clone(),
                                PlainQueueMetadata {
                                    captions: handoff_captions_for_url(&step_b, &direct),
                                    media_mime_type: None,
                                },
                                scheduled_at_b.get(),
                            )
                            .await
                            {
                                Ok(()) => return,
                                Err(pe) => {
                                    probe_b.borrow_mut().info.take();
                                    tracing::warn!(
                                        host = %crate::video_probe::page_host(&url),
                                        error = %crate::backend_debug::redact_query_tokens(&pe.to_string()),
                                        "drive direct fallback failed"
                                    );
                                    show_video_error(&step_b, &pe);
                                    set_lookup_add(&lookup_add_b, true);
                                    return;
                                }
                            }
                        }
                        // Plain fallback for yt-dlp "unsupported url" on non-video
                        // pages (e.g. direct .pdf/.zip links). gallery-dl was
                        // already tried above and found nothing.
                        let plain_fallback_ok =
                            plain_fallback_allowed(&url, authenticated_manifest_hint);
                        if plain_fallback_ok
                            && e.to_string().to_lowercase().contains("unsupported url")
                        {
                            match queue_plain(
                                &manager_b,
                                &dest_b,
                                &close_b,
                                &url,
                                source_referer.clone(),
                                PlainQueueMetadata {
                                    captions: handoff_captions_for_url(&step_b, &url),
                                    media_mime_type: None,
                                },
                                scheduled_at_b.get(),
                            )
                            .await
                            {
                                Ok(()) => return,
                                Err(pe) => {
                                    fallback_plain_failed(
                                        &probe_b,
                                        &step_b,
                                        &lookup_add_b,
                                        &url,
                                        &pe,
                                    );
                                    return;
                                }
                            }
                        }
                        probe_b.borrow_mut().info.take();
                        // Prefer a surfaced gallery-dl error (e.g. login
                        // required): it's more actionable than yt-dlp's.
                        let msg = gallery_error
                            .as_ref()
                            .map(|ge| ge.to_string())
                            .unwrap_or_else(|| e.to_string());
                        let msg =
                            append_native_fallback_reason(&msg, native_fallback_reason.as_deref());
                        let msg =
                            crate::download_auth::scrub_credentials(&msg, login_snapshot.as_ref());
                        tracing::warn!(
                            host = %crate::video_probe::page_host(&url),
                            error = %crate::backend_debug::redact_query_tokens(&msg),
                            "video preview failed"
                        );
                        show_video_error(&step_b, &msg);
                        set_lookup_add(&lookup_add_b, true);
                    }
                    Ok((probe, raw_json)) => {
                        if probe_b.borrow().generation != my {
                            return;
                        }
                        // Cache the raw info JSON for --load-info-json at download time.
                        // Single videos only; playlists re-probe per entry.
                        if let Some(json) = raw_json {
                            // Cache one copy under the final (retargeted)
                            // URL key only: enqueue stores the probed page
                            // URL, which the download keys the cache on.
                            // A second typed-URL copy would survive the
                            // single-use take and could be consumed twice.
                            // Bare browser profiles are not content-bound,
                            // so they are never cached.
                            let final_url = crate::download::normalize_url(probe.page_url())
                                .unwrap_or_else(|_| probe.page_url().to_string());
                            if let Some(cookie_identity) = crate::download::probe_cookie_identity(
                                &browser_for_cache,
                                &final_url,
                            )
                            .await
                            {
                                let final_key = (
                                    final_url,
                                    format!("{}{}", probe_json_key.1, cookie_identity),
                                    probe_json_key.2.clone(),
                                    probe_json_key.3,
                                );
                                manager_b.cache_probe_json(final_key, json);
                            }
                        }
                        // Resolved but nothing playable, and not a listed video
                        // page: same plain fallback as above.
                        if !probe.fetchable()
                            && plain_fallback_allowed(&url, authenticated_manifest_hint)
                        {
                            match queue_plain(
                                &manager_b,
                                &dest_b,
                                &close_b,
                                &url,
                                source_referer.clone(),
                                PlainQueueMetadata {
                                    captions: handoff_captions_for_url(&step_b, &url),
                                    media_mime_type: None,
                                },
                                scheduled_at_b.get(),
                            )
                            .await
                            {
                                Ok(()) => return,
                                Err(pe) => {
                                    fallback_plain_failed(
                                        &probe_b,
                                        &step_b,
                                        &lookup_add_b,
                                        &url,
                                        &pe,
                                    );
                                    return;
                                }
                            }
                        }
                        if !probe.fetchable()
                            && let Some(native_reason) = native_fallback_reason.as_deref()
                        {
                            let extractor_error =
                                gallery_error.clone().unwrap_or_else(|| match &probe {
                                    crate::video::ProbeResult::Single(_) => {
                                        gettext("yt-dlp did not find a downloadable stream")
                                    }
                                    crate::video::ProbeResult::Playlist(_) => {
                                        gettext("No items found in this playlist")
                                    }
                                });
                            let message = append_native_fallback_reason(
                                &extractor_error,
                                Some(native_reason),
                            );
                            probe_b.borrow_mut().info.take();
                            show_video_error(&step_b, &message);
                            set_lookup_add(&lookup_add_b, true);
                            return;
                        }
                        match probe {
                            crate::video::ProbeResult::Single(v) => {
                                // Group header carries the identity (title + page); rows
                                // below carry the choices. Both sinks parse Pango markup:
                                // URLs carry `&`, titles anything.
                                // Seed the file name from this request's title default:
                                // another lookup's untouched seed is replaced, an edit is
                                // never clobbered. Audio-only is always off at seed time.
                                let base = default_name_for(&settings_b, &v.title, false);
                                seed_auto_name(&step_b, my, &url, base);
                                // Store the result before the format rebuild: its
                                // notify handler reads the request's own info.
                                probe_b.borrow_mut().set_info(
                                    my,
                                    url,
                                    crate::video::ProbeResult::Single(v.clone()),
                                );
                                rebuild_format_options(&step_b, &v, &settings_b.video_quality());
                                if settings_b.auto_add_downloads() {
                                    submit_probed_single(
                                        &manager_b,
                                        &dest_b,
                                        &close_b,
                                        &step_b,
                                        &lookup_add_b,
                                        &v,
                                        SubmitOptions {
                                            scheduled_at: scheduled_at_b.get(),
                                            generation: my,
                                        },
                                    );
                                } else {
                                    show_video_ready(&step_b);
                                }
                                set_lookup_add(&lookup_add_b, true);
                            }
                            crate::video::ProbeResult::Playlist(pl) => {
                                if pl.items.is_empty() {
                                    probe_b.borrow_mut().info.take();
                                    show_video_error(
                                        &step_b,
                                        &gettext("No items found in this playlist"),
                                    );
                                    set_lookup_add(&lookup_add_b, true);
                                    return;
                                }
                                probe_b.borrow_mut().set_info(
                                    my,
                                    url,
                                    crate::video::ProbeResult::Playlist(pl.clone()),
                                );
                                show_video_playlist(&step_b, &pl, &settings_b.video_quality());
                                set_lookup_add(&lookup_add_b, true);
                                // Auto-add's lookup is the submit: a playlist
                                // needs a selection, so open its picker too.
                                if settings_b.auto_add_downloads() {
                                    push_playlist_items_page(
                                        &nav_b,
                                        manager_b.clone(),
                                        dest_b.clone(),
                                        PlaylistPickerOwner {
                                            close_card: close_b.clone(),
                                            public_host_leases: Rc::clone(
                                                &step_b.public_host_leases,
                                            ),
                                            generation: step_b
                                                .public_host_leases
                                                .borrow()
                                                .generation,
                                            referer: source_referer.clone(),
                                            quality: settings_b.video_quality(),
                                            audio_only: false,
                                            login: step_login(&step_b),
                                            login_remember: step_b.login_remember.is_active(),
                                        },
                                        pl,
                                        scheduled_at_b.get(),
                                        false,
                                    );
                                }
                            }
                        }
                    }
                }
            });
            // This kick supersedes any earlier lookup: its generation is
            // stale now, so abort it — the dropped task kills the probe
            // children instead of letting them run out their timeouts.
            if let Some(prev) = step2.lookup_abort.borrow_mut().replace(lookup) {
                prev.abort();
            }
        })
    }
}

/// Shared state required by the single URL submission path.
struct SubmitContext {
    manager: Rc<DownloadManager>,
    dest_dir: Rc<RefCell<String>>,
    url_entry: gtk4::Entry,
    close_card: Rc<dyn Fn()>,
    probe: Rc<RefCell<ProbeState>>,
    step: Rc<VideoStep>,
    kick_video: VideoLookupKick,
    lookup_add: Rc<RefCell<Option<gtk4::Button>>>,
    nav: adw::NavigationView,
    scheduled_at: Rc<Cell<Option<i64>>>,
}

type SubmitHandler = Rc<dyn Fn(SubmitSource)>;

/// Build the common submit callback for video, gallery, manifest, torrent, and plain URLs.
fn build_submit_handler(context: SubmitContext) -> SubmitHandler {
    let SubmitContext {
        manager,
        dest_dir,
        url_entry,
        close_card,
        probe,
        step,
        kick_video,
        lookup_add,
        nav,
        scheduled_at,
    } = context;
    // One submit path for the URL row: collection actions distinguish explicit
    // selection from queue-all; singles and direct URLs retain the existing path.
    {
        let m = manager.clone();
        let dd = dest_dir.clone();
        let url_entry = url_entry.clone();
        let close_card = close_card.clone();
        let probe = Rc::clone(&probe);
        let step2 = step.clone();
        let kick = kick_video.clone();
        let lookup_add_submit = lookup_add.clone();
        let nav2 = nav.clone();
        let scheduled_at = Rc::clone(&scheduled_at);
        let magnet_lookup_in_flight = Rc::new(Cell::new(false));
        let magnet_lookup_state = Rc::clone(&magnet_lookup_in_flight);
        Rc::new(move |source: SubmitSource| {
            let from_activate = matches!(source, SubmitSource::Enter | SubmitSource::Auto);
            // Gallery actions share the URL row: Select files opens its
            // enumerated picker; the circular check queues the active filter.
            if step2.is_gallery.get() {
                if matches!(source, SubmitSource::SelectFiles) {
                    if let Some(open) = step2.gallery_select_opener.borrow().as_ref() {
                        open();
                    }
                } else {
                    submit_gallery_all(
                        &m,
                        &dd,
                        &close_card,
                        &step2,
                        &lookup_add_submit,
                        scheduled_at.get(),
                    );
                }
                return;
            }
            let url = url_entry.text().trim().to_string();
            let referer = source_referer_for(&step2, &url);
            if crate::torrent::is_magnet(&url) {
                let Some(lookup_guard) = TorrentPickerGuard::acquire(&magnet_lookup_state) else {
                    show_video_error(
                        &step2,
                        &gettext("Still resolving torrent metadata — wait for the file list."),
                    );
                    return;
                };
                let lookup_manager = Rc::clone(&m);
                let lookup_url = url.clone();
                let lookup_nav = nav2.clone();
                let lookup_dest = Rc::clone(&dd);
                let lookup_close = Rc::clone(&close_card);
                let lookup_step = Rc::clone(&step2);
                let lookup_scheduled = Rc::clone(&scheduled_at);
                let lookup_entry = url_entry.clone();
                let lookup_add_actions = lookup_add_submit.clone();
                let lookup_select_files = step2.select_files_btn.clone();
                set_lookup_add(&lookup_add_submit, false);
                step2.select_files_btn.set_sensitive(false);
                set_looking_up(&step2, true);
                sync_entry_icon(&step2);
                let lookup = glib::spawn_future_local(async move {
                    let _lookup_guard = lookup_guard;
                    let resolved = match lookup_manager.prepare_magnet_metadata_lookup(&lookup_url)
                    {
                        Ok((magnet, config)) => {
                            let resolved_magnet = magnet.clone();
                            let task = crate::runtime::tokio_rt().spawn(async move {
                                crate::torrent::list_magnet_files(&magnet, config).await
                            });
                            let abort_task = AbortTaskOnDrop(task.abort_handle());
                            let result = match task.await {
                                Ok(Ok((name, entries))) => Ok((resolved_magnet, name, entries)),
                                Ok(Err(error)) => Err(error.to_string()),
                                Err(error) => {
                                    Err(format!("Torrent metadata lookup task failed: {error}"))
                                }
                            };
                            drop(abort_task);
                            result
                        }
                        Err(error) => Err(error),
                    };
                    set_looking_up(&lookup_step, false);
                    set_lookup_add(&lookup_add_actions, true);
                    lookup_select_files.set_sensitive(true);
                    sync_entry_icon(&lookup_step);
                    match resolved {
                        Ok((magnet, name, entries)) => {
                            match magnet_resolution_action(source, entries.len()) {
                                MagnetResolutionAction::OpenPicker => {
                                    push_torrent_picker_page(
                                        PickerContext {
                                            nav: &lookup_nav,
                                            manager: lookup_manager,
                                            dest_dir: lookup_dest,
                                            close_card: lookup_close,
                                        },
                                        lookup_scheduled,
                                        TorrentPickerSelection {
                                            file_name: name,
                                            source: TorrentPickerSource::Magnet { url: magnet },
                                            entries,
                                        },
                                    );
                                }
                                MagnetResolutionAction::QueueAll => {
                                    let enqueue_manager = Rc::clone(&lookup_manager);
                                    let enqueue_url = magnet;
                                    enqueue_and_close_async(
                                        &lookup_dest,
                                        &lookup_close,
                                        lookup_scheduled.get(),
                                        move |directory| async move {
                                            if enqueue_manager.has_nonterminal_url(&enqueue_url) {
                                                return Err(gettext(
                                                    "Torrent is already in the queue",
                                                ));
                                            }
                                            crate::torrent::drop_selection(&enqueue_url);
                                            enqueue_manager
                                                .enqueue_async_batched(
                                                    &enqueue_url,
                                                    directory.as_deref(),
                                                    Some(&name),
                                                    None,
                                                )
                                                .await
                                        },
                                        move |message| set_field_error(&lookup_entry, message),
                                    );
                                }
                            }
                        }
                        Err(message) => set_field_error(&lookup_entry, &message),
                    }
                });
                if let Some(previous) = step2.lookup_abort.borrow_mut().replace(lookup) {
                    previous.abort();
                }
                return;
            }
            let manifest_hint = handoff_manifest_hint_for_url(&step2, &url);
            let authenticated_manifest_hint =
                should_fallback_to_ytdlp_on_retryable_failure(&url, manifest_hint.is_some());
            let (preview_url, preview_content_type_identified) = {
                let manifest = step2.manifest.borrow();
                manifest.as_ref().map_or((None, false), |manifest| {
                    (
                        Some(manifest.source_url.clone()),
                        manifest.content_type_identified,
                    )
                })
            };
            if should_use_native_manifest_preview(
                &url,
                preview_url.as_deref(),
                preview_content_type_identified,
                manifest_hint,
            ) {
                let (mut selected_source, content_type_identified) = {
                    let manifest = step2.manifest.borrow();
                    let selected = step2.manifest_selection.borrow();
                    let selected_audio = step2.manifest_audio_selection.borrow();
                    let subtitle_language = m.settings().subtitle_language();
                    let matching_manifest = manifest
                        .as_ref()
                        .filter(|manifest| manifest.source_url == url);
                    let content_type_identified =
                        matching_manifest.is_some_and(|manifest| manifest.content_type_identified);
                    let selected_source = matching_manifest.and_then(|manifest| {
                        selected.as_ref().and_then(|key| {
                            let subtitle_key =
                                manifest.preferred_subtitle_key(key, Some(&subtitle_language));
                            manifest.selected_source(
                                key,
                                selected_audio.as_ref(),
                                subtitle_key.as_ref(),
                            )
                        })
                    });
                    (selected_source, content_type_identified)
                };
                if let Some(source) = selected_source.as_mut() {
                    source.authenticated_manifest_hint = authenticated_manifest_hint;
                    source.content_type_identified = content_type_identified;
                }
                if let Some(source) = selected_source {
                    let generation = probe.borrow().generation;
                    let filename = submitted_name(
                        step2.auto_name.borrow().as_ref(),
                        step2.name.text().as_str(),
                        generation,
                        &url,
                    )
                    .unwrap_or_default()
                    .to_string();
                    let captions = handoff_captions_for_url(&step2, &url);
                    let enqueue_manager = Rc::clone(&m);
                    let error_step = Rc::clone(&step2);
                    let error_lookup_add = Rc::clone(&lookup_add_submit);
                    let host_lease = step2.public_host_leases.borrow().lease_guard();
                    enqueue_and_close_async(
                        &dd,
                        &close_card,
                        scheduled_at.get(),
                        move |directory| async move {
                            let _host_lease = host_lease;
                            enqueue_manager
                                .enqueue_manifest_async_batched(
                                    source,
                                    directory.as_deref(),
                                    Some(&filename),
                                    referer.as_deref(),
                                    captions,
                                )
                                .await
                        },
                        move |error| {
                            show_video_error(&error_step, error);
                            set_lookup_add(&error_lookup_add, true);
                        },
                    );
                } else if step2.manifest.borrow().is_some() {
                    show_video_error(
                        &step2,
                        &gettext("Select a valid stream representation before adding."),
                    );
                    set_lookup_add(&lookup_add_submit, true);
                } else if probe.borrow().is_inflight(&url, true) {
                    show_video_error(
                        &step2,
                        &gettext("Still looking up the media — wait for the preview, then add."),
                    );
                } else {
                    kick(true, source);
                }
                return;
            }
            if crate::video::is_video_page(&url) {
                // Same freshness gate as the kick skip: the stored page URL is
                // canonicalized, so only the round-trip key (which text was resolved) decides.
                let ready = probe.borrow().fresh_info(&url);
                match ready {
                    Some(resolved) => {
                        let context = VideoSubmitContext {
                            manager: &m,
                            dest: &dd,
                            close_card: &close_card,
                            step: &step2,
                            lookup_add: &lookup_add_submit,
                            nav: &nav2,
                            generation: probe.borrow().generation,
                        };
                        submit_probe(
                            &context,
                            resolved,
                            scheduled_at.get(),
                            playlist_queue_all_for_submit(source),
                        );
                    }
                    None => {
                        // A tap while the lookup is still running: don't stack
                        // a twin resolve, say so instead.
                        if probe.borrow().is_inflight(&url, false) {
                            show_video_error(
                                &step2,
                                &gettext(
                                    "Still looking up the media — wait for the preview, then add.",
                                ),
                            );
                        } else {
                            kick(false, source);
                        }
                    }
                }
                return;
            }
            // Unlisted http(s) links get one probe for a video path, unless they are obviously
            // direct files (the plain engine downloads those better, with no probe delay). A
            // fresh preview queues like a listed video page (canonical page, never the typed
            // link); anything else skips straight to the plain intake below.
            if crate::video::is_http_url(&url) && !crate::video::is_direct_file_url(&url) {
                let fresh = probe.borrow().fresh_info(&url);
                if fresh.is_none() {
                    // Resubmit while already probing: say so instead of
                    // stacking a twin resolve.
                    if probe.borrow().is_inflight(&url, true) {
                        show_video_error(
                            &step2,
                            &gettext(
                                "Still looking up the media — wait for the preview, then add.",
                            ),
                        );
                    } else {
                        kick(true, source);
                    }
                } else {
                    // Fresh preview on a link that probed video-shaped (e.g. a dai.ly short
                    // link): queue it like a listed video page — without this the press fell
                    // through to a bare return. fresh_info implies Single or Playlist, so
                    // this is exhaustive.
                    match fresh {
                        Some(crate::video::ProbeResult::Single(v)) => {
                            submit_probed_single(
                                &m,
                                &dd,
                                &close_card,
                                &step2,
                                &lookup_add_submit,
                                &v,
                                SubmitOptions {
                                    scheduled_at: scheduled_at.get(),
                                    generation: probe.borrow().generation,
                                },
                            );
                        }
                        Some(playlist @ crate::video::ProbeResult::Playlist(_)) => {
                            let context = VideoSubmitContext {
                                manager: &m,
                                dest: &dd,
                                close_card: &close_card,
                                step: &step2,
                                lookup_add: &lookup_add_submit,
                                nav: &nav2,
                                generation: probe.borrow().generation,
                            };
                            submit_probe(
                                &context,
                                playlist,
                                scheduled_at.get(),
                                playlist_queue_all_for_submit(source),
                            );
                        }
                        None => {}
                    }
                }
                return;
            }
            // Enter on an empty field stays silent (stray Enter); the Add
            // button surfaces the intake error instead.
            if url.is_empty() && from_activate {
                return;
            }
            let enqueue_manager = Rc::clone(&m);
            let enqueue_url = url.clone();
            let error_entry = url_entry.clone();
            let host_lease = step2.public_host_leases.borrow().lease_guard();
            enqueue_and_close_async(
                &dd,
                &close_card,
                scheduled_at.get(),
                move |d| async move {
                    let _host_lease = host_lease;
                    enqueue_manager
                        .enqueue_async_batched(&enqueue_url, d.as_deref(), None, referer.as_deref())
                        .await
                },
                // Form-validation pattern: the error state lives on the entry
                // itself, not in a caption underneath it.
                move |message| set_field_error(&error_entry, message),
            );
        })
    }
}

/// Connect submit, keyboard, icon, and debounced URL-edit behavior.
fn wire_url_entry(
    add_btn: &gtk4::Button,
    select_files_btn: &gtk4::Button,
    url_entry: &gtk4::Entry,
    step: Rc<VideoStep>,
    probe: Rc<RefCell<ProbeState>>,
    submit: SubmitHandler,
    manager: &Rc<DownloadManager>,
) {
    // Auto-add arms an 800 ms timer on edits. Any explicit submit inside that
    // window must disarm it: otherwise the timer re-enters submit after the
    // manual lookup started ("Still looking up…") or after it resolved (a
    // duplicate enqueue).
    let debounce: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let cancel_debounce = {
        let debounce = Rc::clone(&debounce);
        Rc::new(move || {
            if let Some(id) = debounce.borrow_mut().take() {
                id.remove();
            }
        })
    };
    let submit_now: SubmitHandler = {
        let submit = submit.clone();
        let cancel_debounce = Rc::clone(&cancel_debounce);
        Rc::new(move |source: SubmitSource| {
            cancel_debounce();
            submit(source);
        })
    };
    {
        let s = submit_now.clone();
        add_btn.connect_clicked(move |_| s(SubmitSource::Button));
    }
    {
        let s = submit_now.clone();
        select_files_btn.connect_clicked(move |_| s(SubmitSource::SelectFiles));
    }
    {
        let s = submit_now.clone();
        url_entry.connect_activate(move |_| s(SubmitSource::Enter));
    }
    // Tick icon inside the entry submits like Enter; the arrow queues every
    // item of a resolved collection; the spinner cancels the running lookup
    // (the entry is locked while it resolves).
    {
        let s = submit_now.clone();
        let step = step.clone();
        let probe = Rc::clone(&probe);
        let add_btn = add_btn.clone();
        let select_files_btn = select_files_btn.clone();
        url_entry.connect_icon_press(move |_, pos| {
            if pos != gtk4::EntryIconPosition::Secondary {
                return;
            }
            if step.looking_up.get() {
                probe.borrow_mut().bump_generation();
                abort_lookup(&step);
                set_looking_up(&step, false);
                add_btn.set_sensitive(true);
                select_files_btn.set_sensitive(true);
                sync_entry_icon(&step);
            } else if step.step_action.get() == UrlEntryAction::QueueAll {
                s(SubmitSource::Button);
            } else {
                s(SubmitSource::Enter);
            }
        });
    }

    // Sync the form skeleton while typing. The lookup itself never fires
    // on its own: pasting or editing only updates the form, and the resolve
    // starts when Add Download (or Enter) is pressed — unless auto-add is
    // on, in which case a pasted/typed URL auto-starts the lookup (debounced)
    // and the download follows automatically on resolve.
    {
        let probe = Rc::clone(&probe);
        let step2 = step.clone();
        let submit_auto = submit.clone();
        let settings_auto = manager.settings().clone();
        let last_text: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        // Complete URLs, including HLS/DASH manifests, share one tested
        // auto-add policy and the same quiet-period debounce.
        // GTK emits `changed` twice for a replace (clear, then insert). The
        // 0 ms coalescing below drops the transient "", the sync handler
        // only invalidates on a settled non-empty change, and the guard then
        // ignores an identical re-set: none may count as an edit that wipes
        // the resolved collection and re-arms auto-add.
        let entry = url_entry.clone();
        let last_text_sync = Rc::clone(&last_text);
        let probe_sync = Rc::clone(&probe);
        let step_sync = Rc::clone(&step2);
        let apply = Rc::new(move || {
            let text = entry.text().trim().to_string();
            let previous_text = last_text.borrow().clone();
            if !text_is_new(&mut last_text.borrow_mut(), &text) {
                return;
            }
            // The sync handler skips the transient empty; a settled clear
            // still invalidates the lookup (0 ms later).
            if text.is_empty() && step2.looking_up.get() {
                probe.borrow_mut().bump_generation();
                abort_lookup(&step2);
            }
            // Any settled edit leaves the previous URL behind: credentials
            // typed for it must not survive into a submit for the new URL,
            // whether or not a lookup was in flight.
            if settled_edit_wipes_credentials(&previous_text, &text) {
                wipe_step_credentials(&step2, &previous_text);
            }
            clear_field_error(&entry);
            // Auto-add: debounce the lookup so it fires after the user
            // pauses typing/pasting, not on every keystroke.
            if should_auto_add_lookup(settings_auto.auto_add_downloads(), &text)
                && auto_add_lease(&step2, &text)
            {
                if let Some(id) = debounce.borrow_mut().take() {
                    id.remove();
                }
                let s = submit_auto.clone();
                let debounce_c = Rc::clone(&debounce);
                let host = crate::video_probe::page_host(&text);
                let debounce_started = std::time::Instant::now();
                let id = glib::timeout_add_local(AUTO_ADD_LOOKUP_DEBOUNCE, move || {
                    // Clear the stored ID first: after Break the source is
                    // gone, and a later `changed` (e.g. programmatic
                    // set_text) must not remove this dead ID — that was a
                    // hard abort ("Source ID was not found").
                    *debounce_c.borrow_mut() = None;
                    tracing::info!(
                        url_host = %host,
                        debounce_ms = debounce_started.elapsed().as_millis() as u64,
                        "auto-add debounce elapsed"
                    );
                    s(SubmitSource::Auto);
                    glib::ControlFlow::Break
                });
                *debounce.borrow_mut() = Some(id);
            } else if let Some(id) = debounce.borrow_mut().take() {
                id.remove();
            }
            // A probed preview counts as video mode while its canonical URL
            // matches the entry text.
            let fresh_video = probe
                .borrow()
                .info
                .as_ref()
                .is_some_and(|p| p.page_url() == text);
            let fresh_manifest = step2
                .manifest
                .borrow()
                .as_ref()
                .is_some_and(|manifest| manifest.source_url == text);
            let fresh = fresh_video || fresh_manifest;
            // A matching native manifest or extractor preview remains visible;
            // any settled URL change invalidates both forms of preview.
            if step2
                .source_referer
                .borrow()
                .as_ref()
                .is_some_and(|(bound_url, _)| bound_url != &text)
            {
                step2.source_referer.borrow_mut().take();
            }
            if step2
                .handoff_captions
                .borrow()
                .as_ref()
                .is_some_and(|(bound_url, _)| bound_url != &text)
            {
                step2.handoff_captions.borrow_mut().take();
            }
            if step2
                .handoff_manifest_hint
                .borrow()
                .as_ref()
                .is_some_and(|(bound_url, _)| bound_url != &text)
            {
                step2.handoff_manifest_hint.borrow_mut().take();
            }
            if !fresh {
                hide_video_step(&step2);
                step2.action_revealer.set_reveal_child(false);
                probe.borrow_mut().info.take();
                clear_manifest_preview(&step2);
            }
            if crate::torrent::is_magnet(&text) {
                step2.select_files_btn.set_visible(true);
                step2.select_files_btn.set_label(&gettext("Select files"));
                step2.add_btn.set_label("");
                step2.add_btn.set_icon_name("object-select-symbolic");
                step2.add_btn.add_css_class("circular");
                step2
                    .add_btn
                    .set_tooltip_text(Some(&gettext("Queue all files")));
                step2
                    .add_btn
                    .update_property(&[gtk4::accessible::Property::Label(&gettext(
                        "Queue all files",
                    ))]);
                set_queue_all_action(&step2);
                step2.action_revealer.set_visible(true);
                step2.action_revealer.set_reveal_child(true);
            }
            // Any edit clears the lookup-in-flight state, and the icon
            // follows: the tick returns for non-empty text, the spinner
            // and the icon-less states clear.
            set_looking_up(&step2, false);
            sync_entry_icon(&step2);
        });
        let scheduled: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        url_entry.connect_changed(move |entry| {
            // A re-set of the settled text (handoff, queued drain) is not an
            // edit: aborting here would kill the live lookup while `apply`
            // ignores the identical text, leaving the spinner up and the
            // entry locked. Empty is skipped because GTK emits it transiently
            // during a replace; `apply` aborts a real clear.
            let text = entry.text().trim().to_string();
            if step_sync
                .handoff_captions
                .borrow()
                .as_ref()
                .is_some_and(|(bound_url, _)| bound_url != &text)
            {
                step_sync.handoff_captions.borrow_mut().take();
            }
            if step_sync
                .handoff_manifest_hint
                .borrow()
                .as_ref()
                .is_some_and(|(bound_url, _)| bound_url != &text)
            {
                step_sync.handoff_manifest_hint.borrow_mut().take();
            }
            let looking_up = step_sync.looking_up.get();
            if edit_invalidates_lookup(last_text_sync.borrow().as_str(), &text, looking_up) {
                // Stale *now*: a probe completing this turn must not slip past
                // the edit and (with auto-add) queue the URL being replaced.
                // Aborting here also stops the probes instead of letting them
                // read to completion for a URL the user left.
                probe_sync.borrow_mut().bump_generation();
                abort_lookup(&step_sync);
                // Credentials were typed for the previous URL: wipe them
                // now so a probe completing this turn cannot slip past.
                wipe_step_credentials(&step_sync, last_text_sync.borrow().as_str());
                // The abort drops the task that would clear the lock; reset
                // here so an edit that settles back to `last_text` can't
                // leave the spinner up and the entry locked.
                set_looking_up(&step_sync, false);
                sync_entry_icon(&step_sync);
            }
            if let Some(id) = scheduled.borrow_mut().take() {
                id.remove();
            }
            let apply = apply.clone();
            let scheduled_c = Rc::clone(&scheduled);
            let id = glib::timeout_add_local(std::time::Duration::from_millis(0), move || {
                *scheduled_c.borrow_mut() = None;
                apply();
                glib::ControlFlow::Break
            });
            *scheduled.borrow_mut() = Some(id);
        });
    }
}

/// Connect the destination folder chooser to the selected directory and row label.
fn wire_destination_chooser(
    dest_btn: &gtk4::Button,
    dest_dir: Rc<RefCell<String>>,
    dest_label: gtk4::Label,
) {
    // Destination chooser.
    {
        let dd = Rc::clone(&dest_dir);
        let dl = dest_label.clone();
        dest_btn.connect_clicked(move |b| {
            let chooser = gtk4::FileDialog::builder()
                .title(gettext("Choose download folder"))
                .accept_label(gettext("Select Folder"))
                .build();
            let root = b.root().and_downcast::<gtk4::Window>();
            let dd2 = Rc::clone(&dd);
            let dl2 = dl.clone();
            chooser.select_folder(root.as_ref(), gio::Cancellable::NONE, move |res| {
                if let Ok(f) = res
                    && let Some(p) = f.path()
                {
                    let s = p.to_string_lossy().into_owned();
                    dl2.set_text(&s);
                    *dd2.borrow_mut() = s;
                }
            });
        });
    }
}

/// Connect support-tool installation, retry, title reset, and format-name behavior.
fn wire_video_preview_actions(
    step: Rc<VideoStep>,
    probe: Rc<RefCell<ProbeState>>,
    kick_video: VideoLookupKick,
    manager: &Rc<DownloadManager>,
    video_install_btn: &gtk4::Button,
    video_retry_btn: &gtk4::Button,
) {
    // Install / retry / revert / audio-mode wiring.
    {
        let step2 = step.clone();
        let kick = kick_video.clone();
        let btn_weak = video_install_btn.downgrade();
        // Outside Flatpak there is no bundled binary and host packages can't
        // be installed from here: guide through self-install instead.
        if !crate::video_tools::in_flatpak() {
            video_install_btn.set_label(&gettext("How to Install"));
            video_install_btn
                .set_tooltip_text(Some(&gettext("Show terminal install instructions")));
        }
        video_install_btn.connect_clicked(move |_| {
            let Some(btn) = btn_weak.upgrade() else {
                return;
            };
            if !crate::video_tools::in_flatpak() {
                let kick_b = kick.clone();
                crate::install_help::show(&btn, move || kick_b(true, SubmitSource::Button));
                return;
            }
            // Flatpak: attach the progress strip to the Install button.
            let (step_stage, step_error, step_done) = (step2.clone(), step2.clone(), step2.clone());
            let kick_b = kick.clone();
            crate::install_progress::run(
                &btn,
                crate::install_progress::ToolOperation::Install,
                move |stage| {
                    step_stage.tools.set_subtitle(&stage);
                },
                move |error, completed| {
                    let summary = crate::install_progress::summarize_changes(&completed, &[]);
                    let subtitle = if completed.is_empty() {
                        error
                    } else {
                        format!("{summary} • {error}")
                    };
                    step_error.tools.set_subtitle(&subtitle);
                },
                move |completed| {
                    let summary = crate::install_progress::summarize_changes(&completed, &[]);
                    step_done.tools.set_subtitle(&summary);
                    // Re-probe, don't just refresh: an unlisted URL that led
                    // here for missing tools has no preview yet.
                    kick_b(true, SubmitSource::Button);
                },
                None, // Fresh install: show all tools.
            );
        });
    }
    {
        let kick = kick_video.clone();
        video_retry_btn.connect_clicked(move |_| kick(true, SubmitSource::Button));
    }
    // One-click restore of the title default (audio-aware, like submit).
    {
        let (name, step_c, probe) = (step.name.clone(), Rc::clone(&step), Rc::clone(&probe));
        let settings = manager.settings().clone();
        step.revert.connect_clicked(move |_| {
            let url = step_c.url_entry.text().trim().to_string();
            let resolved = probe.borrow().fresh_info(&url);
            if let Some(p) = resolved.as_ref() {
                let seeded = default_name_for(
                    &settings,
                    p.title(),
                    selected_audio_only(&step_c),
                );
                name.set_text(&seeded);
                *step_c.auto_name.borrow_mut() = Some(AutoName {
                    generation: probe.borrow().generation,
                    url,
                    text: seeded,
                });
                name.grab_focus();
            }
        });
    }
    // Changing the format pick re-seeds an untouched name: the resolve-time
    // seed ran under the other mode, so without this the row keeps a
    // video-container name for an audio download (or vice versa). An edited
    // name is never clobbered.
    {
        let (name, step_c, probe) = (step.name.clone(), Rc::clone(&step), Rc::clone(&probe));
        let settings = manager.settings().clone();
        step.format.connect_selected_notify(move |_| {
            let url = step_c.url_entry.text().trim().to_string();
            let generation = probe.borrow().generation;
            let resolved = probe.borrow().fresh_info(&url);
            if let Some(p) = resolved.as_ref() {
                let active = selected_audio_only(&step_c);
                let current = name.text().to_string();
                if current.trim().is_empty()
                    || current == default_name_for(&settings, p.title(), !active)
                {
                    let seeded = default_name_for(&settings, p.title(), active);
                    name.set_text(&seeded);
                    *step_c.auto_name.borrow_mut() = Some(AutoName {
                        generation,
                        url,
                        text: seeded,
                    });
                }
            }
        });
    }
}

/// Build the inline New Download card. The returned [`AddCard`] owns the
/// widget and the open/toggle entry points; the card starts collapsed.
pub fn build_add_card(manager: Rc<DownloadManager>) -> AddCard {
    let open_state = Rc::new(OpenState::default());
    // Shared scheduled-download timestamp: set by the schedule picker UI,
    // read by every enqueue path. None = start immediately.
    let scheduled_at: Rc<Cell<Option<i64>>> = Rc::new(Cell::new(None));

    // Card chrome: a slide-down revealer so the card animates in under the
    // header; collapsed it takes no space.
    let revealer = gtk4::Revealer::builder()
        .transition_type(gtk4::RevealerTransitionType::SlideDown)
        .reveal_child(false)
        .build();
    let card = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    card.set_widget_name("inline-add-card");
    card.set_margin_start(12);
    card.set_margin_end(12);
    // The bottom margin supplies the 12px gap to the download list, keeping
    // the form from sitting flush against it.
    card.set_margin_bottom(12);
    // No .card class: each AdwPreferencesGroup below renders as its own
    // flush card (rows touch the group's edge). Horizontal margins align
    // the form with the main list.

    // No in-card title: the card only opens from explicit "New Download"
    // affordances (+, Ctrl+N, the empty-state pill), so restating it is
    // redundant. The navigation page below keeps the accessible name.
    // Dismissal is the header `+` toggle (now stateful) and Escape — the
    // card has no window controls, and a fourth URL-row action was noise
    // next to Add/options.

    let nav = adw::NavigationView::new();
    // HIG form sizing: cap the card at 600px on wide windows instead of
    // stretching the URL field with the window. AdwClamp hands the child
    // the full width below the threshold, so narrow windows are untouched.
    let clamp = adw::Clamp::builder().maximum_size(600).build();
    clamp.set_child(Some(&nav));
    card.append(&clamp);
    revealer.set_child(Some(&card));

    // Form page: URL row (entry + Add), the gallery collection row, the
    // gear options, then the video preview block. Each AdwPreferencesGroup
    // is its own card; the 12px form spacing separates the cards (HIG).
    let form = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    let UrlControls {
        url_bar,
        url_entry,
        spinner_paintable,
        select_files_btn,
        add_btn,
        action_revealer,
        cancel_btn,
        opts_revealer,
    } = build_url_controls();
    form.append(&url_bar);
    let public_host_leases: PublicHostLeases =
        Rc::new(RefCell::new(PublicHostLeaseScope::default()));
    let (step, video_revealer, video_install_btn, video_retry_btn, signin_box) =
        build_video_preview(
            &url_entry,
            spinner_paintable,
            &action_revealer,
            &select_files_btn,
            &add_btn,
            Rc::clone(&public_host_leases),
        );
    wire_video_preview(Rc::clone(&step));
    // Collection row sits directly under the URL bar, above the gear options.
    form.append(&step.collection_group);
    form.append(&opts_revealer);
    form.append(&signin_box);
    form.append(&video_revealer);

    let DownloadOptionsUi {
        content: opts_box,
        torrent_btn,
        torrent_row,
        dest_label,
        dest_btn,
        schedule_switch,
    } = build_download_options(&manager, &scheduled_at);
    opts_revealer.set_child(Some(&opts_box));

    // Validation errors live on the fields themselves (error class +
    // tooltip + accessible description), so there is no error caption under
    // the URL bar: the form never shifts when an error appears or clears.
    let form_page = adw::NavigationPage::builder()
        .tag("form")
        .title(gettext("New Download"))
        .can_pop(false)
        .child(&form)
        .build();
    nav.push(&form_page);

    // Shared probe state: generation counter, in-flight marker, last
    // resolved URL and probe result. A second Add press while a lookup is
    // still in flight is suppressed by the marker; without it both would
    // spawn yt-dlp and the loser's result would be discarded by the
    // generation guard anyway.
    let probe = Rc::new(RefCell::new(ProbeState::default()));
    // Queued URL from context menu/share while a probe is in flight: the
    // open() handler stores it here, and the probe completion auto-starts it.
    let pending_url: Rc<RefCell<VecDeque<PendingUrl>>> = Rc::new(RefCell::new(VecDeque::new()));
    // The form's Add button, desensitized while a lookup is in flight (a
    // dead button says so upfront). Every terminal state re-enables it.
    let lookup_add: Rc<RefCell<Option<gtk4::Button>>> = Rc::new(RefCell::new(None));
    lookup_add.replace(Some(add_btn.clone()));
    let dest_dir = Rc::new(RefCell::new(manager.effective_download_dir()));

    // Collapse the card and reset the form to a fresh state, like closing the
    // old dialog: reopening always starts clean, including the destination.
    let close_card: Rc<dyn Fn()> = {
        let revealer = revealer.clone();
        let open_state = Rc::clone(&open_state);
        let probe = Rc::clone(&probe);
        let url_entry = url_entry.clone();
        let step = Rc::clone(&step);
        let torrent_row = torrent_row.clone();
        let lookup_add = Rc::clone(&lookup_add);
        let nav = nav.clone();
        let dest_dir = Rc::clone(&dest_dir);
        let dest_label = dest_label.clone();
        let opts_revealer = opts_revealer.clone();
        let manager = Rc::clone(&manager);
        let scheduled_at = Rc::clone(&scheduled_at);
        let schedule_switch = schedule_switch.clone();
        let public_host_leases = Rc::clone(&public_host_leases);
        Rc::new(move || {
            // A closed card no longer has any outstanding requests or preview
            // actions that need the browser-handoff DNS policy.
            public_host_leases.borrow_mut().close();
            open_state.set(false);
            // Cancel any in-flight probe and drop its state; the
            // generation bump discards the stale completion.
            probe.borrow_mut().reset();
            revealer.set_reveal_child(false);
            reset_video_step(&step);
            clear_field_error(&url_entry);
            clear_field_error(&torrent_row);
            set_lookup_add(&lookup_add, true);
            let default_dir = manager.effective_download_dir();
            dest_dir.replace(default_dir.clone());
            dest_label.set_text(&default_dir);
            // The options reopen collapsed with the default destination,
            // like every other row of the fresh form.
            opts_revealer.set_reveal_child(false);
            // Reset the schedule picker: a stale timestamp must not leak
            // into the next download.
            scheduled_at.set(None);
            schedule_switch.set_active(false);
            // Clearing the URL fires the changed handler, which hides the
            // step again; the generation bump keeps it from touching probe
            // state.
            url_entry.set_text("");
            while nav.visible_page_tag().as_deref() != Some("form") {
                if !nav.pop() {
                    break;
                }
            }
        })
    };

    // Gallery "Select files…" opener: set once at build time.
    *step.gallery_select_opener.borrow_mut() = Some(make_gallery_picker_opener(
        step.clone(),
        &nav,
        manager.clone(),
        dest_dir.clone(),
        close_card.clone(),
        scheduled_at.clone(),
    ));

    // X button dismisses the card, like the header toggle and Escape.
    {
        let close = Rc::clone(&close_card);
        cancel_btn.connect_clicked(move |_| close());
    }

    let kick_video = build_video_lookup_kicker(VideoLookupContext {
        probe: Rc::clone(&probe),
        step: Rc::clone(&step),
        url_entry: url_entry.clone(),
        manager: Rc::clone(&manager),
        dest_dir: Rc::clone(&dest_dir),
        close_card: Rc::clone(&close_card),
        scheduled_at: Rc::clone(&scheduled_at),
        pending_url: Rc::clone(&pending_url),
        open_state: Rc::clone(&open_state),
        nav: nav.clone(),
        lookup_add: Rc::clone(&lookup_add),
    });

    let submit = build_submit_handler(SubmitContext {
        manager: Rc::clone(&manager),
        dest_dir: Rc::clone(&dest_dir),
        url_entry: url_entry.clone(),
        close_card: Rc::clone(&close_card),
        probe: Rc::clone(&probe),
        step: Rc::clone(&step),
        kick_video: Rc::clone(&kick_video),
        lookup_add: Rc::clone(&lookup_add),
        nav: nav.clone(),
        scheduled_at: Rc::clone(&scheduled_at),
    });

    wire_url_entry(
        &add_btn,
        &select_files_btn,
        &url_entry,
        Rc::clone(&step),
        Rc::clone(&probe),
        Rc::clone(&submit),
        &manager,
    );

    wire_destination_chooser(&dest_btn, Rc::clone(&dest_dir), dest_label.clone());

    wire_torrent_picker(
        &torrent_btn,
        manager.clone(),
        dest_dir.clone(),
        close_card.clone(),
        &nav,
        torrent_row.clone(),
        Rc::clone(&scheduled_at),
    );

    wire_video_preview_actions(
        Rc::clone(&step),
        Rc::clone(&probe),
        Rc::clone(&kick_video),
        &manager,
        &video_install_btn,
        &video_retry_btn,
    );

    // Escape collapses the card.
    {
        let key = gtk4::EventControllerKey::new();
        let close_card = close_card.clone();
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk4::gdk::Key::Escape {
                close_card();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        card.add_controller(key);
    }

    // Open/toggle entry points.
    let reveal = {
        let revealer = revealer.clone();
        let open_state = Rc::clone(&open_state);
        let step_open = Rc::clone(&step);
        Rc::new(move || {
            open_state.set(true);
            step_open.card_open.set(true);
            revealer.set_reveal_child(true);
        })
    };
    let open = {
        let reveal = Rc::clone(&reveal);
        let open_state = Rc::clone(&open_state);
        let public_host_leases = Rc::clone(&public_host_leases);
        let url_entry = url_entry.clone();
        let source_referer = Rc::clone(&step.source_referer);
        let handoff_captions = Rc::clone(&step.handoff_captions);
        let handoff_manifest_hint = Rc::clone(&step.handoff_manifest_hint);
        let probe = Rc::clone(&probe);
        let pending_url = Rc::clone(&pending_url);
        // The last URL the clipboard auto-paste inserted: a stale clipboard
        // link pastes once, not on every fresh open. Persisted so a restart
        // doesn't forget and re-paste the stale link.
        // Only a digest is kept: a clipboard link can carry a token, and
        // "same link as last time" needs nothing more.
        let last_auto_paste: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new({
            let saved = manager.settings().last_auto_paste();
            if saved.is_empty() { None } else { Some(saved) }
        }));
        Rc::new(
            move |initial_url: Option<String>,
                  initial_referer: Option<String>,
                  initial_captions: Vec<crate::extension_server::Caption>,
                  initial_manifest_hint: Option<crate::extension_server::ManifestHint>| {
                public_host_leases.borrow_mut().activate();
                let already = open_state.is_open();
                reveal();
                // Dropped/opened URLs land here pre-filled: setting the text syncs the form, and the
                // lookup itself starts on Add/Enter like any other entry.
                // If a probe is already in flight, queue the URL: it auto-starts
                // when the current probe finishes (see the completion handler).
                // Also queue if the entry holds an unprobed URL: replacing it
                // would lose the first link.
                if let Some(raw) = initial_url {
                    if let Some(normalized) = queued_handoff_url(&raw) {
                        let st = probe.borrow();
                        let busy = st.inflight.is_some();
                        let has_unprobed = !busy
                            && st.info.is_none()
                            && !url_entry.text().trim().is_empty()
                            && url_entry.text().trim() != normalized;
                        drop(st);
                        if busy || has_unprobed {
                            // FIFO: rapid sends must not overwrite each other.
                            // Keep captions with their exact URL; a later click
                            // must not borrow metadata from the current card.
                            let mut queue = pending_url.borrow_mut();
                            if let Some((_, _, queued_captions, _)) = queue.iter_mut().find(
                                |(queued_url, queued_referer, _, queued_hint)| {
                                    queued_url == &normalized
                                        && queued_referer == &initial_referer
                                        && queued_hint == &initial_manifest_hint
                                },
                            ) {
                                *queued_captions = initial_captions;
                            } else {
                                queue.push_back((
                                    normalized.clone(),
                                    initial_referer.clone(),
                                    initial_captions,
                                    initial_manifest_hint,
                                ));
                            }
                            return;
                        }
                        url_entry.set_text(&normalized);
                        *source_referer.borrow_mut() = initial_referer
                            .filter(|referer| !referer.is_empty())
                            .map(|referer| (normalized.clone(), referer));
                        *handoff_captions.borrow_mut() =
                            Some((normalized.clone(), initial_captions));
                        *handoff_manifest_hint.borrow_mut() =
                            initial_manifest_hint.map(|hint| (normalized, hint));
                    }
                } else if !already && url_entry.text().trim().is_empty() {
                    let next = { pending_url.borrow_mut().pop_front() };
                    if let Some((next, referer, captions, manifest_hint)) = next {
                        // A manifest preview may have held this FIFO entry until
                        // the user dismissed it. Resume the oldest queued URL first.
                        url_entry.set_text(&next);
                        *source_referer.borrow_mut() =
                            referer.map(|referer| (next.clone(), referer));
                        *handoff_captions.borrow_mut() = Some((next.clone(), captions));
                        *handoff_manifest_hint.borrow_mut() =
                            manifest_hint.map(|hint| (next, hint));
                    } else {
                        // Single clipboard read per fresh open; no watch, no polling.
                        let url_entry = url_entry.clone();
                        let source_referer = Rc::clone(&source_referer);
                        let handoff_captions = Rc::clone(&handoff_captions);
                        let handoff_manifest_hint = Rc::clone(&handoff_manifest_hint);
                        let last_auto_paste = Rc::clone(&last_auto_paste);
                        glib::spawn_future_local(async move {
                            let clipboard = gtk4::gdk::Display::default().map(|d| d.clipboard());
                            let Some(clipboard) = clipboard else { return };
                            let Ok(Some(text)) = clipboard.read_text_future().await else {
                                return;
                            };
                            if !url_entry.text().trim().is_empty() {
                                return;
                            }
                            let pasted = text.trim().to_string();
                            if let Ok(normalized) = crate::download::normalize_url(&pasted) {
                                // Paste once: skip a link this auto-paste already inserted.
                                let fingerprint = paste_fingerprint(&normalized);
                                if last_auto_paste.borrow().as_deref() == Some(fingerprint.as_str())
                                {
                                    return;
                                }
                                url_entry.set_text(&normalized);
                                source_referer.borrow_mut().take();
                                handoff_captions.borrow_mut().take();
                                handoff_manifest_hint.borrow_mut().take();
                                *last_auto_paste.borrow_mut() = Some(fingerprint.clone());
                                // Persist so a restart doesn't re-paste the stale link.
                                // The manager Rc isn't available in this async block;
                                // settings are global via the default AppSettings.
                                crate::settings::AppSettings::new()
                                    .set_last_auto_paste(&fingerprint);
                            }
                        });
                    }
                }
                // Keyboard-first: focus lands in the URL field so typing starts a
                // download with no tab stops.
                url_entry.grab_focus();
            },
        )
    };
    let toggle = {
        let open = Rc::clone(&open);
        let open_state = Rc::clone(&open_state);
        let close_card = Rc::clone(&close_card);
        Rc::new(move || {
            if open_state.is_open() {
                close_card();
            } else {
                open(None, None, Vec::new(), None);
            }
        })
    };
    let open_torrent_picker = {
        let reveal = Rc::clone(&reveal);
        let nav = nav.clone();
        let manager = manager.clone();
        let dest_dir = Rc::clone(&dest_dir);
        let close_card = Rc::clone(&close_card);
        let scheduled_at = Rc::clone(&scheduled_at);
        Rc::new(
            move |file_name: String,
                  bytes: Vec<u8>,
                  entries: Vec<crate::torrent::TorrentFileEntry>| {
                reveal();
                push_torrent_picker_page(
                    PickerContext {
                        nav: &nav,
                        manager: manager.clone(),
                        dest_dir: dest_dir.clone(),
                        close_card: close_card.clone(),
                    },
                    Rc::clone(&scheduled_at),
                    TorrentPickerSelection {
                        file_name,
                        source: TorrentPickerSource::File { bytes },
                        entries,
                    },
                );
            },
        )
    };

    AddCard {
        widget: revealer.upcast(),
        nav: nav.clone(),
        public_host_leases,
        open,
        toggle,
        open_torrent_picker,
        state: Rc::clone(&open_state),
    }
}

/// Build the gallery "Select files…" opener: reads the current card state
/// (URL, filter, title) at click time, runs the bounded enumeration in the
/// background, then pushes the checklist picker.
fn make_gallery_picker_opener(
    step: Rc<VideoStep>,
    nav: &adw::NavigationView,
    manager: Rc<DownloadManager>,
    dest_dir: Rc<RefCell<String>>,
    close_card: Rc<dyn Fn()>,
    scheduled_at: Rc<Cell<Option<i64>>>,
) -> Rc<dyn Fn()> {
    let step2 = step.clone();
    let nav2 = nav.clone();
    let manager2 = manager.clone();
    let dest2 = dest_dir.clone();
    let close2 = close_card.clone();
    let scheduled2 = scheduled_at.clone();
    Rc::new(move || {
        let (url, filter, title) = match step2.gallery_card.borrow().as_ref() {
            Some(card) => (
                card.url().to_string(),
                *card.filter.borrow(),
                step2.gallery_info.title().to_string(),
            ),
            None => return,
        };
        let submitted_url = step2.url_entry.text().trim().to_string();
        let referer = source_referer_for(&step2, &submitted_url);
        // A previous enumeration is superseded: abort it (kills
        // gallery-dl) instead of letting it probe on.
        abort_enumeration(&step2);
        let my_gen = step2.enumerate_gen.get();
        // Disable the button and show a loading label while enumerating;
        // the picker replaces it on success.
        let loading_label = gettext("Loading…");
        let orig_label = step2.select_files_btn.label().unwrap_or_default();
        step2.select_files_btn.set_sensitive(false);
        step2.select_files_btn.set_label(&loading_label);
        let step3 = step2.clone();
        let nav3 = nav2.clone();
        let manager3 = manager2.clone();
        let dest3 = dest2.clone();
        let close3 = close2.clone();
        let scheduled3 = scheduled2.clone();
        let picker_settings = crate::settings::AppSettings::new();
        let browser3 = picker_settings.cookies_browser();
        let proxy3 =
            crate::download::DownloadOptions::from_settings(&picker_settings).proxy_config();
        glib::spawn_future_local(async move {
            let restore_btn = || {
                step3.select_files_btn.set_sensitive(true);
                step3.select_files_btn.set_label(&orig_label);
            };
            // The collection row is normally visible; an enumeration
            // failure replaces its count subtitle with the error.
            let show_error = |msg: &str| {
                step3.collection_group.set_visible(true);
                step3.gallery_info.set_subtitle(msg);
                step3.gallery_info.set_visible(true);
            };
            let proxy3 = match proxy3 {
                Ok(proxy) => proxy,
                Err(e) => {
                    restore_btn();
                    show_error(&e);
                    return;
                }
            };
            let tool = match gio::spawn_blocking(crate::gallery_argv::resolve_tool).await {
                Ok(Ok(tool)) => tool,
                Ok(Err(error)) => {
                    tracing::warn!("gallery picker: no gallery-dl: {error}");
                    restore_btn();
                    show_error(&gettext(
                        "Could not list files: gallery-dl is not installed",
                    ));
                    return;
                }
                Err(error) => {
                    tracing::error!(error = ?error, "gallery picker tool resolution worker failed");
                    restore_btn();
                    show_error(&gettext("Could not list files: tool lookup failed"));
                    return;
                }
            };
            let url_c = url.clone();
            // The enumeration is detached from the card's GLib future. Keep
            // the current URL and inherited child-host leases alive until the
            // gallery-dl request exits, including a close/abort race.
            let enumeration_lease_guard = step3.public_host_leases.borrow().lease_guard();
            let (items_tx, mut items_rx) = tokio::sync::mpsc::channel(
                crate::gallery_probe::GALLERY_ENUMERATION_CHANNEL_CAPACITY,
            );
            let enumeration_referer = referer.clone();
            let picker_login = match validate_step_login(
                step3.signin_switch.is_active(),
                &step3.login_username.text(),
                &step3.login_password.text(),
            ) {
                Ok(login) => login,
                Err(e) => {
                    restore_btn();
                    show_error(&login_error_text(e));
                    return;
                }
            };
            // The picker download job reuses this snapshot: editing the
            // sign-in rows mid-enumeration must not diverge the download
            // credentials from the ones that produced the listing.
            let picker_login_for_source = picker_login.clone();
            let picker_scrub_login = picker_login.clone();
            let picker_config_guard = match &picker_login {
                Some(l) => match crate::download_auth::StagedLoginConfig::for_gallery(l) {
                    Ok(g) => Some(g),
                    Err(e) => {
                        restore_btn();
                        show_error(&format!(
                            "{}: {e}",
                            gettext("Could not stage sign-in credentials")
                        ));
                        return;
                    }
                },
                None => None,
            };
            let handle =
                crate::runtime::tokio_rt().spawn(enumeration_lease_guard.hold(async move {
                    // Unified auth: handoff jar first, browser export as
                    // fallback (was handoff-only: auth-gated galleries could
                    // list nothing here but download fine).
                    let mut auth =
                        crate::inline_gallery::resolve_gallery_auth(&url_c, browser3.as_str());
                    auth.login = picker_login.clone();
                    let referer_context = enumeration_referer.as_deref().map(|source| {
                        crate::referrer::RefererContext {
                            source,
                            target: &url_c,
                        }
                    });
                    let options = crate::gallery_probe::GalleryEnumerationOptions {
                        cookies_file: auth.cookies_path.as_deref(),
                        cookies_browser: auth.cookies_browser.as_deref(),
                        user_agent: auth.user_agent.as_deref(),
                        referer_context,
                        filter,
                        proxy: proxy3.as_ref(),
                        login_config: picker_config_guard.as_ref().map(|guard| guard.path()),
                    };
                    let r = crate::gallery_probe::enumerate_gallery_files_streamed_with_proxy(
                        &tool, &url_c, options, items_tx,
                    )
                    .await;
                    drop(auth);
                    r
                }));
            *step3.enumerate_abort.borrow_mut() = Some(handle.abort_handle());
            // Fill the picker as items arrive: it opens on the first one, so
            // a huge gallery never blocks the UI on the full listing.
            let mut page: Option<crate::inline_gallery::GalleryPickerStream> = None;
            let mut batch: Vec<crate::gallery_probe::GalleryItem> = Vec::new();
            while let Some(item) = items_rx.recv().await {
                batch.push(item);
                // Coalesce whatever else already arrived into one append:
                // one items-changed and one relayout per burst.
                while let Ok(next) = items_rx.try_recv() {
                    batch.push(next);
                }
                if page.is_none() {
                    // Superseded (newer click, card close, new lookup):
                    // stay quiet — the newer task owns the UI now.
                    if step3.enumerate_gen.get() != my_gen {
                        handle.abort();
                        return;
                    }
                    // Stale guard: the card may have been closed or a new
                    // URL pasted while enumerating; don't push a picker for
                    // the old gallery onto the new card's nav stack. The
                    // picker replaces the card's loading button from here on.
                    let still_current = step3
                        .gallery_card
                        .borrow()
                        .as_ref()
                        .map(|card| card.url() == url)
                        .unwrap_or(false);
                    if !still_current {
                        handle.abort();
                        return;
                    }
                    restore_btn();
                    remember_step_login(&step3);
                    page = match crate::inline_gallery::push_gallery_picker_page(
                        PickerContext {
                            nav: &nav3,
                            manager: manager3.clone(),
                            dest_dir: dest3.clone(),
                            close_card: close3.clone(),
                        },
                        scheduled3.get(),
                        crate::inline_gallery::GalleryPickerSource {
                            title: title.clone(),
                            url: url.clone(),
                            referer: referer.clone(),
                            filter,
                            login: picker_login_for_source.clone(),
                        },
                        crate::gallery_grid::GalleryGrid::new(),
                    ) {
                        Some(page) => Some(page),
                        // Another picker already owns the screen: the
                        // enumeration has nowhere to land — drop out.
                        None => {
                            handle.abort();
                            return;
                        }
                    };
                }
                // Items buffered before a supersede must not land on the page.
                if step3.enumerate_gen.get() != my_gen {
                    handle.abort();
                    break;
                }
                if let Some(page) = page.as_ref() {
                    page.append(&batch);
                }
                batch.clear();
            }
            let result = handle.await;
            // Superseded: the newer task owns the card, so stay quiet — but
            // a picker for this gallery already on screen must still be
            // enabled, or nothing ever un-gates its action bar.
            if step3.enumerate_gen.get() != my_gen {
                if let Some(page) = page.as_ref() {
                    page.mark_loaded();
                }
                return;
            }
            match result {
                Ok(Ok(_)) => match page {
                    Some(page) => page.mark_loaded(),
                    None => {
                        // Stream ended without a single item.
                        restore_btn();
                        show_error(&gettext("No files found"));
                    }
                },
                Ok(Err(e)) => {
                    let scrubbed = crate::download_auth::scrub_credentials(
                        &format!("{e:?}"),
                        picker_scrub_login.as_ref(),
                    );
                    tracing::warn!(
                        "gallery picker: enumeration failed: {}",
                        crate::backend_debug::redact_query_tokens(&scrubbed)
                    );
                    match page {
                        // Partial list: keep it selectable, surface the
                        // failure under the entries.
                        Some(page) => page.show_error(&gettext("Could not list files")),
                        None => {
                            restore_btn();
                            show_error(&gettext("Could not list files"));
                        }
                    }
                }
                Err(e) => {
                    // Aborted or panicked: the abort path returns above
                    // via the generation guard, so this is a real failure.
                    let scrubbed = crate::download_auth::scrub_credentials(
                        &format!("{e:?}"),
                        picker_scrub_login.as_ref(),
                    );
                    tracing::warn!(
                        "gallery picker: enumeration task failed: {}",
                        crate::backend_debug::redact_query_tokens(&scrubbed)
                    );
                    match page {
                        Some(page) => page.show_error(&gettext("Could not list files")),
                        None => {
                            restore_btn();
                            show_error(&gettext("Could not list files"));
                        }
                    }
                }
            }
        });
    })
}

fn show_gallery_ready(v: &VideoStep, card: crate::gallery_card::GalleryCard, title: &str) {
    hide_video_step(v);
    set_looking_up(v, false);
    v.is_gallery.set(true);
    let count_label = gallery_count_label(&card.items);
    // Store the card first so the filter handler can access it.
    *v.gallery_card.borrow_mut() = Some(card);
    // A superseded enumeration can leave the button on "Loading…"; every
    // resolved gallery row gets a working opener.
    v.select_files_btn.set_sensitive(true);
    v.select_files_btn.set_label(&gettext("Select files"));
    v.select_files_btn.set_visible(true);
    v.add_btn.set_label("");
    v.add_btn.set_icon_name("object-select-symbolic");
    v.add_btn.add_css_class("circular");
    v.add_btn
        .set_tooltip_text(Some(&gettext("Queue all files")));
    v.add_btn
        .update_property(&[gtk4::accessible::Property::Label(&gettext(
            "Queue all files",
        ))]);
    set_queue_all_action(v);
    // The collection row carries the title and preview count. When the
    // five-item probe cap is reached, the subtitle is a lower bound, not a total.
    v.gallery_filter.set_active_name(Some("all"));
    refresh_gallery_info(v, title, &count_label);
    v.collection_group.set_visible(true);
    v.gallery_info.set_visible(true);
    v.gallery_filter_wrap.set_visible(true);
    // Reveal the block.
    v.action_revealer.set_visible(true);
    v.action_revealer.set_reveal_child(true);
    v.group_revealer.set_visible(true);
    v.group_revealer.set_reveal_child(true);
    sync_entry_icon(v);
}

/// Fill the collection row: title for the queued job, counts as subtitle.
fn refresh_gallery_info(v: &VideoStep, title: &str, count_label: &str) {
    v.gallery_info.set_title(title);
    v.gallery_info.set_subtitle(count_label);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_identified_manifest_preview_is_reused_only_for_the_same_url() {
        let opaque = "https://cdn.example.test/api/playback?id=opaque";

        assert!(should_use_native_manifest_preview(
            opaque,
            Some(opaque),
            true,
            None,
        ));
        assert!(!should_use_native_manifest_preview(
            opaque,
            Some(opaque),
            false,
            None,
        ));
        assert!(!should_use_native_manifest_preview(
            opaque,
            Some("https://cdn.example.test/api/other?id=opaque"),
            true,
            None,
        ));
        assert!(should_use_native_manifest_preview(
            opaque,
            None,
            false,
            Some(crate::extension_server::ManifestHint::Hls),
        ));
    }

    #[test]
    fn transient_ytdlp_fallback_requires_an_authenticated_opaque_manifest_hint() {
        let opaque = "https://cdn.example.test/api/playback?id=opaque";
        assert!(should_fallback_to_ytdlp_on_retryable_failure(opaque, true));
        assert!(!should_fallback_to_ytdlp_on_retryable_failure(
            opaque, false
        ));

        let text_hls = "https://cdn.example.test/hls/playlist.txt?token=x";
        assert!(should_fallback_to_ytdlp_on_retryable_failure(
            text_hls, true
        ));
        assert!(!should_fallback_to_ytdlp_on_retryable_failure(
            text_hls, false
        ));

        let ordinary_manifest = "https://cdn.example.test/master.m3u8";
        assert!(!should_fallback_to_ytdlp_on_retryable_failure(
            ordinary_manifest,
            true
        ));
        assert!(!should_fallback_to_ytdlp_on_retryable_failure(
            "http://cdn.example.test/api/playback?id=opaque",
            true,
        ));
    }

    #[test]
    fn auto_reveal_signin_only_for_auth_errors_with_switch_off() {
        let auth = "[instagram:story] You need to log in to access this content";
        assert!(should_auto_reveal_signin(auth, false));
        assert!(!should_auto_reveal_signin(auth, true));
        assert!(!should_auto_reveal_signin(
            "ERROR: Video unavailable",
            false
        ));
        assert!(!should_auto_reveal_signin("", false));
    }

    #[test]
    fn signin_section_shows_only_on_established_need() {
        assert!(!signin_section_visible(false));
        // The switch lives inside the section box: with a need
        // established the box stays visible regardless of the switch,
        // so toggling off only hides the credential rows.
        assert!(signin_section_visible(true));
    }

    #[test]
    fn userpass_prompt_only_when_the_site_authenticates_that_way() {
        let login = "[instagram:story] You need to log in to access this content";
        // Cookies-only remedy (YouTube bot-check): no password prompt.
        assert!(!userpass_signin_warranted(
            "Sign in to confirm you're not a bot. Use --cookies-from-browser or --cookies",
            false
        ));
        // OAuth named: no password prompt.
        assert!(!userpass_signin_warranted(
            "gallery-dl oauth:pixiv is required (missing refresh-token)",
            false
        ));
        // Generic login demand with no method named: prompt as before.
        assert!(userpass_signin_warranted(login, false));
        // yt-dlp "any" hint (cookies *and* --username): prompt.
        assert!(userpass_signin_warranted(
            "Use --cookies, --cookies-from-browser, --username and --password",
            false
        ));
        // Already open: never re-trigger.
        assert!(!userpass_signin_warranted(login, true));
    }

    #[test]
    fn signin_complete_matches_credential_validity() {
        assert!(signin_complete("alice", "s3cret"));
        assert!(signin_complete("alice", ""));
        assert!(signin_complete("  alice  ", "s3cret"));
        assert!(!signin_complete("", "s3cret"));
        assert!(!signin_complete("   ", ""));
        // Same validity rules as the attempt itself: anything step_login
        // would reject must not collapse behind a "signed in" summary.
        // (Leading dashes are valid: credentials travel by config file.)
        assert!(!signin_complete("al ice", "pw"));
        assert!(signin_complete("-alice", "pw"));
        assert!(signin_complete("alice", "-pw"));
        assert!(!signin_complete("alice", "p\nw"));
    }

    #[test]
    fn signin_summary_describes_state() {
        let prompt = signin_summary("", false, false);
        assert!(!prompt.is_empty());
        assert_eq!(signin_summary("alice", false, true), "alice");
        // Wording pin: the summary says "saved in keyring" (maintainer decision).
        assert_eq!(
            signin_summary("alice", true, true),
            "alice · saved in keyring"
        );
        assert_eq!(signin_summary("alice", true, false), prompt);
        assert_eq!(signin_summary("  alice ", false, true), "alice");
        assert_eq!(signin_summary("   ", true, true), prompt);
        assert_eq!(signin_summary("", true, true), prompt);
    }

    #[test]
    fn validate_step_login_distinguishes_off_untouched_valid_and_invalid() {
        use crate::download_auth::LoginCredentialError;
        // Switch off: never an error, never credentials.
        assert!(
            validate_step_login(false, "al ice", "pw")
                .unwrap()
                .is_none()
        );
        // Switch on but untouched: no intent expressed, anonymous attempt.
        assert!(validate_step_login(true, "", "").unwrap().is_none());
        assert!(validate_step_login(true, "   ", "").unwrap().is_none());
        // Valid pair (incl. username-only) passes through.
        let some = validate_step_login(true, "alice", "s3cret")
            .unwrap()
            .unwrap();
        assert_eq!(some.username(), "alice");
        assert!(validate_step_login(true, "alice", "").unwrap().is_some());
        // Invalid input is named, never silently dropped to anonymous.
        assert_eq!(
            validate_step_login(true, "al ice", "pw").unwrap_err(),
            LoginCredentialError::UsernameChars
        );
        assert_eq!(
            validate_step_login(true, "", "pw").unwrap_err(),
            LoginCredentialError::EmptyUsername
        );
    }

    #[test]
    fn playlist_queue_all_is_reserved_for_the_primary_button() {
        assert!(playlist_queue_all_for_submit(SubmitSource::Button));
        assert!(!playlist_queue_all_for_submit(SubmitSource::Enter));
        assert!(!playlist_queue_all_for_submit(SubmitSource::SelectFiles));
        assert!(!playlist_queue_all_for_submit(SubmitSource::Auto));
    }

    #[test]
    fn playlist_format_choice_preserves_best_and_maps_the_full_quality_ladder() {
        assert_eq!(
            playlist_format_labels().first().map(String::as_str),
            Some("Best")
        );
        assert_eq!(
            playlist_format_choice(0, "best"),
            ("best".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(0, "1080p"),
            ("best".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(1, "1080p"),
            ("2160p".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(2, "1080p"),
            ("1440p".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(3, "1080p"),
            ("1080p".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(4, "1080p"),
            ("720p".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(5, "1080p"),
            ("480p".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(crate::media_types::VIDEO_QUALITY_VALUES.len(), "720p"),
            ("720p".to_string(), true)
        );
        assert_eq!(
            playlist_format_choice(usize::MAX, "720p"),
            ("720p".to_string(), false)
        );
        assert_eq!(
            playlist_format_choice(usize::MAX, "unknown"),
            ("1080p".to_string(), false)
        );
    }

    fn gallery_item(extension: &str) -> crate::gallery_probe::GalleryItem {
        crate::gallery_probe::GalleryItem {
            filename: format!("item.{extension}"),
            extension: extension.to_string(),
            category: String::new(),
            extra: serde_json::Map::new(),
        }
    }

    fn find_playlist_format_picker(widget: &gtk4::Widget) -> Option<gtk4::DropDown> {
        if let Ok(dropdown) = widget.clone().downcast::<gtk4::DropDown>()
            && dropdown.has_css_class(PLAYLIST_FORMAT_PICKER_CLASS)
        {
            return Some(dropdown);
        }

        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(dropdown) = find_playlist_format_picker(&current) {
                return Some(dropdown);
            }
            child = current.next_sibling();
        }
        None
    }

    fn find_support_tools_install_button(widget: &gtk4::Widget) -> Option<gtk4::Button> {
        if let Ok(button) = widget.clone().downcast::<gtk4::Button>()
            && button.has_css_class(SUPPORT_TOOLS_INSTALL_BUTTON_CLASS)
        {
            return Some(button);
        }

        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(button) = find_support_tools_install_button(&current) {
                return Some(button);
            }
            child = current.next_sibling();
        }
        None
    }

    #[test]
    #[ignore = "needs a display; run under Xvfb (see ci.yml)"]
    fn add_card_close_resets_destination_to_current_download_dir() {
        gtk4::init().expect("gtk::init (run under Xvfb)");
        // SAFETY: test setup runs serially before constructing GSettings.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }

        fn label_texts(widget: &gtk4::Widget) -> Vec<String> {
            let mut out = Vec::new();
            if let Ok(label) = widget.clone().downcast::<gtk4::Label>() {
                out.push(label.text().to_string());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                out.extend(label_texts(&current));
                child = current.next_sibling();
            }
            out
        }

        let settings = crate::settings::AppSettings::new();
        let writer = gio::Settings::new(crate::APP_ID);
        writer
            .set_string(
                crate::settings::key::DOWNLOAD_DIR,
                "/tmp/grab-first-default",
            )
            .expect("set download-dir");
        let store = gio::ListStore::new::<DownloadItem>();
        let manager = DownloadManager::new(store, settings);
        let add_card = build_add_card(Rc::clone(&manager));

        // The user changes the download folder in Preferences while the
        // card exists; closing the card must reset to the *current*
        // effective directory, not the one captured at build time.
        writer
            .set_string(
                crate::settings::key::DOWNLOAD_DIR,
                "/tmp/grab-second-default",
            )
            .expect("set download-dir");
        assert_eq!(manager.effective_download_dir(), "/tmp/grab-second-default");
        add_card.toggle();
        add_card.toggle();

        let texts = label_texts(add_card.widget());
        assert!(
            texts.iter().any(|t| t == "/tmp/grab-second-default"),
            "destination label must reset to the current download dir, got {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "/tmp/grab-first-default"),
            "destination label must not retain the build-time dir, got {texts:?}"
        );
    }

    #[test]
    #[ignore = "needs a display; run under Xvfb (see ci.yml)"]
    fn add_card_install_button_is_retained_for_progress() {
        gtk4::init().expect("gtk::init (run under Xvfb)");
        // SAFETY: test setup runs serially before constructing GSettings.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }

        let store = gio::ListStore::new::<DownloadItem>();
        let manager = DownloadManager::new(store, crate::settings::AppSettings::new());
        let add_card = build_add_card(manager);
        let button = find_support_tools_install_button(add_card.widget())
            .expect("the Add card must contain its support-tools install button");
        let original_label = button
            .label()
            .expect("the support-tools button must have a label")
            .to_string();

        let finished = Rc::new(Cell::new(false));
        let finished_callback = Rc::clone(&finished);
        crate::install_progress::run(
            &button,
            crate::install_progress::ToolOperation::Install,
            |_| {},
            |_, _| panic!("an empty selection must not start an installer"),
            move |completed| {
                assert!(completed.is_empty());
                finished_callback.set(true);
            },
            Some(Vec::new()),
        );

        assert_eq!(
            button.label().as_deref(),
            Some(gettext("Installing…").as_str())
        );
        assert!(button.has_css_class("grab-install-progress"));
        assert!(!button.is_sensitive());

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !finished.get() && std::time::Instant::now() < deadline {
            context.iteration(false);
            if !finished.get() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert!(
            finished.get(),
            "support-tools progress callback did not finish before the test deadline"
        );

        assert_eq!(button.label().as_deref(), Some(original_label.as_str()));
        assert!(button.is_sensitive());
        drop(add_card);
    }

    #[test]
    fn gallery_count_label_reports_the_mixed_type_breakdown() {
        let items = vec![
            gallery_item("jpg"),
            gallery_item("png"),
            gallery_item("mp4"),
        ];
        assert_eq!(gallery_count_label(&items), "3 files · 2 images · 1 video");
    }

    #[test]
    fn gallery_count_label_stays_total_only_for_one_type() {
        let items = vec![gallery_item("jpg"), gallery_item("png")];
        assert_eq!(gallery_count_label(&items), "2 files");
    }

    #[test]
    fn gallery_count_label_marks_the_capped_preview_as_a_lower_bound() {
        let items = vec![
            gallery_item("jpg"),
            gallery_item("png"),
            gallery_item("mp4"),
            gallery_item("webm"),
            gallery_item("xyz"),
        ];
        assert_eq!(gallery_count_label(&items), "At least 5 files");
    }

    #[test]
    fn gallery_count_label_counts_unknown_extensions_in_the_total() {
        let items = vec![
            gallery_item("jpg"),
            gallery_item("mp4"),
            gallery_item("xyz"),
        ];
        assert_eq!(gallery_count_label(&items), "3 files · 1 image · 1 video");
    }

    // This runs with the existing picker_grid Xvfb job. It exercises the
    // playlist and torrent picker pages and proves they wait for user input.
    #[test]
    #[ignore = "needs a display; run under Xvfb (see ci.yml)"]
    fn playlist_and_torrent_picker_wait_for_confirmation() {
        gtk4::init().expect("gtk::init (run under Xvfb)");
        // SAFETY: test setup runs serially before constructing GSettings.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }

        let store = gio::ListStore::new::<DownloadItem>();
        let manager = DownloadManager::new(store.clone(), crate::settings::AppSettings::new());
        let nav = adw::NavigationView::new();
        let form = adw::NavigationPage::builder()
            .tag("form")
            .title("New Download")
            .child(&gtk4::Box::new(gtk4::Orientation::Vertical, 0))
            .build();
        nav.push(&form);
        let destination = Rc::new(RefCell::new(std::env::temp_dir().display().to_string()));
        let close_card: Rc<dyn Fn()> = Rc::new(|| {});

        push_playlist_items_page(
            &nav,
            Rc::clone(&manager),
            Rc::clone(&destination),
            PlaylistPickerOwner {
                close_card: Rc::clone(&close_card),
                public_host_leases: {
                    let scope = Rc::new(RefCell::new(PublicHostLeaseScope::default()));
                    scope.borrow_mut().activate();
                    scope
                },
                generation: 1,
                referer: None,
                quality: crate::media_types::default_video_quality(),
                audio_only: false,
                login: None,
                login_remember: false,
            },
            crate::media_types::PlaylistInfo {
                title: "Playlist".into(),
                page_url: "https://example.com/playlist".into(),
                kind: crate::media_types::PlaylistKind::Playlist,
                total: 1,
                items: vec![crate::media_types::PlaylistItem {
                    id: "one".into(),
                    title: "First item".into(),
                    page_url: "https://example.com/one".into(),
                    playlist_index: 1,
                }]
                .into_boxed_slice(),
            },
            None,
            false,
        );
        assert_eq!(nav.visible_page_tag().as_deref(), Some("playlist"));
        assert_eq!(store.n_items(), 0, "playlist must wait for Add");

        let nav_widget: gtk4::Widget = nav.clone().upcast();
        let format_picker = find_playlist_format_picker(&nav_widget)
            .expect("playlist picker must expose its collection format selector");
        let header = format_picker
            .parent()
            .expect("dropdown must be in the picker header");
        assert!(
            header.has_css_class("grab-picker-header"),
            "the format dropdown must share the playlist title row"
        );
        let item_count = format_picker
            .prev_sibling()
            .expect("the item count must appear immediately before the format dropdown");
        assert!(
            item_count.is::<gtk4::Label>() && item_count.is_visible(),
            "the visible item count must precede the format dropdown"
        );
        assert!(
            header
                .last_child()
                .is_some_and(|last| last.has_css_class(PLAYLIST_FORMAT_PICKER_CLASS)),
            "the format dropdown must be the last control in the header"
        );
        let model = format_picker
            .model()
            .expect("dropdown model")
            .downcast::<gtk4::StringList>()
            .expect("dropdown uses the GTK string-list model");
        assert_eq!(
            model.string(0).as_deref(),
            Some("Best"),
            "the playlist menu preserves the unrestricted Best preset"
        );
        assert_eq!(
            usize::try_from(model.n_items()).unwrap_or(0),
            crate::media_types::VIDEO_QUALITY_VALUES.len() + 1,
            "all six quality choices plus Audio only"
        );
        assert_eq!(
            playlist_format_choice(usize::MAX, "720p"),
            ("720p".to_string(), false),
            "an unselected dropdown must retain the current preference"
        );
        let audio_only_index = crate::media_types::VIDEO_QUALITY_VALUES.len();
        format_picker.set_selected(u32::try_from(audio_only_index).unwrap_or(0));
        assert_eq!(
            selected_playlist_format_row(&format_picker, "720p"),
            ("720p".to_string(), true),
            "the selected audio-only row must flow into the import format choice"
        );

        let torrent_nav = adw::NavigationView::new();
        let torrent_form = adw::NavigationPage::builder()
            .tag("form")
            .title("New Download")
            .child(&gtk4::Box::new(gtk4::Orientation::Vertical, 0))
            .build();
        torrent_nav.push(&torrent_form);
        push_torrent_picker_page(
            PickerContext {
                nav: &torrent_nav,
                manager: Rc::clone(&manager),
                dest_dir: Rc::clone(&destination),
                close_card: Rc::clone(&close_card),
            },
            Rc::new(Cell::new(None)),
            TorrentPickerSelection {
                file_name: "archive.torrent".into(),
                source: TorrentPickerSource::File { bytes: vec![0] },
                entries: vec![
                    crate::torrent::TorrentFileEntry {
                        raw_path: "folder/file.txt".into(),
                        display_path: "folder/file.txt".into(),
                    },
                    crate::torrent::TorrentFileEntry {
                        raw_path: "folder/second.txt".into(),
                        display_path: "folder/second.txt".into(),
                    },
                ],
            },
        );
        assert_eq!(torrent_nav.visible_page_tag().as_deref(), Some("torrent"));
        assert_eq!(store.n_items(), 0, "torrent must wait for Add");

        let single_magnet_nav = adw::NavigationView::new();
        let single_magnet_form = adw::NavigationPage::builder()
            .tag("form")
            .title("New Download")
            .child(&gtk4::Box::new(gtk4::Orientation::Vertical, 0))
            .build();
        single_magnet_nav.push(&single_magnet_form);
        push_torrent_picker_page(
            PickerContext {
                nav: &single_magnet_nav,
                manager: Rc::clone(&manager),
                dest_dir: Rc::clone(&destination),
                close_card: Rc::clone(&close_card),
            },
            Rc::new(Cell::new(None)),
            TorrentPickerSelection {
                file_name: "Single-file magnet".into(),
                source: TorrentPickerSource::Magnet {
                    url: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
                },
                entries: vec![crate::torrent::TorrentFileEntry {
                    raw_path: "movie.mkv".into(),
                    display_path: "movie.mkv".into(),
                }],
            },
        );
        assert_eq!(
            single_magnet_nav.visible_page_tag().as_deref(),
            Some("torrent"),
            "explicit selection must show the picker even for a single-file magnet",
        );
        assert_eq!(store.n_items(), 0, "single-file picker must wait for Add");

        let magnet_nav = adw::NavigationView::new();
        let magnet_form = adw::NavigationPage::builder()
            .tag("form")
            .title("New Download")
            .child(&gtk4::Box::new(gtk4::Orientation::Vertical, 0))
            .build();
        magnet_nav.push(&magnet_form);
        push_torrent_picker_page(
            PickerContext {
                nav: &magnet_nav,
                manager: Rc::clone(&manager),
                dest_dir: Rc::clone(&destination),
                close_card: Rc::clone(&close_card),
            },
            Rc::new(Cell::new(None)),
            TorrentPickerSelection {
                file_name: "Magnet archive".into(),
                source: TorrentPickerSource::Magnet {
                    url: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
                },
                entries: vec![
                    crate::torrent::TorrentFileEntry {
                        raw_path: "folder/file.txt".into(),
                        display_path: "folder/file.txt".into(),
                    },
                    crate::torrent::TorrentFileEntry {
                        raw_path: "folder/second.txt".into(),
                        display_path: "folder/second.txt".into(),
                    },
                ],
            },
        );
        assert_eq!(magnet_nav.visible_page_tag().as_deref(), Some("torrent"));
        assert_eq!(store.n_items(), 0, "magnet must wait for Add");

        // The real Open With / remote-torrent entry point starts from a
        // collapsed card, so exercise its reveal + picker push together.
        let add_card = build_add_card(Rc::clone(&manager));
        assert!(!add_card.is_open());
        add_card.open_torrent_picker(
            "opened.torrent".into(),
            vec![0],
            vec![
                crate::torrent::TorrentFileEntry {
                    raw_path: "one.txt".into(),
                    display_path: "one.txt".into(),
                },
                crate::torrent::TorrentFileEntry {
                    raw_path: "two.txt".into(),
                    display_path: "two.txt".into(),
                },
            ],
        );
        assert!(add_card.is_open());
        assert_eq!(
            add_card.navigation().visible_page_tag().as_deref(),
            Some("torrent"),
            "opening a multi-file torrent must present the inline selection page",
        );
    }

    #[test]
    fn only_debounced_auto_submit_requests_manifest_auto_enqueue() {
        assert!(SubmitSource::Auto.automatically_enqueues_manifest());
        assert!(!SubmitSource::Button.automatically_enqueues_manifest());
        assert!(!SubmitSource::Enter.automatically_enqueues_manifest());
    }

    #[test]
    fn explicit_single_file_magnet_selection_opens_picker() {
        assert_eq!(
            magnet_resolution_action(SubmitSource::SelectFiles, 1),
            MagnetResolutionAction::OpenPicker
        );
    }

    #[test]
    fn single_file_magnet_add_and_enter_queue_without_picker() {
        assert_eq!(
            magnet_resolution_action(SubmitSource::Button, 1),
            MagnetResolutionAction::QueueAll
        );
        assert_eq!(
            magnet_resolution_action(SubmitSource::Enter, 1),
            MagnetResolutionAction::QueueAll
        );
        assert_eq!(
            magnet_resolution_action(SubmitSource::Auto, 1),
            MagnetResolutionAction::QueueAll
        );
    }

    #[test]
    fn multi_file_magnets_keep_picker_and_queue_all_paths() {
        assert_eq!(
            magnet_resolution_action(SubmitSource::SelectFiles, 3),
            MagnetResolutionAction::OpenPicker
        );
        assert_eq!(
            magnet_resolution_action(SubmitSource::Enter, 3),
            MagnetResolutionAction::OpenPicker
        );
        assert_eq!(
            magnet_resolution_action(SubmitSource::Auto, 3),
            MagnetResolutionAction::OpenPicker
        );
        assert_eq!(
            magnet_resolution_action(SubmitSource::Button, 3),
            MagnetResolutionAction::QueueAll
        );
    }

    #[test]
    fn youtube_and_direct_media_skip_the_gallery_probe() {
        assert!(!needs_gallery_probe(
            "https://www.youtube.com/watch?v=abc123"
        ));
        assert!(!needs_gallery_probe(
            "https://music.youtube.com/watch?v=abc123"
        ));
        assert!(!needs_gallery_probe(
            "https://www.youtube-nocookie.com/embed/abc123"
        ));
        assert!(!needs_gallery_probe("https://youtu.be/abc123"));
        assert!(!needs_gallery_probe(
            "https://cdn.example.org/video.mp4?download=1"
        ));
        assert!(needs_gallery_probe("https://www.instagram.com/p/example/"));
        // Lookalike hosts must not inherit YouTube's skip rule.
        assert!(needs_gallery_probe(
            "https://youtube.com.example.org/watch?v=abc123"
        ));
    }

    #[test]
    fn supported_manifest_urls_are_handled_by_native_intake() {
        assert!(crate::manifest_intake::supports(
            "https://cdn.example.test/master.m3u8?token=abc"
        ));
        assert!(crate::manifest_intake::supports(
            "https://cdn.example.test/manifest.mpd"
        ));
    }

    #[test]
    fn auto_add_lease_host_covers_public_names_only() {
        assert_eq!(
            auto_add_lease_host("https://rebinding.example.com/watch"),
            Some("rebinding.example.com".to_string()),
            "a public name must be lease-registered before an auto probe"
        );
        assert_eq!(auto_add_lease_host("magnet:?xt=urn:btih:abc"), None);
        assert_eq!(auto_add_lease_host("https://localhost/watch"), None);
        assert_eq!(auto_add_lease_host("https://127.0.0.1/watch"), None);
        assert_eq!(auto_add_lease_host("not a url"), None);
    }

    #[test]
    fn manifest_probe_obeys_explicit_and_auto_add_kick_policy() {
        let url = "https://cdn.example.test/master.m3u8?token=abc";
        assert!(!should_probe_url(url, false));
        assert!(should_probe_url(url, true));
        assert!(should_probe_url("https://www.youtube.com/watch?v=x", false));

        assert!(!should_auto_add_lookup(false, url));
        assert!(should_auto_add_lookup(true, url));
        assert!(!should_auto_add_lookup(true, "https://localhost/"));
        // Clipboard auto-add must not probe non-public hosts: those stay
        // on the explicit-submit path.
        for private in [
            "http://127.0.0.1:8080/clip.mp4",
            "http://192.168.1.20/file.zip",
            "http://169.254.169.254/latest/meta-data",
            "https://foo.localhost/x",
            "http://[::1]/x",
        ] {
            assert!(
                !should_auto_add_lookup(true, private),
                "no auto-add lookup for private destination: {private}"
            );
        }
        assert!(should_auto_add_lookup(
            true,
            "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3"
        ));
        assert_eq!(
            AUTO_ADD_LOOKUP_DEBOUNCE,
            std::time::Duration::from_millis(800)
        );
    }

    #[test]
    fn repeated_text_is_ignored() {
        // The UI coalesces GTK's clear+insert pair before this guard runs;
        // this pins the guard itself: an identical re-set is not an edit, so
        // a resolved collection and the armed auto-add survive it.
        let mut last = String::new();
        assert!(text_is_new(&mut last, "https://example.com/gallery"));
        assert!(!text_is_new(&mut last, "https://example.com/gallery"));
        assert!(text_is_new(&mut last, "https://example.com/video"));
        // Clearing is a real edit: close resets the form.
        assert!(text_is_new(&mut last, ""));
        assert!(!text_is_new(&mut last, ""));
    }

    #[test]
    fn identical_reset_keeps_the_live_lookup() {
        let last = "https://example.com/video";
        assert!(!edit_invalidates_lookup(last, last, true));
        // GTK's transient clear half of a replace is not a settled edit.
        assert!(!edit_invalidates_lookup(last, "", true));
    }

    #[test]
    fn same_origin_url_edits_keep_origin_scoped_credentials() {
        let last = "https://example.com/a?token=old";
        assert!(
            !settled_edit_wipes_credentials(last, "https://example.com/b?token=new"),
            "path and query changes do not change the credential origin"
        );
        assert!(
            !settled_edit_wipes_credentials(last, "https://example.com:443/another-path"),
            "an explicit default port is the same effective origin"
        );
        assert!(settled_edit_wipes_credentials(last, "http://example.com/a"));
        assert!(settled_edit_wipes_credentials(
            last,
            "https://example.com:8443/a"
        ));
        assert!(settled_edit_wipes_credentials(
            last,
            "https://other.example.com/a"
        ));
        assert!(settled_edit_wipes_credentials(last, ""));
    }

    #[test]
    fn settled_url_edit_without_lookup_preserves_same_origin_credentials() {
        let last = "https://example.com/a";
        assert!(!settled_edit_wipes_credentials(
            last,
            "https://example.com/b"
        ));
        assert!(settled_edit_wipes_credentials(
            last,
            "https://other.example.com/b"
        ));
        assert!(!settled_edit_wipes_credentials(last, last));
        assert!(settled_edit_wipes_credentials(last, ""));
    }

    #[test]
    fn a_different_text_invalidates_the_live_lookup() {
        let last = "https://example.com/a";
        assert!(edit_invalidates_lookup(last, "https://example.com/b", true));
        assert!(!edit_invalidates_lookup(
            last,
            "https://example.com/b",
            false
        ));
    }

    #[test]
    fn entry_icon_lookup_wins_over_everything() {
        // While a lookup is in flight the tick morphs into a spinner in
        // place, regardless of text, Add visibility, collection state, or
        // error state.
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: true,
                add_shown: false,
                blocked: false,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::Spinner
        );
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: true,
                add_shown: true,
                blocked: false,
                action: UrlEntryAction::QueueAll,
            }),
            EntryIcon::Spinner
        );
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: false,
                looking_up: true,
                add_shown: false,
                blocked: true,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::Spinner
        );
    }

    #[test]
    fn entry_icon_tick_only_when_idle_with_text_and_no_add() {
        // The tick submits: idle, non-empty, and no Add button yet.
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: false,
                add_shown: false,
                blocked: false,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::Tick
        );
        // Empty entry: nothing to submit.
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: false,
                looking_up: false,
                add_shown: false,
                blocked: false,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::None
        );
    }

    #[test]
    fn entry_icon_cleared_once_add_appears() {
        // Once Add appears beside the entry, the entry carries no icon —
        // the button owns the action.
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: false,
                add_shown: true,
                blocked: false,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::None
        );
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: false,
                looking_up: false,
                add_shown: true,
                blocked: false,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::None
        );
    }

    #[test]
    fn entry_icon_cleared_on_error_or_tools_state() {
        // On lookup failure the error row's Retry (or the tools row's
        // Install) owns recovery: no entry icon, even for a collection.
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: false,
                add_shown: false,
                blocked: true,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::None
        );
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: false,
                add_shown: true,
                blocked: true,
                action: UrlEntryAction::Submit,
            }),
            EntryIcon::None
        );
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: false,
                add_shown: true,
                blocked: true,
                action: UrlEntryAction::QueueAll,
            }),
            EntryIcon::None
        );
    }

    #[test]
    fn entry_icon_arrow_queues_all_for_collections() {
        // A resolved collection replaces the circular button with the
        // entry's arrow; Select files keeps the actions row revealed.
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: false,
                add_shown: true,
                blocked: false,
                action: UrlEntryAction::QueueAll,
            }),
            EntryIcon::QueueAll
        );
        // The arrow wins over the idle tick.
        assert_eq!(
            entry_icon_for(EntryIconState {
                has_text: true,
                looking_up: false,
                add_shown: false,
                blocked: false,
                action: UrlEntryAction::QueueAll,
            }),
            EntryIcon::QueueAll
        );
    }

    fn single(title: &str, page_url: &str) -> crate::video::ProbeResult {
        crate::video::ProbeResult::Single(crate::video::VideoInfo {
            title: title.into(),
            page_url: page_url.into(),
            formats: Box::new([]),
            is_live: false,
            fetchable: true,
        })
    }

    fn dummy_probe() -> crate::video::ProbeResult {
        single("Test title", "https://youtu.be/x")
    }

    #[test]
    fn card_lease_snapshot_survives_scope_close_until_background_work_finishes() {
        let _policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
        let mut scope = PublicHostLeaseScope::default();
        scope.activate();

        let lease = crate::download_net::acquire_public_resolution("card-count.example")
            .expect("public card host lease");
        scope
            .hosts
            .as_mut()
            .expect("active card scope")
            .insert(lease.host().to_string(), lease);
        let background = scope.lease_guard();

        scope.close();
        assert!(crate::download_net::is_untrusted_handoff_host(
            "card-count.example"
        ));
        drop(background);
        assert!(!crate::download_net::is_untrusted_handoff_host(
            "card-count.example"
        ));
    }

    #[test]
    fn torrent_picker_guard_suppresses_overlapping_flows_and_releases_on_drop() {
        let in_flight = Rc::new(Cell::new(false));
        let guard = TorrentPickerGuard::acquire(&in_flight).expect("first flow acquires");
        assert!(in_flight.get(), "the flow holds the single-flight slot");
        assert!(
            TorrentPickerGuard::acquire(&in_flight).is_none(),
            "overlapping flow is rejected"
        );

        drop(guard);
        assert!(!in_flight.get(), "dropping the flow releases the slot");
        let next = TorrentPickerGuard::acquire(&in_flight).expect("next flow can start");
        drop(next);
    }

    #[tokio::test]
    async fn abort_task_on_drop_aborts_nested_tokio_task() {
        let child = tokio::spawn(std::future::pending::<()>());
        let guard = AbortTaskOnDrop(child.abort_handle());
        drop(guard);
        let error = child.await.expect_err("guard must abort the child task");
        assert!(error.is_cancelled());
    }

    #[test]
    fn inflight_guard_clears_only_for_current_generation() {
        let probe = Rc::new(RefCell::new(ProbeState::default()));

        // The owning generation clears the marker on drop.
        let my = probe
            .borrow_mut()
            .kick("https://youtu.be/x".to_string(), false)
            .expect("first kick runs");
        drop(InflightGuard {
            probe: probe.clone(),
            my,
        });
        assert!(probe.borrow().inflight.is_none());

        // A stale generation leaves a newer kick's marker alone.
        let my2 = probe
            .borrow_mut()
            .kick("https://youtu.be/y".to_string(), true)
            .expect("second kick runs");
        drop(InflightGuard {
            probe: probe.clone(),
            my: my2 - 1,
        });
        assert_eq!(
            probe.borrow().inflight.clone(),
            Some(("https://youtu.be/y".to_string(), my2, true))
        );
    }

    #[test]
    fn kick_suppresses_twin_for_current_generation() {
        let mut st = ProbeState::default();
        let my = st
            .kick("https://youtu.be/a".to_string(), false)
            .expect("first kick runs");
        assert_eq!(my, 1);
        // Any in-flight probe suppresses a new kick: same URL, different
        // URL, or different probe mode — all must wait for the lookup.
        assert!(st.kick("https://youtu.be/a".to_string(), false).is_none());
        assert!(st.kick("https://youtu.be/b".to_string(), false).is_none());
        assert!(st.kick("https://youtu.be/a".to_string(), true).is_none());
    }

    #[test]
    fn overlapping_lookups_keep_their_own_probe_result() {
        let url = "https://example.test/media";
        let mut probe = ProbeState::default();

        // Lookup A (the yt-dlp live-recording probe) completes.
        let a = probe.kick(url.to_string(), false).expect("A runs");
        probe.set_info(a, url.to_string(), single("Live recording", url));
        probe.finish(a);
        assert_eq!(
            probe.fresh_info(url).map(|p| p.title().to_string()),
            Some("Live recording".to_string())
        );

        // Lookup B (the HLS VOD probe) starts for the same URL while A's
        // preview is still in the row.
        let b = probe.kick(url.to_string(), true).expect("B runs");
        assert!(
            probe.fresh_info(url).is_none(),
            "a newer request supersedes A's result even for the same URL"
        );

        // B completes with a different title: Add sees B's result only.
        probe.set_info(b, url.to_string(), single("VOD title", url));
        assert_eq!(
            probe.fresh_info(url).map(|p| p.title().to_string()),
            Some("VOD title".to_string())
        );
    }

    /// The queued row's identity for one Add press: title from the row (or
    /// the request's own default), URL from the request, source only when
    /// the handoff was received for that URL.
    #[derive(Debug, PartialEq)]
    struct QueuedIdentity {
        title: String,
        url: String,
        source: Option<String>,
    }

    fn queued_identity(
        auto: Option<&AutoName>,
        current_name: &str,
        generation: u64,
        url: &str,
        source: Option<&(String, String)>,
        fallback_title: &str,
    ) -> QueuedIdentity {
        QueuedIdentity {
            title: submitted_name(auto, current_name, generation, url)
                .unwrap_or(fallback_title)
                .to_string(),
            url: url.to_string(),
            source: value_for_url(source, url).cloned(),
        }
    }

    #[test]
    fn add_on_one_of_two_overlapping_lookups_keeps_its_own_identity() {
        let live_url = "https://example.test/live";
        let vod_url = "https://example.test/vod.m3u8";
        // Lookup A (yt-dlp live recording) completed first: it seeded the
        // name row and left a browser source bound to its own URL.
        let live_name = "Live recording.mp4";
        let auto = AutoName {
            generation: 1,
            url: live_url.to_string(),
            text: live_name.to_string(),
        };
        let live_source = (live_url.to_string(), "https://live.example/page".to_string());
        // Lookup B (HLS VOD) has no browser source of its own.
        let vod_default = crate::download::DownloadManager::manifest_filename_for_container(
            None,
            vod_url,
            crate::media_types::ManifestContainer::Mkv,
        );

        // The user presses Add on B while A's title still fills the row.
        let queued = queued_identity(
            Some(&auto),
            live_name,
            2,
            vod_url,
            Some(&live_source),
            &vod_default,
        );

        assert_eq!(queued.title, vod_default, "B keeps its own title, not A's");
        assert_eq!(queued.url, vod_url);
        assert_eq!(queued.source, None, "A's source is bound to A's URL");
        assert_ne!(queued.title, live_name);

        // A handoff received for B is the source B submits.
        let vod_source = (vod_url.to_string(), "https://vod.example/page".to_string());
        let queued = queued_identity(
            Some(&auto),
            live_name,
            2,
            vod_url,
            Some(&vod_source),
            &vod_default,
        );
        assert_eq!(queued.source.as_deref(), Some("https://vod.example/page"));

        // The request that seeded the name keeps it untouched...
        let queued = queued_identity(
            Some(&auto),
            live_name,
            1,
            live_url,
            Some(&live_source),
            live_name,
        );
        assert_eq!(queued.title, live_name);
        assert_eq!(queued.source.as_deref(), Some("https://live.example/page"));

        // ...and a name the user typed always wins.
        let queued = queued_identity(Some(&auto), "My copy", 2, vod_url, None, &vod_default);
        assert_eq!(queued.title, "My copy");
    }

    #[test]
    fn reset_clears_probe_state_and_bumps_generation() {
        let mut st = ProbeState::default();
        st.kick("https://youtu.be/a".to_string(), false);
        st.last_ok = "https://youtu.be/a".to_string();
        st.info = Some(dummy_probe());
        let prev_gen = st.generation;

        st.reset();

        assert_eq!(st.generation, prev_gen.wrapping_add(1));
        assert!(
            st.inflight.is_none(),
            "reset must clear the in-flight marker"
        );
        assert!(st.last_ok.is_empty());
        assert!(st.info.is_none());
    }

    #[test]
    fn reset_is_idempotent() {
        let mut st = ProbeState::default();
        st.kick("https://youtu.be/a".to_string(), false);
        st.reset();
        let prev_gen = st.generation;

        // A second reset on the already-clean state keeps it clean.
        st.reset();

        assert_eq!(st.generation, prev_gen.wrapping_add(1));
        assert!(st.inflight.is_none());
        assert!(st.last_ok.is_empty());
        assert!(st.info.is_none());
    }

    #[test]
    fn closed_card_does_not_drain_the_queued_handoff() {
        let pending: RefCell<VecDeque<PendingUrl>> = RefCell::new(VecDeque::new());
        pending.borrow_mut().push_back((
            "https://example.test/watch".to_string(),
            None,
            Vec::new(),
            None,
        ));
        // close_card resets the probe, so "not busy" alone must not start the
        // queued URL: no card is open to show (or cancel) the lookup.
        assert!(take_next_pending(&pending, false, false).is_none());
        assert_eq!(pending.borrow().len(), 1, "a closed card keeps the queue");
        // Busy defers too, and also keeps the queue.
        assert!(take_next_pending(&pending, true, true).is_none());
        assert_eq!(pending.borrow().len(), 1);
        // An open, idle card drains FIFO.
        let next = take_next_pending(&pending, false, true).expect("open idle card drains");
        assert_eq!(next.0, "https://example.test/watch");
        assert!(pending.borrow().is_empty());
    }

    #[test]
    fn drained_handoff_is_requeued_when_the_entry_moved_on() {
        let pending: RefCell<VecDeque<PendingUrl>> = RefCell::new(VecDeque::new());
        let handoff = || ("https://example.test/a".to_string(), None, Vec::new(), None);

        // The entry still holds the popped URL: activate it, queue untouched.
        assert!(activate_drained_handoff(
            &pending,
            "https://example.test/a",
            handoff()
        ));
        assert!(pending.borrow().is_empty());

        // Card closed (close_card clears the entry) before the activate idle:
        // a bare activate would be a no-op and the popped URL lost, so it goes
        // back to the front of the queue.
        assert!(!activate_drained_handoff(&pending, "", handoff()));
        let first = pending.borrow().front().map(|p| p.0.clone());
        assert_eq!(first.as_deref(), Some("https://example.test/a"));
        // Reopened with a newer handoff: re-queue ahead of what already waits,
        // and never activate the newer URL as if it were the popped one.
        pending.borrow_mut().clear();
        pending.borrow_mut().push_back((
            "https://example.test/c".to_string(),
            None,
            Vec::new(),
            None,
        ));
        assert!(!activate_drained_handoff(
            &pending,
            "https://example.test/b",
            handoff()
        ));
        let queued: Vec<String> = pending.borrow().iter().map(|p| p.0.clone()).collect();
        assert_eq!(
            queued,
            vec!["https://example.test/a", "https://example.test/c"]
        );
    }

    #[test]
    fn handoff_url_with_surrounding_whitespace_is_normalized_once_when_queued() {
        // The enqueue path stores the normalized form, and the drain writes
        // that exact string into the entry: a whitespace-padded handoff must
        // activate on the first idle instead of mismatch-requeueing forever.
        let queued = queued_handoff_url("  https://example.test/a  ").expect("valid URL");
        assert_eq!(queued, "https://example.test/a");

        let pending: RefCell<VecDeque<PendingUrl>> = RefCell::new(VecDeque::new());
        let handoff: PendingUrl = (queued.clone(), None, Vec::new(), None);
        pending.borrow_mut().push_back(handoff);
        let popped = take_next_pending(&pending, false, true).expect("open idle card drains");

        // start() sets the entry text from the queued URL verbatim.
        assert!(activate_drained_handoff(&pending, &queued, popped));
        assert!(pending.borrow().is_empty(), "activated once, not requeued");
    }

    #[test]
    fn plain_handoff_url_still_activates() {
        let queued = queued_handoff_url("https://example.test/a").expect("valid URL");
        let pending: RefCell<VecDeque<PendingUrl>> = RefCell::new(VecDeque::new());
        let handoff: PendingUrl = (queued.clone(), None, Vec::new(), None);
        pending.borrow_mut().push_back(handoff);
        let popped = take_next_pending(&pending, false, true).expect("open idle card drains");

        assert!(activate_drained_handoff(&pending, &queued, popped));
        assert!(pending.borrow().is_empty());
    }

    #[test]
    fn twin_kick_for_current_generation_is_suppressed() {
        let marker = Some(("https://youtu.be/a".to_string(), 2, false));
        assert!(inflight_suppresses(&marker, "https://youtu.be/a", 2, false));
        // A different URL is also suppressed while a probe is in flight.
        assert!(inflight_suppresses(&marker, "https://youtu.be/b", 2, false));
        // No marker, no suppression.
        assert!(!inflight_suppresses(&None, "https://youtu.be/a", 2, false));
    }

    #[test]
    fn explicit_unlisted_kick_is_not_suppressed_by_plain_kick() {
        // An explicit unlisted kick is also suppressed while a plain probe
        // is in flight for the current generation: any second probe would
        // race the shared state.
        let marker = Some(("https://youtu.be/a".to_string(), 2, false));
        assert!(inflight_suppresses(&marker, "https://youtu.be/a", 2, true));
        // Identical kicks still suppress: no double yt-dlp.
        let marker = Some(("https://youtu.be/a".to_string(), 2, true));
        assert!(inflight_suppresses(&marker, "https://youtu.be/a", 2, true));
    }

    #[test]
    fn stale_inflight_marker_does_not_suppress_rekick() {
        // A -> B -> A: the first A kick's marker goes stale when typing bumps
        // the generation, its result is discarded, and its guard leaves the
        // marker (a newer generation is current). The re-kick for A must
        // still spawn — suppressing on the URL alone would wedge the card
        // with no preview and every retry suppressed.
        let mut generation = 0u64;
        generation += 1; // edited to A
        generation += 1; // kicked A
        let marker = Some(("https://youtu.be/a".to_string(), generation, false));
        generation += 1; // edited to B (no kick on edit)
        generation += 1; // edited back to A
        assert!(!inflight_suppresses(
            &marker,
            "https://youtu.be/a",
            generation,
            false
        ));
    }

    #[test]
    fn enqueue_and_close_releases_dest_borrow_before_close() {
        // Regression: every Add path used to run
        // `match enqueue(..., Some(&dest.borrow())) { Ok(_) => close_card(), ... }`.
        // The borrow temporary in a match scrutinee lives into the arms, so
        // close_card()'s mutable re-borrow (it resets the destination) panicked
        // with "RefCell already borrowed" and aborted the app on every
        // successful video, plain, and torrent Add.
        //
        // SAFETY: single-threaded setup phase (cargo runs with --test-threads=1).
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }
        let manager = Rc::new(DownloadManager::new(
            gio::ListStore::new::<DownloadItem>(),
            crate::settings::AppSettings::new(),
        ));
        let dest = Rc::new(RefCell::new("/dl".to_string()));
        let closed = Rc::new(std::cell::Cell::new(false));
        let closed2 = Rc::clone(&closed);
        let dest2 = Rc::clone(&dest);
        let close: Rc<dyn Fn()> = Rc::new(move || {
            dest2.replace("/default".to_string());
            closed2.set(true);
        });
        let seen = Rc::new(RefCell::new(String::new()));
        let seen2 = Rc::clone(&seen);
        enqueue_and_close(
            &manager,
            &dest,
            &close,
            None,
            |d| {
                seen2.replace(d.unwrap_or("?").to_string());
                Ok::<DownloadItem, String>(DownloadItem::new(
                    1,
                    "https://example.com/f",
                    "f",
                    "/dl",
                ))
            },
            |_| panic!("enqueue reported success"),
        );
        assert!(closed.get(), "card closes after a successful enqueue");
        assert_eq!(seen.borrow().as_str(), "/dl");
        assert_eq!(
            dest.borrow().as_str(),
            "/default",
            "close ran with the destination borrow released"
        );
    }

    /// The header `+` toggle mirrors the card through this protocol: every
    /// flip notifies exactly once, whatever path caused it (toggle click,
    /// Escape, successful enqueue).
    #[test]
    fn open_state_notifies_only_on_flip() {
        let st = OpenState::default();
        let seen = Rc::new(RefCell::new(Vec::new()));
        {
            let seen = Rc::clone(&seen);
            st.set_on_flip(move |open| seen.borrow_mut().push(open));
        }
        assert!(!st.is_open());
        st.set(true);
        assert!(st.is_open());
        // Redundant set: no second notification.
        st.set(true);
        st.set(false);
        assert!(!st.is_open());
        st.set(true);
        assert_eq!(*seen.borrow(), vec![true, false, true]);
    }

    #[tokio::test]
    async fn native_manifest_wins_and_drops_a_pending_extractor_future() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(Arc::clone(&dropped));
        let native = async { (Ok::<_, String>("native"), 3) };
        let extractor = async move {
            let _guard = guard;
            std::future::pending::<&'static str>().await
        };

        match prefer_native_manifest(native, extractor).await {
            NativePriorityOutcome::Native {
                manifest,
                native_ms,
                extractor_future_dropped,
            } => {
                assert_eq!(manifest, "native");
                assert_eq!(native_ms, 3);
                assert!(extractor_future_dropped);
            }
            NativePriorityOutcome::Fallback { .. } => {
                panic!("a valid native plan must win");
            }
        }
        assert!(dropped.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn native_manifest_overrides_an_already_completed_extractor_result() {
        let (native_ready_tx, native_ready_rx) = tokio::sync::oneshot::channel();
        let native = async move {
            let _ = native_ready_rx.await;
            (Ok::<_, String>("native"), 5)
        };
        let extractor = async move {
            native_ready_tx.send(()).expect("native waiter is alive");
            "extractor"
        };

        match prefer_native_manifest(native, extractor).await {
            NativePriorityOutcome::Native {
                manifest,
                extractor_future_dropped,
                ..
            } => {
                assert_eq!(manifest, "native");
                assert!(!extractor_future_dropped);
            }
            NativePriorityOutcome::Fallback { .. } => {
                panic!("extractor completion must not outrank native intake");
            }
        }
    }

    #[tokio::test]
    async fn failed_native_intake_waits_for_and_returns_the_extractor_result() {
        let native = async { (Err::<&str, _>("unsupported manifest".to_string()), 1) };
        let extractor = async {
            tokio::task::yield_now().await;
            Ok::<_, String>("extractor")
        };

        match prefer_native_manifest(native, extractor).await {
            NativePriorityOutcome::Fallback {
                native_error,
                native_ms,
                extractor_result,
            } => {
                assert_eq!(native_error, "unsupported manifest");
                assert_eq!(native_ms, 1);
                assert_eq!(extractor_result, Ok("extractor"));
            }
            NativePriorityOutcome::Native { .. } => {
                panic!("an unsupported native manifest must fall back");
            }
        }
    }

    #[tokio::test]
    async fn failed_native_intake_falls_back_when_extractors_finish_first() {
        let (native_ready_tx, native_ready_rx) = tokio::sync::oneshot::channel();
        let native = async move {
            let _ = native_ready_rx.await;
            (Err::<&str, _>("unsupported manifest".to_string()), 5)
        };
        let extractor = async move {
            native_ready_tx.send(()).expect("native waiter is alive");
            Ok::<_, String>("extractor")
        };

        match prefer_native_manifest(native, extractor).await {
            NativePriorityOutcome::Fallback {
                native_error,
                native_ms,
                extractor_result,
            } => {
                assert_eq!(native_error, "unsupported manifest");
                assert_eq!(native_ms, 5);
                assert_eq!(extractor_result, Ok("extractor"));
            }
            NativePriorityOutcome::Native { .. } => {
                panic!("an unsupported native manifest must fall back");
            }
        }
    }

    #[test]
    fn native_fallback_reason_is_attached_to_extractor_failures() {
        let result = Err(MediaLookupFailure::MissingTools("yt-dlp missing".into()));
        match attach_native_fallback_reason(result, "manifest was unsupported".into()) {
            Err(MediaLookupFailure::MissingTools(message)) => {
                assert!(message.contains("yt-dlp missing"));
                assert!(message.contains("manifest was unsupported"));
            }
            _ => panic!("the extractor failure must be preserved"),
        }
    }

    #[test]
    fn native_manifest_fallback_reason_is_appended_to_extractor_errors() {
        let message = append_native_fallback_reason(
            "yt-dlp returned HTTP 403",
            Some("The stream server returned HTTP 401"),
        );
        assert!(message.contains("yt-dlp returned HTTP 403"));
        assert!(message.contains("The stream server returned HTTP 401"));
        assert_eq!(
            append_native_fallback_reason("yt-dlp failed", None),
            "yt-dlp failed"
        );
    }

    #[test]
    fn extensionless_native_manifest_candidates_never_use_plain_file_fallback() {
        for url in [
            "https://cdn.example.test/master",
            "https://cdn.example.test/playlist?token=x",
            "https://cdn.example.test/stream?format=m3u8",
            "https://cdn.example.test/stream?type=application/dash%2Bxml",
        ] {
            assert!(!plain_fallback_allowed(url, false), "{url}");
            assert!(!plain_fallback_allowed(url, true), "{url}");
        }
    }

    #[test]
    fn stream_manifests_never_use_the_plain_file_fallback() {
        for extension in ["m3u8", "m3u", "pls", "mpd"] {
            let url = format!("https://cdn.example.test/stream.{extension}");
            assert!(!plain_fallback_allowed(&url, false), "{url}");
            assert!(!plain_fallback_allowed(&url, true), "{url}");
        }
        assert!(plain_fallback_allowed(
            "https://cdn.example.test/archive.zip",
            false
        ));
        assert!(plain_fallback_allowed(
            "https://cdn.example.test/archive.zip",
            true
        ));
    }

    #[test]
    fn txt_endpoint_without_a_hint_keeps_the_plain_file_fallback() {
        for endpoint in [
            "https://cdn.example.test/hls/master.txt",
            "https://cdn.example.test/hls/playlist.txt",
            "https://cdn.example.test/hls/manifest.txt",
            "https://cdn.example.test/hls/index.txt",
        ] {
            // Without an authenticated handoff the extension is only an HLS
            // guess, so a plain text response can still be queued as a file
            // when extraction fails.
            assert!(plain_fallback_allowed(endpoint, false), "{endpoint}");
            // An authenticated hint keeps the manifest URL protected from raw queuing.
            assert!(!plain_fallback_allowed(endpoint, true), "{endpoint}");
            // The endpoint still enters native HLS intake first, so a real #EXTM3U
            // playlist resolves as a manifest before any fallback is considered.
            assert!(
                crate::manifest_intake::is_text_hls_endpoint_url(endpoint),
                "{endpoint}"
            );
        }
        // Any other text URL is treated the same way: natively probed, then
        // still downloadable as a plain file without an authenticated hint.
        assert!(plain_fallback_allowed(
            "https://cdn.example.test/notes.txt",
            false
        ));
    }
}

#[cfg(test)]
mod manifest_filename_tests {
    use crate::download::DownloadManager;
    use crate::media_types::ManifestContainer;

    const SOURCE_URL: &str = "https://cdn.example.test/stream.m3u8";

    fn manifest_filename(filename: &str, container: Option<ManifestContainer>) -> String {
        DownloadManager::manifest_filename_for_container(
            Some(filename),
            SOURCE_URL,
            container.unwrap_or(ManifestContainer::Mkv),
        )
    }

    #[test]
    fn preview_uses_the_same_selected_container_suffix_as_enqueue() {
        assert_eq!(
            manifest_filename("Stream.mkv", Some(ManifestContainer::Ts)),
            "Stream.ts"
        );
        assert_eq!(
            manifest_filename("Stream.mkv", Some(ManifestContainer::Mp4)),
            "Stream.mp4"
        );
        assert_eq!(manifest_filename("Stream.mkv", None), "Stream.mkv");
    }

    #[test]
    fn manifest_container_suffix_does_not_follow_a_stale_or_user_typed_extension() {
        assert_eq!(
            manifest_filename("Stream.ts", Some(ManifestContainer::Mp4)),
            "Stream.mp4"
        );
        assert_eq!(
            manifest_filename("Stream.mp4", Some(ManifestContainer::Ts)),
            "Stream.ts"
        );
        assert_eq!(manifest_filename("Stream.webm", None), "Stream.mkv");
        assert_eq!(
            manifest_filename("archive.part.MKV", Some(ManifestContainer::Ts)),
            "archive.part.ts"
        );
    }
}
