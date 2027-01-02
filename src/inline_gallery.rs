//! Gallery probe orchestration for the inline New Download card.
//!
//! The dual-backend probe (`dual_probe`), unified gallery auth
//! (`GalleryAuth`, `resolve_gallery_auth`) and the gallery file picker page
//! (`push_gallery_picker_page`). Step-bound UI stays in `inline_add.rs`; this
//! module has no dependency on it (the sentrux structure check forbids the
//! cycle). The picker's shared widgets come from `window_rows`; the entry
//! grid from `gallery_grid`.

use crate::gallery_grid::GalleryGrid;
use crate::picker_context::PickerContext;
use crate::window_rows::{
    apply_scheduled_at, picker_enter_confirms, picker_header, selection_action_bar,
};
use gettextrs::{gettext, ngettext};
use gtk4::prelude::*;
use libadwaita as adw;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// One line for the picker's progress row, describing what gallery-dl
/// reported doing. Counts use ngettext so the singular reads naturally.
pub(crate) fn gallery_progress_text(
    progress: &crate::gallery_probe::GalleryProgress,
) -> String {
    use crate::gallery_probe::GalleryProgress;
    match progress {
        GalleryProgress::Collection(title) => {
            gettext("Finding files in “{}”…").replace("{}", title)
        }
        GalleryProgress::Dispatch => gettext("Following a collection…"),
        GalleryProgress::Found(count) => {
            ngettext("Found {} file…", "Found {} files…", *count as u32)
                .replace("{}", &count.to_string())
        }
    }
}

/// Metadata that defines the gallery being enumerated and selected.
pub(crate) struct GalleryPickerSource {
    pub title: String,
    pub url: String,
    pub referer: Option<String>,
    pub filter: crate::gallery_argv::GalleryFilter,
    pub login: Option<crate::download_auth::LoginCredentials>,
}

/// Outcome of the dual-backend probe. The caller (inline_add.rs) checks
/// staleness, routes the real results with `gallery_probe::route_for_collection`, and owns
/// all UI; this only orchestrates the two probes.
pub(crate) enum DualProbeOutcome {
    /// Both probes completed. The caller derives the `ytdlp_video` route()
    /// input (see [`ytdlp_found_video`]) and routes the gallery items.
    Complete {
        gallery: Result<
            Option<Vec<crate::gallery_probe::GalleryItem>>,
            crate::gallery_tools::GalleryError,
        >,
        ytdlp: Result<
            (crate::video::ProbeResult, Option<serde_json::Value>),
            crate::video_tools::VideoError,
        >,
    },
}

/// Inputs for [`dual_probe`].
pub(crate) struct DualProbeCtx<'a> {
    pub url: &'a str,
    pub referer: Option<String>,
    pub browser: String,
    pub login: Option<crate::download_auth::LoginCredentials>,
    pub newest_first: bool,
    pub proxy: Option<crate::net_types::ResolvedProxy>,
    pub youtube_bin: std::path::PathBuf,
    pub tool: std::path::PathBuf,
}

/// Did yt-dlp find video worth showing? The `ytdlp_video` input of
/// `gallery_probe::route_for_collection`. Pure for tests.
pub(crate) fn ytdlp_found_video(
    result: &Result<
        (crate::video::ProbeResult, Option<serde_json::Value>),
        crate::video_tools::VideoError,
    >,
) -> bool {
    let Ok((probe, _)) = result else {
        return false;
    };
    matches!(
        probe,
        crate::video::ProbeResult::Single(_) | crate::video::ProbeResult::Playlist(_)
    )
}

/// The gallery-dl error worth showing on the failure path, if any: a
/// surfaced error (login, challenge, HTTP) is more actionable than
/// yt-dlp's, but only when yt-dlp found nothing to show — a video result
/// always stands over a gallery-dl complaint.
pub(crate) fn preferred_probe_error(
    ytdlp_video: bool,
    gallery: &Result<
        Option<Vec<crate::gallery_probe::GalleryItem>>,
        crate::gallery_tools::GalleryError,
    >,
) -> Option<crate::gallery_tools::GalleryError> {
    if ytdlp_video {
        return None;
    }
    match gallery {
        Err(e) if crate::gallery_probe::should_surface(e) => Some(e.clone()),
        _ => None,
    }
}

/// Authentication source for gallery-dl. The browser-extension handoff jar
/// wins (and preserves its paired user-agent); otherwise gallery-dl reads the
/// selected browser profile directly, avoiding a second yt-dlp export process.
pub(crate) struct GalleryAuth {
    pub cookies_path: Option<std::path::PathBuf>,
    pub cookies_browser: Option<String>,
    pub user_agent: Option<String>,
    /// Card sign-in credentials for this probe, when the user entered them.
    /// Session-only, like the job fields that carry them into downloads.
    pub login: Option<crate::download_auth::LoginCredentials>,
}

/// Resolve auth without spawning a subprocess or staging cookies.
pub(crate) fn resolve_gallery_auth(url: &str, browser: &str) -> GalleryAuth {
    // The jar and browser user-agent are one identity. Resolve them under one
    // store lookup and one freshness decision so an eviction or freshness
    // boundary cannot pair cookies with a UA from a different handoff.
    let (cookies_path, user_agent) = match crate::extension_server::live_handoff_identity(url) {
        Some((path, user_agent)) => (Some(path), user_agent),
        None => (None, None),
    };
    let cookies_browser = if cookies_path.is_none() {
        let spec = crate::video_tools::gallery_cookies_browser_spec(browser);
        if spec.is_none() && !browser.is_empty() && browser != "none" {
            tracing::warn!(
                browser,
                "gallery-dl cannot read this browser profile directly; browser cookies will be unavailable for this probe"
            );
        }
        spec
    } else {
        None
    };
    GalleryAuth {
        cookies_path,
        cookies_browser,
        user_agent,
        login: None,
    }
}

/// Successful gallery-dl previews are reused for the same page and credentials.
/// The probe spawns a subprocess (2-7 s); the yt-dlp half already caches its
/// metadata, so without this a repeat preview still waits on gallery-dl.
const GALLERY_PREVIEW_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const GALLERY_PREVIEW_CACHE_CAPACITY: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GalleryPreviewCacheKey {
    url: String,
    cookies_browser: Option<String>,
    handoff_cookie_hash: Option<[u8; 32]>,
    user_agent: Option<String>,
    referer_hash: Option<[u8; 32]>,
    proxy: Option<String>,
}

type GalleryPreviewCacheMap =
    HashMap<GalleryPreviewCacheKey, (Instant, Vec<crate::gallery_probe::GalleryItem>)>;
type GalleryPreviewCache = Mutex<GalleryPreviewCacheMap>;

static GALLERY_PREVIEW_CACHE: LazyLock<GalleryPreviewCache> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn gallery_preview_cache_key(
    raw_url: &str,
    auth: &GalleryAuth,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    referer: Option<&str>,
) -> Option<GalleryPreviewCacheKey> {
    let mut url = url::Url::parse(raw_url).ok()?;
    url.set_fragment(None);
    if crate::video_cache::has_known_rotating_auth_query(&url) {
        return None;
    }
    let referer_hash = match crate::referrer::cache_identity(referer) {
        crate::referrer::SourceIdentity::Absent => None,
        crate::referrer::SourceIdentity::Origin(hash) => Some(hash),
        crate::referrer::SourceIdentity::Invalid => return None,
    };
    let handoff_cookie_hash = match auth.cookies_path.as_deref() {
        Some(path) => Some(crate::extension_server::handoff_cookie_hash(path)?),
        None => None,
    };
    // A login probe must not reuse (or populate) the anonymous cache slot:
    // fold the username into the browser component of the key.
    let cookies_browser = match (&auth.cookies_browser, &auth.login) {
        (None, None) => None,
        (browser, login) => Some(format!(
            "{}{}",
            browser.as_deref().unwrap_or_default(),
            crate::download_auth::probe_identity_suffix(login.as_ref())
        )),
    };
    Some(GalleryPreviewCacheKey {
        url: url.to_string(),
        cookies_browser,
        handoff_cookie_hash,
        user_agent: auth.user_agent.clone(),
        referer_hash,
        proxy: proxy.map(|resolved| resolved.cli_url.clone()),
    })
}

/// Only non-empty gallery listings are cached; `None` is always a cache miss.
fn gallery_preview_cache_get(
    key: &GalleryPreviewCacheKey,
) -> Option<Vec<crate::gallery_probe::GalleryItem>> {
    let mut cache = GALLERY_PREVIEW_CACHE.lock().ok()?;
    let expired = cache
        .get(key)
        .is_some_and(|(cached_at, _)| cached_at.elapsed() >= GALLERY_PREVIEW_CACHE_TTL);
    if expired {
        cache.remove(key);
        return None;
    }
    cache.get(key).map(|(_, items)| items.clone())
}

fn gallery_preview_cache_insert(
    key: GalleryPreviewCacheKey,
    items: &[crate::gallery_probe::GalleryItem],
) {
    let Ok(mut cache) = GALLERY_PREVIEW_CACHE.lock() else {
        return;
    };
    insert_gallery_preview(&mut cache, key, items, Instant::now());
}

fn insert_gallery_preview(
    cache: &mut GalleryPreviewCacheMap,
    key: GalleryPreviewCacheKey,
    items: &[crate::gallery_probe::GalleryItem],
    now: Instant,
) {
    // Empty listings may be transient; keep them out of the cache so Retry
    // always performs a fresh probe.
    if items.is_empty() {
        return;
    }

    cache.retain(|_, (cached_at, _)| {
        now.saturating_duration_since(*cached_at) < GALLERY_PREVIEW_CACHE_TTL
    });
    if cache.len() >= GALLERY_PREVIEW_CACHE_CAPACITY && !cache.contains_key(&key) {
        let oldest_key = cache
            .iter()
            .min_by_key(|(_, (cached_at, _))| *cached_at)
            .map(|(cached_key, _)| cached_key.clone());
        if let Some(oldest_key) = oldest_key {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(key, (now, items.to_vec()));
}

/// Probe both backends for one URL, concurrently: yt-dlp's video check and
/// gallery-dl's item listing. Both results go back to the caller, which
/// routes them with the established `route()`. A gallery-dl hit no longer
/// cancels yt-dlp: the user's video/gallery choice needs yt-dlp's result
/// too, so a lookup takes the slower probe's time, not the faster one's.
///
/// Cookies: yt-dlp's source (handoff jar or --cookies-from-browser) needs no
/// export step, so it starts immediately; gallery-dl resolves its auth first
/// (`resolve_gallery_auth`).
pub(crate) async fn dual_probe(ctx: DualProbeCtx<'_>) -> DualProbeOutcome {
    let total_started = std::time::Instant::now();
    let url = ctx.url.to_string();
    let host = crate::video_probe::page_host(&url);
    // Staging failure is a hard error, never a silent anonymous probe
    // (which would also poison the anonymous metadata cache slots).
    let (ytdlp_config_guard, gallery_config_guard) = match &ctx.login {
        Some(l) => {
            match (
                crate::download_auth::StagedLoginConfig::for_ytdlp(l),
                crate::download_auth::StagedLoginConfig::for_gallery(l),
            ) {
                (Ok(y), Ok(g)) => (Some(y), Some(g)),
                (Err(e), _) | (_, Err(e)) => {
                    return DualProbeOutcome::Complete {
                        gallery: Err(crate::gallery_tools::GalleryError::probe(format!(
                            "{}: {e}",
                            gettext("Could not stage sign-in credentials")
                        ))),
                        ytdlp: Err(crate::video_tools::VideoError::staging(format!(
                            "{}: {e}",
                            gettext("Could not stage sign-in credentials")
                        ))),
                    };
                }
            }
        }
        None => (None, None),
    };
    // yt-dlp starts immediately: it uses the handoff jar or
    // --cookies-from-browser, not the exported file below.
    let ytdlp_fut = crate::video::fetch_video_infos(crate::video::VideoProbeRequest {
        youtube_bin: ctx.youtube_bin,
        url: url.clone(),
        cookies_browser: ctx.browser.clone(),
        login_config: ytdlp_config_guard
            .as_ref()
            .map(|guard| guard.path().to_path_buf()),
        newest_first: ctx.newest_first,
        fetch_proxy: ctx.proxy.clone(),
        referer: ctx.referer.clone(),
        cancel: None,
    });
    // Resolve a handoff jar or browser selector without spawning an export
    // process, so gallery-dl and yt-dlp can probe concurrently.
    let gallery_fut = async {
        let gallery_started = Instant::now();
        let mut auth = resolve_gallery_auth(&url, &ctx.browser);
        auth.login = ctx.login.clone();
        let cache_key =
            gallery_preview_cache_key(&url, &auth, ctx.proxy.as_ref(), ctx.referer.as_deref());
        let cached = cache_key.as_ref().and_then(gallery_preview_cache_get);
        let r = if let Some(items) = cached {
            tracing::debug!(url_host = %host, "gallery-dl preview cache hit");
            Ok(Some(items))
        } else {
            let referer_context =
                ctx.referer
                    .as_deref()
                    .map(|source| crate::referrer::RefererContext {
                        source,
                        target: &url,
                    });
            let r = crate::gallery_probe::probe_gallery_with_proxy(
                &ctx.tool,
                &url,
                crate::gallery_probe::GalleryProbeOptions {
                    cookies_file: auth.cookies_path.as_deref(),
                    cookies_browser: auth.cookies_browser.as_deref(),
                    user_agent: auth.user_agent.as_deref(),
                    proxy: ctx.proxy.as_ref(),
                    referer_context,
                    login_config: gallery_config_guard.as_ref().map(|guard| guard.path()),
                },
            )
            .await
            .map_err(|e| {
                crate::gallery_tools::GalleryError::probe(crate::download_auth::scrub_credentials(
                    &e.to_string(),
                    ctx.login.as_ref(),
                ))
            });
            // Errors may be transient and Retry must actually retry. Re-hash
            // after the probe: a replaced or removed jar must not store its
            // result under the old credentials' key.
            let unchanged =
                gallery_preview_cache_key(&url, &auth, ctx.proxy.as_ref(), ctx.referer.as_deref())
                    == cache_key;
            if let Ok(Some(items)) = &r
                && let Some(key) = cache_key
                && unchanged
            {
                gallery_preview_cache_insert(key, items);
            }
            r
        };
        // Keep the chosen cookie source alive until the probe finishes.
        drop(auth);
        tracing::info!(
            url_host = %host,
            gallery_ms = gallery_started.elapsed().as_millis() as u64,
            result = if r.is_ok() { "ok" } else { "error" },
            "gallery-dl lookup timing"
        );
        r
    };

    // A multi-item gallery wins the route regardless of yt-dlp, so return
    // as soon as it lands and cancel a slow yt-dlp probe instead of waiting
    // out its timeout.
    tokio::pin!(ytdlp_fut);
    tokio::pin!(gallery_fut);
    let (ytdlp, gallery) = tokio::select! {
        gallery = &mut gallery_fut => {
            if matches!(&gallery, Ok(Some(items)) if items.len() >= 2) {
                (Err(crate::video_tools::VideoError::Cancelled), gallery)
            } else {
                let ytdlp = (&mut ytdlp_fut).await;
                (ytdlp, gallery)
            }
        }
        ytdlp = &mut ytdlp_fut => {
            let gallery = (&mut gallery_fut).await;
            (ytdlp, gallery)
        }
    };
    tracing::info!(
        url_host = %host,
        dual_probe_total_ms = total_started.elapsed().as_millis() as u64,
        gallery_result = if gallery.is_ok() { "ok" } else { "error" },
        ytdlp_result = match &ytdlp {
            Ok(_) => "ok",
            Err(crate::video_tools::VideoError::Cancelled) => "cancelled",
            Err(_) => "error",
        },
        "dual media probe timing"
    );
    DualProbeOutcome::Complete { gallery, ytdlp }
}

/// Handles into a live gallery-picker page, so streamed enumeration can
/// fill the grid and update the error caption and gated action bar.
pub(crate) struct GalleryPickerStream {
    grid: GalleryGrid,
    page_url: String,
    error_caption: gtk4::Label,
    loading_widget: gtk4::Box,
    loading_spinner: gtk4::Spinner,
    loading_label: gtk4::Label,
    loading: Rc<Cell<bool>>,
    add_btn: gtk4::Button,
    select_all_btn: gtk4::Button,
    select_none_btn: gtk4::Button,
}

impl GalleryPickerStream {
    /// Show what the tool is doing right now in the progress row.
    pub(crate) fn set_progress(&self, text: &str) {
        if self.loading_label.text() != text {
            self.loading_label.set_text(text);
        }
    }

    fn stop_loading(&self) {
        self.loading.set(false);
        self.loading_spinner.stop();
        self.loading_widget.set_visible(false);
    }

    /// Append one burst of streamed items to the picker grid.
    pub(crate) fn append(&self, items: &[crate::gallery_probe::GalleryItem]) {
        let titles = items
            .iter()
            .map(|item| {
                let item_url = item
                    .extra
                    .get("_gallery_dl_url")
                    .and_then(|value| value.as_str())
                    .unwrap_or(&self.page_url);
                crate::gallery_probe::probe_title(item, item_url)
            })
            .collect::<Vec<_>>();
        let file_hashes = items
            .iter()
            .map(|item| {
                item.extra
                    .get("_gallery_dl_url")
                    .and_then(|value| value.as_str())
                    .map(|url| {
                        crate::gallery_argv::file_selection_sha256(
                            url,
                            &item.filename,
                            &item.extension,
                        )
                    })
            })
            .collect::<Vec<_>>();
        let file_urls = items
            .iter()
            .map(|item| {
                item.extra
                    .get("_gallery_dl_url")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|url| crate::gallery_argv::usable_gallery_item_url(url))
                    .map(str::to_string)
            })
            .collect::<Vec<_>>();
        self.grid
            .append_with_file_metadata(&titles, &file_hashes, &file_urls);
    }

    /// Stream finished: enable the action bar.
    pub(crate) fn mark_loaded(&self) {
        self.stop_loading();
        let has_items = self.grid.len() > 0;
        self.add_btn.set_sensitive(has_items);
        self.select_all_btn.set_sensitive(has_items);
        self.select_none_btn.set_sensitive(has_items);
        if !has_items {
            self.error_caption.set_label(&gettext("No files found"));
            self.error_caption.set_visible(true);
        }
    }

    /// Stream failed after items arrived: keep the partial list selectable
    /// and surface the message.
    pub(crate) fn show_error(&self, message: &str) {
        self.stop_loading();
        self.error_caption.set_label(message);
        self.error_caption.set_visible(true);
        let has_items = self.grid.len() > 0;
        self.add_btn.set_sensitive(has_items);
        self.select_all_btn.set_sensitive(has_items);
        self.select_none_btn.set_sensitive(has_items);
    }
}

/// Gallery file picker as a right-sliding card page: one toggle cell per
/// file (all on by default), mirroring the picker pages. The selection
/// submits each row's own item URL when all selected rows carry usable direct
/// HTTP(S) URLs, falling back to a gallery-dl `--range` spec on the original
/// page otherwise.
///
/// The grid arrives empty and fills from a streamed enumeration (see
/// `GalleryPickerStream`); `None` means another picker page already owns
/// the screen, so the caller should drop its enumeration.
pub(crate) fn push_gallery_picker_page(
    context: PickerContext<'_>,
    scheduled_at: Option<i64>,
    loading_delay: Duration,
    source: GalleryPickerSource,
    grid: GalleryGrid,
) -> Option<GalleryPickerStream> {
    let PickerContext {
        nav,
        manager,
        dest_dir,
        close_card,
    } = context;
    let GalleryPickerSource {
        title,
        url,
        referer,
        filter,
        login,
    } = source;
    // Only the form opens a picker: another picker (playlist, torrent) may
    // already own the card.
    if !crate::window_rows::form_is_visible(nav) {
        return None;
    }
    let page_url = url.clone();

    let list_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .build();
    list_box.set_margin_top(12);
    list_box.set_margin_bottom(12);
    list_box.set_margin_start(12);
    list_box.set_margin_end(12);
    // The grid keeps its natural height for small selections and caps its
    // viewport for long galleries; the rest of the page stays content-sized.
    list_box.append(grid.widget());
    let error_caption = gtk4::Label::builder()
        .label("")
        .css_classes(["error", "caption"])
        .halign(gtk4::Align::Start)
        .visible(false)
        .build();
    list_box.append(&error_caption);

    let loading_widget = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    loading_widget.set_valign(gtk4::Align::Center);
    let loading_spinner = gtk4::Spinner::new();
    loading_spinner.set_size_request(16, 16);
    let loading_label = gtk4::Label::builder()
        .label(gettext("Finding files…"))
        .css_classes(["dimmed", "caption"])
        .build();
    loading_widget.append(&loading_spinner);
    loading_widget.append(&loading_label);
    loading_widget.set_visible(false);
    let loading_widget_for_header: gtk4::Widget = loading_widget.clone().upcast();

    let toolbar = adw::ToolbarView::new();
    let (header, _) = picker_header(nav, &title, "", Some(&loading_widget_for_header));
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&list_box));
    let (action_bar, select_all_btn, select_none_btn, add_btn) = selection_action_bar();
    toolbar.add_bottom_bar(&action_bar);
    let picker_page = adw::NavigationPage::builder()
        .tag("gallery-picker")
        .title(&title)
        .child(&toolbar)
        .build();
    picker_enter_confirms(&picker_page, &add_btn);

    let loading = Rc::new(Cell::new(true));
    let loading_state = Rc::clone(&loading);
    if loading_delay.is_zero() {
        loading_widget.set_visible(true);
        loading_spinner.start();
    } else {
        let spinner_weak = loading_spinner.downgrade();
        let loading_widget_weak = loading_widget.downgrade();
        glib::timeout_add_local_once(loading_delay, move || {
            if loading_state.get()
                && let (Some(spinner), Some(widget)) =
                    (spinner_weak.upgrade(), loading_widget_weak.upgrade())
            {
                widget.set_visible(true);
                spinner.start();
            }
        });
    }

    // Items are still streaming in: nothing may be queued until the stream
    // ends (`mark_loaded`/`show_error` enable the bar), so a partial list
    // can't be submitted by mistake.
    add_btn.set_sensitive(false);
    select_all_btn.set_sensitive(false);
    select_none_btn.set_sensitive(false);

    grid.wire_selection_bar(&select_all_btn, &select_none_btn, &add_btn, |n| {
        ngettext("_Queue {} file", "_Queue {} files", n as u32).replace("{}", &n.to_string())
    });

    {
        let grid = grid.clone();
        let error_caption = error_caption.clone();
        // Weak: the button owns this handler, so a strong button here is a
        // cycle that leaks the page (and the grid's streamed titles) forever.
        let add_btn_weak = add_btn.downgrade();
        add_btn.connect_clicked(move |_| {
            let Some(add_btn) = add_btn_weak.upgrade() else {
                return;
            };
            if !add_btn.is_sensitive() {
                return;
            }
            // Prefer the selected rows' own item URLs: they stay correct even
            // if the gallery changed after enumeration. Any selected row
            // without a usable direct URL falls back to the positional
            // `--range` plus stable-identity path over the original page.
            let selected = grid.selected_indices();
            if selected.is_empty() {
                error_caption.set_text(&gettext("Select at least one file"));
                error_caption.set_visible(true);
                return;
            }
            let Some(range) = crate::gallery_argv::range_spec(&selected) else {
                error_caption.set_text(&gettext("Select at least one file"));
                error_caption.set_visible(true);
                return;
            };
            let Some(selected_file_hashes) = grid.selected_file_hashes() else {
                error_caption.set_text(&gettext("Could not identify one or more selected files"));
                error_caption.set_visible(true);
                return;
            };
            if selected_file_hashes.is_empty()
                || selected_file_hashes.len()
                    > crate::gallery_argv::MAX_STORED_GALLERY_SELECTED_FILES
            {
                error_caption.set_text(&gettext("Select fewer files"));
                error_caption.set_visible(true);
                return;
            }
            let selected_file_urls = grid.selected_file_urls();
            // Disable while the enqueue runs: a second click would enqueue duplicates.
            add_btn.set_sensitive(false);
            let settings = manager.settings();
            let base_job = crate::gallery_argv::GalleryJob {
                item_id: 0, // enqueue_gallery assigns the real row ID.
                page_url: url.clone(),
                referer: referer.clone(),
                title: title.clone(),
                file_count: Some(selected.len() as u32),
                dest_dir: std::path::PathBuf::from("."),
                filter,
                cookies_browser: settings.cookies_browser().to_string(),
                login: login.clone(),
                speed_limit: crate::gallery_runner::gallery_speed_limit(settings),
                // Older Grab builds ignore the identity field; retain a range
                // fallback so restoring this entry cannot become full-gallery.
                range: Some(range),
                selected_file_hashes: Some(selected_file_hashes),
                selected_file_urls,
                file_rows: Vec::new(),
            };
            let manager = Rc::clone(&manager);
            let dest_dir = Rc::clone(&dest_dir);
            let close_card = Rc::clone(&close_card);
            let error_caption = error_caption.clone();
            let add_btn_weak = add_btn_weak.clone();
            gtk4::glib::spawn_future_local(async move {
                let mut job = base_job;
                job.dest_dir = std::path::PathBuf::from(dest_dir.borrow().clone());
                match manager.enqueue_gallery_async_batched(&job).await {
                    Ok((item, guard)) => {
                        apply_scheduled_at(&item, scheduled_at);
                        // Defer picker teardown until the clicked signal unwinds.
                        let close = close_card.clone();
                        gtk4::glib::idle_add_local_once(move || close());
                        drop(guard);
                    }
                    Err(e) => {
                        error_caption.set_text(&e);
                        error_caption.set_visible(true);
                        if let Some(add_btn) = add_btn_weak.upgrade() {
                            add_btn.set_sensitive(true);
                        }
                    }
                }
            });
        });
    }

    nav.push(&picker_page);
    Some(GalleryPickerStream {
        grid,
        page_url,
        error_caption,
        loading_widget,
        loading_spinner,
        loading_label,
        loading,
        add_btn,
        select_all_btn,
        select_none_btn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ytdlp_found_video_cases() {
        // A single video counts as "found video".
        assert!(ytdlp_found_video(&Ok((
            crate::video::ProbeResult::Single(crate::video::VideoInfo {
                title: "T".into(),
                page_url: "https://example.com/p".into(),
                formats: Box::default(),
                is_live: false,
                fetchable: true,
            }),
            None,
        ))));
        // A playlist counts too (it plays through the picker).
        assert!(ytdlp_found_video(&Ok((
            crate::video::ProbeResult::Playlist(crate::media_types::PlaylistInfo {
                title: "T".into(),
                page_url: "https://example.com/p".into(),
                kind: crate::media_types::PlaylistKind::Playlist,
                total: 0,
                items: Box::default(),
            }),
            None,
        ))));
        // A probe error found nothing.
        assert!(!ytdlp_found_video(&Err(
            crate::video_tools::VideoError::Message("nope".into())
        )));
    }

    #[test]
    fn gallery_auth_resolves_the_extension_cookie_jar_and_paired_user_agent() {
        let url = "https://gallery-handoff.example.test/collection";
        let cookies = [crate::extension_server::Cookie {
            name: "session".to_string(),
            value: "fixture".to_string(),
            domain: None,
            host_only: None,
            path: None,
            secure: None,
            expiration_date: None,
        }];
        let _store_guard = crate::extension_server::exclusive_test_state_blocking();
        let _cleanup = crate::extension_server::HandoffCookieCleanup::new(url);
        let path = crate::extension_server::write_handoff_cookies(url, &cookies)
            .expect("stage extension cookie fixture");
        crate::extension_server::store_handoff_cookies(
            url,
            path.clone(),
            Some("Grab-Test-UA".to_string()),
        );

        let auth = resolve_gallery_auth(url, "none");
        assert_eq!(auth.cookies_path.as_deref(), Some(path.as_path()));
        assert_eq!(auth.user_agent.as_deref(), Some("Grab-Test-UA"));
        assert!(auth.cookies_browser.is_none());
    }

    fn cache_auth(
        cookies_path: Option<std::path::PathBuf>,
        cookies_browser: Option<&str>,
        user_agent: Option<&str>,
    ) -> GalleryAuth {
        GalleryAuth {
            cookies_path,
            cookies_browser: cookies_browser.map(str::to_string),
            user_agent: user_agent.map(str::to_string),
            login: None,
        }
    }

    #[test]
    fn gallery_preview_cache_key_separates_urls_auth_and_proxies() {
        let url = "https://gallery-cache.example.test/collection#top";
        let anonymous = cache_auth(None, None, None);
        let base = gallery_preview_cache_key(url, &anonymous, None, None).expect("anonymous key");
        assert!(
            gallery_preview_cache_key(
                "https://gallery-cache.example.test/collection",
                &anonymous,
                None,
                None
            ) == Some(base.clone()),
            "the fragment is not part of the page identity"
        );
        let other_url = "https://gallery-cache.example.test/other";
        assert!(
            gallery_preview_cache_key(other_url, &anonymous, None, None) != Some(base.clone()),
            "different page URLs must not share a cache key"
        );
        assert!(
            gallery_preview_cache_key(url, &cache_auth(None, Some("firefox"), None), None, None)
                != Some(base.clone()),
            "a browser profile must not reuse an anonymous probe"
        );
        assert!(
            gallery_preview_cache_key(
                url,
                &cache_auth(None, None, Some("Grab-Test-UA")),
                None,
                None
            ) != Some(base.clone()),
            "the paired user agent is part of the identity"
        );
        let proxy = crate::net_types::ResolvedProxy {
            proxies: Vec::new(),
            cli_url: "socks5h://127.0.0.1:9050".to_string(),
            no_proxy_env: String::new(),
        };
        assert!(
            gallery_preview_cache_key(url, &anonymous, Some(&proxy), None) != Some(base.clone()),
            "a proxy can change what the extractor returns"
        );
        // A login probe must not reuse the anonymous (or other-user) slot,
        // and the password must never appear in the key.
        let mut login_auth = cache_auth(None, Some("firefox"), None);
        login_auth.login = Some(
            crate::download_auth::LoginCredentials::new("alice".into(), "wrong-password".into())
                .unwrap(),
        );
        let login_key = gallery_preview_cache_key(url, &login_auth, None, None).expect("login key");
        assert_ne!(
            Some(login_key.clone()),
            gallery_preview_cache_key(url, &cache_auth(None, Some("firefox"), None), None, None),
            "a login probe must not reuse the anonymous slot"
        );
        assert!(
            !format!("{login_key:?}").contains("wrong-password"),
            "password must never be part of the cache key"
        );
        let mut other_user = cache_auth(None, Some("firefox"), None);
        other_user.login = Some(
            crate::download_auth::LoginCredentials::new("bob".into(), "wrong-password".into())
                .unwrap(),
        );
        assert_ne!(
            gallery_preview_cache_key(url, &other_user, None, None),
            Some(login_key),
            "different login users must not share a cache slot"
        );
    }

    #[test]
    fn gallery_preview_cache_identity_includes_the_source_page() {
        let url = "https://gallery-cache.example.test/collection";
        let auth = cache_auth(None, None, None);
        let source = "https://origin.example.test/watch?id=one#player";
        let same_source = "https://origin.example.test/other/path?token=two#other";
        let different_source = "https://other.example.test/watch?id=one";

        let base = gallery_preview_cache_key(url, &auth, None, None).expect("without a Referer");
        let first =
            gallery_preview_cache_key(url, &auth, None, Some(source)).expect("with a Referer");
        let same = gallery_preview_cache_key(url, &auth, None, Some(same_source))
            .expect("equivalent Referer");
        let different = gallery_preview_cache_key(url, &auth, None, Some(different_source))
            .expect("different Referer");

        assert_ne!(base, first, "a source page changes the extractor request");
        assert_eq!(
            first, same,
            "fragments are not part of the Referer identity"
        );
        assert_ne!(
            first, different,
            "different source origins must not share a preview"
        );
    }

    #[test]
    fn invalid_source_referrer_disables_gallery_preview_cache() {
        let url = "https://gallery-cache.example.test/collection";
        let auth = cache_auth(None, None, None);
        assert!(gallery_preview_cache_key(url, &auth, None, Some("file:///etc/passwd")).is_none());
    }

    #[test]
    fn gallery_preview_cache_hashes_jar_contents_and_rejects_signed_pages() {
        let directory = tempfile::tempdir().expect("temporary cookie directory");
        let first = directory.path().join("first.jar");
        let second = directory.path().join("second.jar");
        let contents = b"# Netscape HTTP Cookie File\n.example.test\tTRUE\t/\tFALSE\t0\tsid\tv\n";
        std::fs::write(&first, contents).expect("first jar");
        std::fs::write(&second, contents).expect("second jar");
        let url = "https://gallery-cache.example.test/collection";

        let first_key =
            gallery_preview_cache_key(url, &cache_auth(Some(first), None, None), None, None)
                .expect("handoff key");
        let second_key = gallery_preview_cache_key(
            url,
            &cache_auth(Some(second.clone()), None, None),
            None,
            None,
        )
        .expect("handoff key");
        assert!(
            first_key == second_key,
            "a new staged path with the same cookies must reuse the probe"
        );

        std::fs::write(&second, b"# Netscape HTTP Cookie File\n").expect("changed jar");
        assert!(
            gallery_preview_cache_key(url, &cache_auth(Some(second), None, None), None, None)
                .expect("handoff key")
                != first_key,
            "changed cookies must invalidate the probe"
        );

        assert!(
            gallery_preview_cache_key(
                "https://gallery-cache.example.test/collection?token=secret",
                &cache_auth(None, None, None),
                None,
                None
            )
            .is_none(),
            "signed page URLs must not be retained"
        );
    }

    #[test]
    fn gallery_preview_cache_reuses_successes_and_expires_entries() {
        let key = GalleryPreviewCacheKey {
            url: "https://gallery-cache.example.test/reuse".to_string(),
            cookies_browser: None,
            handoff_cookie_hash: None,
            user_agent: None,
            referer_hash: None,
            proxy: None,
        };
        let items = vec![crate::gallery_probe::GalleryItem {
            filename: "one.jpg".to_string(),
            extension: "jpg".to_string(),
            category: "image".to_string(),
            extra: serde_json::Map::new(),
        }];
        gallery_preview_cache_insert(key.clone(), &items);
        let cached = gallery_preview_cache_get(&key).expect("cache hit");
        assert_eq!(cached.len(), 1);

        GALLERY_PREVIEW_CACHE.lock().expect("cache lock").insert(
            key.clone(),
            (
                Instant::now() - GALLERY_PREVIEW_CACHE_TTL - Duration::from_secs(1),
                items,
            ),
        );
        assert!(gallery_preview_cache_get(&key).is_none());
    }

    #[test]
    fn gallery_preview_cache_skips_negative_results_and_evicts_oldest_entry() {
        let mut cache = GalleryPreviewCacheMap::new();
        let key = |name: &str| GalleryPreviewCacheKey {
            url: format!("https://gallery-cache.example.test/{name}"),
            cookies_browser: None,
            handoff_cookie_hash: None,
            user_agent: None,
            referer_hash: None,
            proxy: None,
        };
        let start = Instant::now();
        let empty_key = key("empty");
        insert_gallery_preview(&mut cache, empty_key.clone(), &[], start);
        assert!(!cache.contains_key(&empty_key));

        let items = vec![crate::gallery_probe::GalleryItem {
            filename: "one.jpg".to_string(),
            extension: "jpg".to_string(),
            category: "image".to_string(),
            extra: serde_json::Map::new(),
        }];
        for index in 0..GALLERY_PREVIEW_CACHE_CAPACITY {
            let inserted_at =
                start + Duration::from_secs(u64::try_from(index).expect("cache index fits u64"));
            insert_gallery_preview(
                &mut cache,
                key(&format!("item-{index}")),
                &items,
                inserted_at,
            );
        }
        assert_eq!(cache.len(), GALLERY_PREVIEW_CACHE_CAPACITY);

        let overflow_key = key("overflow");
        let inserted_at = start
            + Duration::from_secs(
                u64::try_from(GALLERY_PREVIEW_CACHE_CAPACITY).expect("cache capacity fits u64"),
            );
        insert_gallery_preview(&mut cache, overflow_key.clone(), &items, inserted_at);

        assert_eq!(cache.len(), GALLERY_PREVIEW_CACHE_CAPACITY);
        assert!(!cache.contains_key(&key("item-0")));
        assert!(cache.contains_key(&key("item-1")));
        assert!(cache.contains_key(&overflow_key));
    }

    #[test]
    fn preferred_probe_error_cases() {
        // A surfaced gallery error wins when yt-dlp found nothing.
        let surfaced = Err(crate::gallery_tools::GalleryError::probe("HttpError: 403"));
        assert!(preferred_probe_error(false, &surfaced).is_some());
        // A yt-dlp video stands over a gallery-dl complaint.
        assert!(preferred_probe_error(true, &surfaced).is_none());
        // Non-surfaced gallery errors fall through to yt-dlp's error.
        let unsupported = Err(crate::gallery_tools::GalleryError::probe("unsupported url"));
        assert!(preferred_probe_error(false, &unsupported).is_none());
    }

    /// A multi-item gallery already wins the route regardless of yt-dlp, so
    /// `dual_probe` must return as soon as gallery reaches two items instead
    /// of waiting out a slow yt-dlp timeout.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn dual_probe_short_circuits_slow_ytdlp_for_multi_item_gallery() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let ytdlp = dir.path().join("yt-dlp");
        std::fs::write(
            &ytdlp,
            concat!(
                "#!/bin/sh\n",
                "if [ \"$1\" = \"--version\" ]; then printf '2026.08.19\\n'; exit 0; fi\n",
                "if [ \"$1\" = \"--list-impersonate-targets\" ]; then exit 0; fi\n",
                "sleep 30\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gallery_tool = dir.path().join("gallery-dl");
        std::fs::write(
            &gallery_tool,
            concat!(
                "#!/bin/sh\n",
                "printf '%s' '[[3, \"https://cdn.example/1.jpg\", {\"filename\":\"1\", \"extension\":\"jpg\", \"category\":\"test\"}], ",
                "[3, \"https://cdn.example/2.jpg\", {\"filename\":\"2\", \"extension\":\"jpg\", \"category\":\"test\"}]]'\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gallery_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let url = format!(
            "https://dual-probe-shortcircuit-{}.example.test/gallery",
            std::process::id()
        );
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            dual_probe(DualProbeCtx {
                url: &url,
                referer: None,
                browser: "none".to_string(),
                login: None,
                newest_first: false,
                proxy: None,
                youtube_bin: ytdlp,
                tool: gallery_tool,
            }),
        )
        .await
        .expect("dual_probe must not wait for a slow yt-dlp once gallery has multiple items");
        let DualProbeOutcome::Complete { gallery, .. } = outcome;
        let items = gallery
            .expect("gallery result")
            .expect("gallery should return items");
        assert_eq!(items.len(), 2);
    }
}
