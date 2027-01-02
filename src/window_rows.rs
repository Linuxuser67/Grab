//! Row widgets: list-row construction, refresh ticks, pulse gating, the
//! picker toolkit and the shared builders. UI leaf module (gtk/adw).

use crate::download::{DownloadItem, DownloadManager, RemovedSnapshot};
use crate::download_pieces::{BLOCK_CELLS, aggregate};
use crate::download_store::DownloadStatus;
use adw::prelude::*;
use gettextrs::{gettext, ngettext};
use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

// Process-wide guard against stacked failure dialogs: bulk failures must
// coalesce into one dialog, so the live dialog (if any) is tracked here.
// Main-thread-only state (connect_notify_local); a closed dialog stops
// upgrading its WeakRef and the next failure opens a fresh one.
thread_local! {
    static FAILURE_DIALOG: std::cell::RefCell<Option<glib::WeakRef<adw::AlertDialog>>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureFeedback {
    Dialog,
    Toast,
    None,
}

/// Select feedback appropriate to whether the app window is in use.
fn failure_feedback(first: bool, window_active: bool, dialog_open: bool) -> FailureFeedback {
    if !window_active {
        FailureFeedback::None
    } else if first && !dialog_open {
        FailureFeedback::Dialog
    } else {
        FailureFeedback::Toast
    }
}

#[cfg(test)]
mod failure_feedback_tests {
    use super::*;

    #[test]
    fn first_active_failure_opens_the_details_dialog() {
        assert_eq!(failure_feedback(true, true, false), FailureFeedback::Dialog);
    }

    #[test]
    fn subsequent_active_failures_use_toasts_instead_of_stacking_dialogs() {
        assert_eq!(failure_feedback(false, true, false), FailureFeedback::Toast);
        assert_eq!(failure_feedback(true, true, true), FailureFeedback::Toast);
    }

    #[test]
    fn inactive_window_does_not_queue_in_app_feedback() {
        assert_eq!(failure_feedback(true, false, false), FailureFeedback::None);
        assert_eq!(failure_feedback(false, false, true), FailureFeedback::None);
    }
}

/// Whether a row can expose its downloaded-piece map.
fn piece_map_status_available(status: DownloadStatus) -> bool {
    matches!(
        status,
        DownloadStatus::Downloading | DownloadStatus::Paused | DownloadStatus::Seeding
    )
}

#[cfg(test)]
mod piece_map_status_tests {
    use super::piece_map_status_available;
    use crate::download_store::DownloadStatus;

    #[test]
    fn seeding_rows_keep_piece_map_interaction() {
        assert!(piece_map_status_available(DownloadStatus::Downloading));
        assert!(piece_map_status_available(DownloadStatus::Paused));
        assert!(piece_map_status_available(DownloadStatus::Seeding));
        assert!(!piece_map_status_available(DownloadStatus::Queued));
        assert!(!piece_map_status_available(DownloadStatus::Done));
    }
}

fn icon_button(icon: &str, tooltip: &str) -> gtk4::Button {
    let b = gtk4::Button::builder()
        .icon_name(icon)
        .css_classes(["flat"])
        .tooltip_text(tooltip)
        .valign(gtk4::Align::Center)
        .build();
    b.update_property(&[gtk4::accessible::Property::Label(tooltip)]);
    b
}

/// Default file name for a probed video under the current preferences; the
/// intake sanitizes it and falls back to the URL stem.
pub(crate) fn default_name_for(
    settings: &crate::settings::AppSettings,
    title: &str,
    audio_only: bool,
) -> String {
    let remux = crate::video_prefs::remux_video_active(&settings.remux_video());
    crate::video::default_video_filename(title, audio_only, remux.as_deref())
}

/// ngettext with the "{n}" slot filled so translators can reposition it.
pub(crate) fn ngettext_count(singular: &str, plural: &str, n: usize) -> String {
    ngettext(singular, plural, n as u32).replace("{n}", &n.to_string())
}

/// Hidden error caption for a preferences group, shown on failure.
pub(crate) fn error_label(group: &adw::PreferencesGroup) -> gtk4::Label {
    let label = gtk4::Label::builder()
        .label("")
        .css_classes(["error", "caption"])
        .halign(gtk4::Align::Start)
        .visible(false)
        .build();
    group.add(&label);
    label
}

/// HIG selection-mode action bar shared by the pickers: returns the bar and
/// its three buttons for the caller to wire.
pub(crate) fn selection_action_bar() -> (gtk4::ActionBar, gtk4::Button, gtk4::Button, gtk4::Button)
{
    let action_bar = gtk4::ActionBar::new();
    let select_all_btn = gtk4::Button::builder().label(gettext("Select All")).build();
    let select_none_btn = gtk4::Button::builder()
        .label(gettext("Select None"))
        .build();
    let add_btn = gtk4::Button::builder()
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build();
    action_bar.pack_start(&select_all_btn);
    action_bar.pack_start(&select_none_btn);
    action_bar.pack_end(&add_btn);
    (action_bar, select_all_btn, select_none_btn, add_btn)
}

/// Apply a scheduled timestamp to a freshly enqueued item. Future timestamps
/// become Scheduled; past ones (the 12:00 default is often stale by Add time)
/// queue immediately, mirroring restore_existing's overdue handling.
pub(crate) fn apply_scheduled_at(item: &DownloadItem, scheduled_at: Option<i64>) {
    if let Some(ts) = scheduled_at {
        let now = glib::DateTime::now_local()
            .map(|dt| dt.to_unix())
            .unwrap_or(0);
        if ts > now {
            item.set_scheduled_at(ts);
            item.set_status(DownloadStatus::Scheduled);
        }
    }
}

/// Enter confirms a picker page's action: the card-scoped counterpart of the
/// old dialog's default widget. Rows and buttons keep Enter for their own
/// activation — they stop the event before it bubbles up here — so this only
/// fires when focus is on the page background.
pub(crate) fn picker_enter_confirms(page: &adw::NavigationPage, add_btn: &gtk4::Button) {
    let key = gtk4::EventControllerKey::new();
    let add_btn = add_btn.clone();
    key.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk4::gdk::Key::Return || keyval == gtk4::gdk::Key::KP_Enter {
            // emit_clicked bypasses sensitivity; skip while the import is in flight.
            if add_btn.is_sensitive() {
                add_btn.emit_clicked();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    page.add_controller(key);
}

/// True only while the New Download card's form page owns navigation.
/// Collection/torrent results must not stack picker pages over an active picker.
pub(crate) fn form_is_visible(nav: &adw::NavigationView) -> bool {
    nav.visible_page_tag().as_deref() == Some("form")
}

/// Compact picker header: back + title + dimmed count on one tight row.
/// The auto `AdwHeaderBar` left the centered title floating in 48px of
/// chrome with nothing else in it; a picker embedded in a card earns a
/// denser row. Back pops the navigation page (Esc still collapses the
/// whole card); the selection actions stay in the bottom action bar.
///
/// Returns the header and count-label handle. Pass an empty count to hide
/// the count label when a picker does not need to display one. An optional
/// trailing control is appended after the count label.
pub(crate) fn picker_header(
    nav: &adw::NavigationView,
    title: &str,
    count: &str,
    trailing: Option<&gtk4::Widget>,
) -> (gtk4::Box, gtk4::Label) {
    let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    header.add_css_class("grab-picker-header");
    header.set_margin_top(6);
    header.set_margin_bottom(6);
    header.set_margin_start(6);
    header.set_margin_end(12);
    let back = gtk4::Button::builder()
        .icon_name("go-previous-symbolic")
        .css_classes(["flat", "circular"])
        .tooltip_text(gettext("Back"))
        .valign(gtk4::Align::Center)
        .build();
    back.update_property(&[gtk4::accessible::Property::Label(&gettext("Back"))]);
    {
        // Weak: the view owns this page, so a strong nav here keeps the whole
        // picker page alive after it is popped.
        let nav = nav.downgrade();
        back.connect_clicked(move |_| {
            if let Some(nav) = nav.upgrade() {
                nav.pop();
            }
        });
    }
    let title_label = gtk4::Label::builder()
        .label(title)
        .css_classes(["heading"])
        .halign(gtk4::Align::Start)
        .valign(gtk4::Align::Center)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .build();
    let count_label = gtk4::Label::builder()
        .label(count)
        .css_classes(["dimmed", "caption"])
        .valign(gtk4::Align::Center)
        .visible(!count.is_empty())
        .build();
    header.append(&back);
    header.append(&title_label);
    header.append(&count_label);
    if let Some(trailing) = trailing {
        header.append(trailing);
    }
    (header, count_label)
}

/// Open `path` with the system's default application for its file type.
fn open_with_default_app(path: &std::path::Path, toasts: &adw::ToastOverlay) {
    let launcher = gtk4::FileLauncher::new(Some(&gio::File::for_path(path)));
    let t = toasts.clone();
    let what = path.to_string_lossy().into_owned();
    glib::spawn_future_local(async move {
        if let Err(e) = launcher.launch_future(None::<&gtk4::Window>).await {
            let error = e.to_string();
            let message = gettext("Could not open {what} with its default application: {e}");
            let message =
                crate::ui_util::format_template(&message, &[("what", &what), ("e", &error)]);
            t.add_toast(crate::ui_util::plain_toast(&message));
        }
    });
}

/// Launch `path` with its default handler (`reveal` shows the containing
/// folder with the file selected instead).
pub fn launch_path(path: &std::path::Path, toasts: &adw::ToastOverlay, reveal: bool) {
    let launcher = gtk4::FileLauncher::new(Some(&gio::File::for_path(path)));
    let t = toasts.clone();
    let what = path.to_string_lossy().into_owned();
    glib::spawn_future_local(async move {
        let res = if reveal {
            launcher
                .open_containing_folder_future(None::<&gtk4::Window>)
                .await
        } else {
            launcher.launch_future(None::<&gtk4::Window>).await
        };
        if let Err(e) = res {
            let verb = if reveal {
                gettext("show")
            } else {
                gettext("open")
            };
            let error = e.to_string();
            let message = gettext("Could not {verb} {what} in the file manager: {e}");
            let message = crate::ui_util::format_template(
                &message,
                &[("verb", &verb), ("what", &what), ("e", &error)],
            );
            t.add_toast(crate::ui_util::plain_toast(&message));
        }
    });
}

struct RowWidgets {
    media_icon: gtk4::Image,
    detail: gtk4::Label,
    progress: gtk4::ProgressBar,
    spinner: adw::Spinner,
    toggle_btn: gtk4::Button,
    stop_btn: gtk4::Button,
    queue_btn: gtk4::Button,
    retry_btn: gtk4::Button,
    reveal_btn: gtk4::Button,
    delete_btn: gtk4::Button,
    remove_btn: gtk4::Button,
    map_revealer: gtk4::Revealer,
    blocks: gtk4::DrawingArea,
    expanded: Rc<Cell<bool>>,
}

/// Whether deferring `item` could hand its slot to another queued row —
/// with nobody waiting the button would just restart the same download.
fn another_queued(manager: &DownloadManager, item: &crate::download::DownloadItem) -> bool {
    let n = manager.queued_count();
    n > 1 || (n == 1 && item.status() != DownloadStatus::Queued)
}

/// Whether a row's bar is indeterminate (active with no fraction to fill).
/// Pure for tests — the only pulse logic allowed in build_row's tick.
pub(crate) fn should_pulse(status: DownloadStatus, is_live: bool, progress: f64) -> bool {
    status == DownloadStatus::Downloading && (is_live || progress <= 0.0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProgressAccessibility {
    label: String,
    value_text: Option<String>,
}

fn progress_accessibility(
    status: DownloadStatus,
    is_live: bool,
    progress: f64,
) -> ProgressAccessibility {
    let indeterminate_label = if status == DownloadStatus::Downloading && is_live {
        Some(gettext("Live recording"))
    } else if status == DownloadStatus::Downloading && progress <= 0.0 {
        Some(gettext("Download progress"))
    } else {
        None
    };

    if let Some(label) = indeterminate_label {
        ProgressAccessibility {
            label,
            value_text: Some(gettext("In progress")),
        }
    } else {
        ProgressAccessibility {
            label: format!(
                "{}: {}%",
                gettext("Download progress"),
                (progress.clamp(0.0, 1.0) * 100.0).round() as i32
            ),
            value_text: None,
        }
    }
}

fn update_progress_bar(
    progress: &gtk4::ProgressBar,
    status: DownloadStatus,
    is_live: bool,
    fraction: f64,
) {
    if !should_pulse(status, is_live, fraction) {
        progress.set_fraction(fraction);
    }

    let accessibility = progress_accessibility(status, is_live, fraction);
    progress.update_property(&[gtk4::accessible::Property::Label(&accessibility.label)]);
    if let Some(value_text) = accessibility.value_text.as_deref() {
        progress.update_property(&[gtk4::accessible::Property::ValueText(value_text)]);
    } else {
        progress.reset_property(gtk4::AccessibleProperty::ValueText);
    }
}

fn should_show_spinner(status: DownloadStatus, is_live: bool, progress: f64) -> bool {
    status == DownloadStatus::Downloading && !should_pulse(status, is_live, progress)
}

#[cfg(test)]
mod progress_feedback_tests {
    use super::*;

    #[test]
    fn live_rows_expose_a_textual_accessibility_value_instead_of_zero_percent() {
        for accessibility in [
            progress_accessibility(DownloadStatus::Downloading, true, 0.0),
            progress_accessibility(DownloadStatus::Downloading, true, 0.42),
        ] {
            assert_eq!(accessibility.label, "Live recording");
            assert_eq!(accessibility.value_text.as_deref(), Some("In progress"));
        }
    }

    #[test]
    fn live_rows_hide_the_duplicate_spinner_when_the_bar_is_indeterminate() {
        assert!(!should_show_spinner(DownloadStatus::Downloading, true, 0.0));
        assert!(!should_show_spinner(
            DownloadStatus::Downloading,
            true,
            0.42
        ));
    }

    #[test]
    fn unknown_total_rows_expose_a_textual_accessibility_value_instead_of_zero_percent() {
        let accessibility = progress_accessibility(DownloadStatus::Downloading, false, 0.0);
        assert_eq!(accessibility.label, "Download progress");
        assert_eq!(accessibility.value_text.as_deref(), Some("In progress"));
        assert!(!should_show_spinner(
            DownloadStatus::Downloading,
            false,
            0.0
        ));
    }

    #[test]
    fn paused_rows_do_not_announce_active_indeterminate_progress() {
        let accessibility = progress_accessibility(DownloadStatus::Paused, false, 0.0);
        assert_eq!(accessibility.label, "Download progress: 0%");
        assert_eq!(accessibility.value_text, None);
        assert!(!should_show_spinner(DownloadStatus::Paused, false, 0.0));
    }

    #[test]
    fn measured_rows_keep_their_numeric_percentage_and_spinner() {
        let accessibility = progress_accessibility(DownloadStatus::Downloading, false, 0.42);
        assert_eq!(accessibility.label, "Download progress: 42%");
        assert_eq!(accessibility.value_text, None);
        assert!(should_show_spinner(
            DownloadStatus::Downloading,
            false,
            0.42
        ));
    }

    #[test]
    fn completed_live_rows_restore_the_numeric_completion_value() {
        let accessibility = progress_accessibility(DownloadStatus::Done, true, 1.0);
        assert_eq!(accessibility.label, "Download progress: 100%");
        assert_eq!(accessibility.value_text, None);
        assert!(!should_show_spinner(DownloadStatus::Done, true, 1.0));
    }

    #[test]
    fn collection_file_rows_use_indeterminate_activity_without_a_file_percentage() {
        assert!(collection_file_progress_should_pulse(
            DownloadStatus::Downloading,
            0.0
        ));
        assert!(!collection_file_progress_should_pulse(
            DownloadStatus::Downloading,
            0.25
        ));
        assert!(!collection_file_progress_should_pulse(
            DownloadStatus::Paused,
            0.0
        ));
        assert_eq!(
            collection_file_progress_tick(DownloadStatus::Downloading, 0.0),
            PulseTick::Pulse
        );
        assert_eq!(
            collection_file_progress_tick(DownloadStatus::Paused, 0.0),
            PulseTick::Idle
        );
        assert_eq!(
            collection_file_progress_tick(DownloadStatus::Done, 0.0),
            PulseTick::Stop
        );
    }
}

/// Whether the row's media icon takes the error tint: red is reserved for
/// failure, so every other status — live capture included — stays neutral.
/// Pure for tests.
pub(crate) fn media_icon_failed(status: DownloadStatus) -> bool {
    status == DownloadStatus::Failed
}

/// What the row's wall-clock pulse tick does with this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PulseTick {
    /// Advance the indeterminate bar.
    Pulse,
    /// Nothing to animate, but the row can still reach an active state.
    Idle,
    /// The row can never animate again: stop the timer.
    Stop,
}

/// Shared cadence for every indeterminate progress bar.
const INDETERMINATE_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(120);

/// One pulse tick's decision. `Stop` is reserved for `Done`, the only status
/// no command moves back to an active one: `retry` revives Failed and
/// Cancelled by mutating the same item, so stopping there would freeze a
/// retried row's bar. Pure for tests.
pub(crate) fn pulse_tick(status: DownloadStatus, is_live: bool, progress: f64) -> PulseTick {
    if status == DownloadStatus::Done {
        return PulseTick::Stop;
    }
    if should_pulse(status, is_live, progress) {
        PulseTick::Pulse
    } else {
        PulseTick::Idle
    }
}

/// Which of the two meanings the row's stop button currently carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopCopy {
    /// A normal download: stopping it discards the bytes.
    Cancel,
    /// A live capture: finishing it saves the recording.
    FinishRecording,
}

/// Which of the two meanings the row's stop button currently carries:
/// cancelling discards the bytes, finishing a live capture saves the recording,
/// so the copy follows the row's state. Pure and testable, but the wording
/// stays here: `xgettext` only extracts literal `gettext("…")` arguments, so
/// returning strings would put every label out of reach of translators.
pub(crate) fn stop_copy(is_live: bool) -> StopCopy {
    if is_live {
        StopCopy::FinishRecording
    } else {
        StopCopy::Cancel
    }
}

/// Which glyph the row's stop button wears: a live capture finishes a
/// recording, so it uses the media stop square rather than the cancel glyph.
pub(crate) fn stop_icon(is_live: bool) -> &'static str {
    if is_live {
        "media-playback-stop-symbolic"
    } else {
        "process-stop-symbolic"
    }
}

/// What a download row is, for its leading icon: media identity, not state.
/// State already shows in the status label, spinner, progress bar and action
/// buttons; the icon is fixed when the row is built and refreshes only for
/// failure, where red is the reserved signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowMedia {
    /// Live capture.
    Live,
    /// Audio-only video download.
    Audio,
    /// Magnet link or .torrent file (peer-shared, hence the shared emblem).
    Torrent,
    /// Ordinary video page.
    Video,
    /// Image gallery via gallery-dl.
    Gallery,
    /// Direct image download (gif, png, jpg, …).
    Image,
    /// Direct video file download (mp4, webm, mkv, …).
    VideoFile,
    /// Direct audio file download (mp3, ogg, flac, …).
    AudioFile,
    /// Document download (pdf, …).
    Document,
    /// Archive download (zip, tar, 7z, …).
    Archive,
    /// Installable package (flatpak, deb, rpm, appimage, apk, …).
    Package,
    /// Executable or installer (exe, msi, dmg, pkg).
    Executable,
    /// Disc image (iso, img).
    DiskImage,
    /// Plain text-like data (txt, json, srt, md, xml, yaml, csv, log, …).
    Text,
    /// E-book (epub, mobi, azw3).
    Ebook,
    /// Plain direct file of unknown type.
    File,
}

impl RowMedia {
    /// Symbolic icon name; every name verified against the Adwaita theme so a
    /// row can never render a broken-image icon. HIG minimal: geometric
    /// device icons over detailed MIME-type glyphs.
    pub(crate) fn icon_name(self) -> &'static str {
        match self {
            RowMedia::Live => "media-record-symbolic",
            RowMedia::Audio => "audio-headphones-symbolic",
            RowMedia::Torrent => "network-workgroup-symbolic",
            RowMedia::Video => "video-display-symbolic",
            RowMedia::Gallery => "folder-pictures-symbolic",
            RowMedia::Image => "image-x-generic-symbolic",
            RowMedia::VideoFile => "video-x-generic-symbolic",
            RowMedia::AudioFile => "audio-x-generic-symbolic",
            RowMedia::Document => "x-office-document-symbolic",
            RowMedia::Archive => "package-x-generic-symbolic",
            RowMedia::Package => "package-x-generic-symbolic",
            RowMedia::Executable => "application-x-executable-symbolic",
            RowMedia::DiskImage => "media-optical-symbolic",
            RowMedia::Text => "text-x-generic-symbolic",
            RowMedia::Ebook => "x-office-document-symbolic",
            RowMedia::File => "text-x-generic-symbolic",
        }
    }
}

/// Classify a plain file by extension. Case-insensitive; unknown → None.
fn file_media_for_extension(filename: &str) -> Option<RowMedia> {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        // Images
        "gif" | "png" | "jpg" | "jpeg" | "webp" | "svg" | "bmp" | "ico" | "tiff" | "tif"
        | "avif" | "heic" | "heif" => Some(RowMedia::Image),
        // Video files
        "mp4" | "webm" | "mkv" | "avi" | "mov" | "m4v" | "ogv" | "wmv" | "flv" | "3gp" => {
            Some(RowMedia::VideoFile)
        }
        // Audio files
        "mp3" | "ogg" | "oga" | "flac" | "wav" | "m4a" | "opus" | "aac" | "wma" | "aiff" => {
            Some(RowMedia::AudioFile)
        }
        // Documents
        "pdf" | "djvu" | "xps" => Some(RowMedia::Document),
        // E-books
        "epub" | "mobi" | "azw3" => Some(RowMedia::Ebook),
        // Archives
        "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "tgz" | "tbz2" | "txz" => {
            Some(RowMedia::Archive)
        }
        // Installable packages
        "flatpak" | "appimage" | "deb" | "rpm" | "apk" => Some(RowMedia::Package),
        // Executables and installers
        "exe" | "msi" | "dmg" | "pkg" => Some(RowMedia::Executable),
        // Disc images
        "iso" | "img" => Some(RowMedia::DiskImage),
        // Plain text-like data
        "txt" | "json" | "srt" | "md" | "xml" | "yaml" | "yml" | "csv" | "log" => {
            Some(RowMedia::Text)
        }
        _ => None,
    }
}

/// Classify a supported response MIME type. Generic and unknown types defer to
/// filename extensions, which may be more precise than the server header.
fn file_media_for_mime_type(mime_type: &str) -> Option<RowMedia> {
    if mime_type.len() > 127 {
        return None;
    }
    let mime_type = mime_type.split(';').next()?.trim().to_ascii_lowercase();
    let (top_level, subtype) = mime_type.split_once('/')?;
    if top_level.is_empty() || subtype.is_empty() {
        return None;
    }
    match top_level {
        "image" => Some(RowMedia::Image),
        "video" => Some(RowMedia::VideoFile),
        "audio" => Some(RowMedia::AudioFile),
        "text" => Some(RowMedia::Text),
        _ => match mime_type.as_str() {
            "application/pdf" | "application/x-djvu" | "application/vnd.ms-xpsdocument" => {
                Some(RowMedia::Document)
            }
            "application/epub+zip"
            | "application/x-mobipocket-ebook"
            | "application/vnd.amazon.ebook" => Some(RowMedia::Ebook),
            "application/x-msdownload" | "application/x-msi" => Some(RowMedia::Executable),
            "application/json" | "application/xml" | "application/yaml" | "application/x-yaml" => {
                Some(RowMedia::Text)
            }
            "application/zip"
            | "application/x-tar"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-bzip2"
            | "application/x-xz"
            | "application/x-7z-compressed"
            | "application/vnd.rar"
            | "application/x-rar-compressed" => Some(RowMedia::Archive),
            _ => None,
        },
    }
}

/// Classify a queue row from its source role, response MIME type, and filename.
/// This helper is pure for unit tests; `build_row` owns GTK and gettext.
pub(crate) fn row_media_with_mime_type(
    live: bool,
    audio_only: bool,
    torrent: bool,
    page: bool,
    gallery: bool,
    filename: &str,
    mime_type: &str,
) -> RowMedia {
    if gallery {
        RowMedia::Gallery
    } else if live {
        RowMedia::Live
    } else if audio_only {
        RowMedia::Audio
    } else if torrent {
        RowMedia::Torrent
    } else if page {
        RowMedia::Video
    } else {
        file_media_for_mime_type(mime_type)
            .or_else(|| file_media_for_extension(filename))
            .unwrap_or(RowMedia::File)
    }
}

/// Extension-only wrapper used by tests that exercise filename classification.
#[cfg(test)]
pub(crate) fn row_media(
    live: bool,
    audio_only: bool,
    torrent: bool,
    page: bool,
    gallery: bool,
    filename: &str,
) -> RowMedia {
    row_media_with_mime_type(live, audio_only, torrent, page, gallery, filename, "")
}

/// Resolve a queue row's media identity from manager roles and persisted MIME metadata.
fn row_media_for_item(
    item: &crate::download::DownloadItem,
    manager: &crate::download::DownloadManager,
) -> RowMedia {
    let source = manager.video_source(item.id());
    row_media_with_mime_type(
        manager.is_live_video(item.id())
            || matches!(
                source,
                Some(crate::media_types::VideoSource::Page { is_live: true, .. })
            ),
        matches!(
            source,
            Some(
                crate::media_types::VideoSource::Page {
                    audio_only: true,
                    ..
                } | crate::media_types::VideoSource::Playlist {
                    audio_only: true,
                    ..
                }
            )
        ),
        crate::torrent::is_torrent(&item.url()),
        matches!(
            source,
            Some(
                crate::media_types::VideoSource::Page { .. }
                    | crate::media_types::VideoSource::Manifest { .. }
                    | crate::media_types::VideoSource::Playlist { .. }
            )
        ),
        item.is_gallery(),
        &item.filename(),
        &item.media_mime_type(),
    )
}

/// Status label for a row: scheduled downloads show their start time
/// ("Scheduled for 14:30"), everything else uses the status label.
pub(crate) fn row_status_label(item: &crate::download_row::DownloadItem) -> String {
    if item.status() == DownloadStatus::Scheduled {
        let ts = item.scheduled_at();
        if ts > 0
            && let Ok(dt) = glib::DateTime::from_unix_local(ts)
        {
            // Same-day: "14:30". Otherwise: "Sep 30, 14:30".
            let now = glib::DateTime::now_local().ok();
            let same_day = now
                .as_ref()
                .map(|n| {
                    n.year() == dt.year()
                        && n.month() == dt.month()
                        && n.day_of_month() == dt.day_of_month()
                })
                .unwrap_or(false);
            let fmt = if same_day { "%H:%M" } else { "%b %d, %H:%M" };
            if let Ok(time) = dt.format(fmt) {
                return gettext("Scheduled for {time}").replace("{time}", &time);
            }
        }
    }
    item.status().label()
}

/// Set a row button's icon, tooltip, and screen-reader label from one verb so
/// the accessible name can't drift off the visual one.
fn set_toggle_verb(btn: &gtk4::Button, icon: &str, tip: &str) {
    btn.set_icon_name(icon);
    btn.set_tooltip_text(Some(tip));
    btn.update_property(&[gtk4::accessible::Property::Label(tip)]);
}

fn refresh_row(
    item: &crate::download::DownloadItem,
    w: &RowWidgets,
    defer_available: bool,
    is_live: bool,
    can_pause_live: bool,
    can_finish_live: bool,
    is_manifest_download: bool,
) {
    let frac = item.progress().clamp(0.0, 1.0);
    // Seeding is active for controls and queue ownership, but no longer
    // animates the download spinner: the transfer is already complete.
    let active = item.status() == DownloadStatus::Downloading;
    // Live captures and unknown totals have no fillable fraction.
    update_progress_bar(&w.progress, item.status(), is_live, frac);
    w.spinner
        .set_visible(should_show_spinner(item.status(), is_live, frac));
    w.detail.set_text(&item.detail());
    // Red is the failure signal and nothing else: tint the identity icon
    // while failed, back to neutral on retry or any other state.
    if media_icon_failed(item.status()) {
        w.media_icon.add_css_class("error");
    } else {
        w.media_icon.remove_css_class("error");
    }
    let running = matches!(
        item.status(),
        DownloadStatus::Queued
            | DownloadStatus::Downloading
            | DownloadStatus::Seeding
            | DownloadStatus::Paused
    );
    // Native manifest live captures can pause at committed segment boundaries.
    // Other live extractors retain their finish-only behavior.
    let live_capturing = active && is_live;
    let done = item.status() == DownloadStatus::Done;
    let manifest_download = is_manifest_download && !done;
    w.toggle_btn
        .set_visible(running && (!live_capturing || can_pause_live));
    w.stop_btn
        .set_visible(running && !(manifest_download && item.status() == DownloadStatus::Paused));
    w.stop_btn.set_sensitive(!live_capturing || can_finish_live);
    // Header caps for the tooltip, sentence case for the spoken a11y name.
    let (stop_tip, stop_a11y) = match stop_copy(live_capturing) {
        StopCopy::Cancel => (gettext("Cancel"), gettext("Cancel")),
        StopCopy::FinishRecording => (gettext("Finish Recording"), gettext("Finish recording")),
    };
    w.stop_btn.set_tooltip_text(Some(&stop_tip));
    w.stop_btn
        .update_property(&[gtk4::accessible::Property::Label(&stop_a11y)]);
    // A live capture finishes a recording: use the media stop glyph, not cancel.
    w.stop_btn.set_icon_name(stop_icon(live_capturing));
    // Deferring only helps while another row waits for the slot.
    w.queue_btn.set_visible(
        defer_available
            && !live_capturing
            && matches!(
                item.status(),
                DownloadStatus::Downloading | DownloadStatus::Seeding | DownloadStatus::Paused
            ),
    );
    // Single failures get their own button; bulk retry lives in the menu.
    w.retry_btn.set_visible(matches!(
        item.status(),
        DownloadStatus::Failed | DownloadStatus::Cancelled
    ));
    w.reveal_btn.set_visible(done);
    w.delete_btn
        .set_visible(done || live_capturing || manifest_download);
    let delete_tip = if live_capturing {
        gettext("Delete Recording")
    } else if manifest_download {
        gettext("Delete Download")
    } else {
        gettext("Move to Trash")
    };
    w.delete_btn.set_tooltip_text(Some(&delete_tip));
    w.delete_btn
        .update_property(&[gtk4::accessible::Property::Label(&delete_tip)]);
    w.remove_btn
        .set_visible(!live_capturing && !manifest_download);
    let (icon, tip) = if item.status() == DownloadStatus::Paused {
        ("media-playback-start-symbolic", gettext("Resume"))
    } else {
        ("media-playback-pause-symbolic", gettext("Pause"))
    };
    set_toggle_verb(&w.toggle_btn, icon, &tip);

    // Block map only while pieces are landing; other states collapse it.
    let expandable = matches!(
        item.status(),
        DownloadStatus::Downloading | DownloadStatus::Paused
    );
    if !expandable {
        w.expanded.set(false);
    }
    w.map_revealer
        .set_reveal_child(w.expanded.get() && expandable);
    if w.map_revealer.reveals_child() {
        w.blocks.queue_draw();
    }
}

/// Weak refs to one row's refreshable widgets. Named over a positional tuple,
/// which would silently accept a swapped pair of identical types.
#[derive(Clone)]
struct RowWeaks {
    media_icon: glib::WeakRef<gtk4::Widget>,
    detail: glib::WeakRef<gtk4::Widget>,
    progress: glib::WeakRef<gtk4::Widget>,
    spinner: glib::WeakRef<gtk4::Widget>,
    toggle_btn: glib::WeakRef<gtk4::Widget>,
    stop_btn: glib::WeakRef<gtk4::Widget>,
    queue_btn: glib::WeakRef<gtk4::Widget>,
    retry_btn: glib::WeakRef<gtk4::Widget>,
    reveal_btn: glib::WeakRef<gtk4::Widget>,
    delete_btn: glib::WeakRef<gtk4::Widget>,
    remove_btn: glib::WeakRef<gtk4::Widget>,
    map_revealer: glib::WeakRef<gtk4::Widget>,
    blocks: glib::WeakRef<gtk4::Widget>,
    status: glib::WeakRef<gtk4::Widget>,
    name: glib::WeakRef<gtk4::Widget>,
}

/// Strongly-held row widgets for one refresh tick.
struct LiveRow {
    status: gtk4::Label,
    name: gtk4::Label,
    widgets: RowWidgets,
}

/// Upgrade a row's weak refs to strong typed widgets. `None` when widgets are
/// gone (row destroyed) or mistyped (warns here, never panics).
fn upgrade_row(weaks: &RowWeaks, expanded: &Rc<Cell<bool>>) -> Option<LiveRow> {
    let RowWeaks {
        media_icon: w_media,
        detail: w_detail,
        progress: w_prog,
        spinner: w_spin,
        toggle_btn: w_tog,
        stop_btn: w_stop,
        queue_btn: w_queue,
        retry_btn: w_retry,
        reveal_btn: w_reveal,
        delete_btn: w_del,
        remove_btn: w_remove,
        map_revealer: w_rev,
        blocks: w_map,
        status: w_status,
        name: w_name,
    } = weaks;
    let (
        Some(media_w),
        Some(detail_w),
        Some(progress_w),
        Some(spinner_w),
        Some(tog_w),
        Some(stop_w),
        Some(queue_w),
        Some(retry_w),
        Some(reveal_w),
        Some(del_w),
        Some(remove_w),
        Some(rev_w),
        Some(map_w),
        Some(status_w),
        Some(name_w),
    ) = (
        w_media.upgrade(),
        w_detail.upgrade(),
        w_prog.upgrade(),
        w_spin.upgrade(),
        w_tog.upgrade(),
        w_stop.upgrade(),
        w_queue.upgrade(),
        w_retry.upgrade(),
        w_reveal.upgrade(),
        w_del.upgrade(),
        w_remove.upgrade(),
        w_rev.upgrade(),
        w_map.upgrade(),
        w_status.upgrade(),
        w_name.upgrade(),
    )
    else {
        return None;
    };
    let (
        Ok(status),
        Ok(name),
        Ok(media_icon),
        Ok(detail),
        Ok(progress),
        Ok(spinner),
        Ok(toggle),
        Ok(stop),
        Ok(queue),
        Ok(retry),
        Ok(reveal),
        Ok(delete),
        Ok(remove),
        Ok(map),
        Ok(blocks),
    ) = (
        status_w.downcast::<gtk4::Label>(),
        name_w.downcast::<gtk4::Label>(),
        media_w.downcast::<gtk4::Image>(),
        detail_w.downcast::<gtk4::Label>(),
        progress_w.downcast::<gtk4::ProgressBar>(),
        spinner_w.downcast::<adw::Spinner>(),
        tog_w.downcast::<gtk4::Button>(),
        stop_w.downcast::<gtk4::Button>(),
        queue_w.downcast::<gtk4::Button>(),
        retry_w.downcast::<gtk4::Button>(),
        reveal_w.downcast::<gtk4::Button>(),
        del_w.downcast::<gtk4::Button>(),
        remove_w.downcast::<gtk4::Button>(),
        rev_w.downcast::<gtk4::Revealer>(),
        map_w.downcast::<gtk4::DrawingArea>(),
    )
    else {
        tracing::warn!("Grab: unexpected row widget types; skipping row refresh");
        return None;
    };
    Some(LiveRow {
        status,
        name,
        widgets: RowWidgets {
            media_icon,
            detail,
            progress,
            spinner,
            toggle_btn: toggle,
            stop_btn: stop,
            queue_btn: queue,
            retry_btn: retry,
            reveal_btn: reveal,
            delete_btn: delete,
            remove_btn: remove,
            map_revealer: map,
            blocks,
            expanded: Rc::clone(expanded),
        },
    })
}

/// Pops up a details dialog when a download fails, using AdwAlertDialog:
/// heading + filename body, the log as extra-child, Copy with the suggested
/// appearance (Close is the default/Enter response). Returns the dialog so
/// callers can track it via WeakRef.
fn show_failure_dialog(
    parent: &gtk4::Widget,
    item: &crate::download::DownloadItem,
) -> adw::AlertDialog {
    let dialog = adw::AlertDialog::new(Some(&gettext("Download Failed")), Some(&item.filename()));

    let text = gtk4::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .build();
    // Show the full error log if available, otherwise the detail summary.
    let log = item.error_log();
    let display = if log.is_empty() { item.detail() } else { log };
    text.buffer().set_text(&display);
    let scrolled = gtk4::ScrolledWindow::builder()
        .min_content_height(240)
        .child(&text)
        .build();
    dialog.set_extra_child(Some(&scrolled));

    dialog.add_responses(&[("copy", &gettext("Copy")), ("close", &gettext("Close"))]);
    dialog.set_response_appearance("copy", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("close"));
    dialog.set_close_response("close");

    {
        let clipboard = parent.clipboard();
        dialog.connect_response(None, move |_dialog, response| {
            if response == "copy" {
                // Copy what is displayed, not the summary.
                clipboard.set_text(&display);
            }
        });
    }

    dialog.present(Some(parent));
    dialog
}

/// One playlist group in a status section. Child rows remain the existing
/// DownloadItem rows; only their parent row and group-level actions are new.
#[derive(Clone)]
pub(crate) struct DownloadGroupRow {
    pub(crate) row: adw::ExpanderRow,
    members: Rc<RefCell<Vec<u64>>>,
    progress: gtk4::ProgressBar,
    progress_pulse_active: Rc<Cell<bool>>,
    open_folder_btn: gtk4::Button,
    trash_btn: gtk4::Button,
    remove_btn: gtk4::Button,
}

/// Move a collection to Trash only after its owning download has finished.
fn collection_trash_available(owner: &DownloadItem) -> bool {
    owner.is_collection_parent() && owner.status() == DownloadStatus::Done
}

/// Return the owner's aggregate fraction when its collection has a known file count.
fn collection_progress_fraction(owner: &DownloadItem) -> Option<f64> {
    (owner.gallery_file_count() > 0).then(|| owner.progress().clamp(0.0, 1.0))
}

/// Unknown collection totals still need a visible progress indicator while downloading.
fn collection_progress_is_indeterminate(owner: &DownloadItem) -> bool {
    owner.is_collection_parent()
        && owner.gallery_file_count() == 0
        && owner.status() == DownloadStatus::Downloading
}

fn collection_file_progress_should_pulse(status: DownloadStatus, progress: f64) -> bool {
    should_pulse(status, false, progress)
}

fn collection_file_progress_tick(status: DownloadStatus, progress: f64) -> PulseTick {
    pulse_tick(status, false, progress)
}

/// Keep collection-header pulsing on the same timer cadence as download rows.
/// Only Done is terminal; paused, failed and cancelled collections can be retried.
fn collection_progress_pulse_tick(owner: &DownloadItem) -> PulseTick {
    if owner.status() == DownloadStatus::Done {
        PulseTick::Stop
    } else if collection_progress_is_indeterminate(owner) {
        PulseTick::Pulse
    } else {
        PulseTick::Idle
    }
}

/// Start a collection pulse only when no timer already owns the progress row.
fn activate_collection_pulse(active: &Cell<bool>) -> bool {
    !active.replace(true)
}

/// Release the timer's deduplication flag whenever the owner cannot pulse.
/// Idle is recoverable: the next update can create a fresh timer on retry.
fn collection_pulse_timer_control(tick: PulseTick, active: &Cell<bool>) -> glib::ControlFlow {
    match tick {
        PulseTick::Pulse => glib::ControlFlow::Continue,
        PulseTick::Idle | PulseTick::Stop => {
            active.set(false);
            glib::ControlFlow::Break
        }
    }
}

fn group_summary(items: &[DownloadItem]) -> String {
    if items.is_empty() {
        return String::new();
    }

    let mut parts = vec![ngettext_count("{n} item", "{n} items", items.len())];
    for (status, singular, plural) in [
        (
            DownloadStatus::Downloading,
            "{n} downloading",
            "{n} downloading",
        ),
        (DownloadStatus::Seeding, "{n} seeding", "{n} seeding"),
        (DownloadStatus::Paused, "{n} paused", "{n} paused"),
        (DownloadStatus::Queued, "{n} queued", "{n} queued"),
        (DownloadStatus::Scheduled, "{n} scheduled", "{n} scheduled"),
        (DownloadStatus::Failed, "{n} failed", "{n} failed"),
        (DownloadStatus::Cancelled, "{n} cancelled", "{n} cancelled"),
        (DownloadStatus::Done, "{n} finished", "{n} finished"),
    ] {
        let count = items.iter().filter(|item| item.status() == status).count();
        if count > 0 {
            parts.push(ngettext_count(singular, plural, count));
        }
    }
    parts.join(" · ")
}

pub(crate) fn build_download_group_row(
    title: &str,
    manager: &Rc<DownloadManager>,
    toasts: &Rc<adw::ToastOverlay>,
) -> DownloadGroupRow {
    let row = adw::ExpanderRow::new();
    // Playlist titles come from remote pages; do not interpret them as Pango markup.
    row.set_use_markup(false);
    row.set_title(title);
    row.set_expanded(false);

    let members = Rc::new(RefCell::new(Vec::new()));
    let progress = gtk4::ProgressBar::new();
    progress.set_show_text(false);
    progress.set_size_request(112, -1);
    progress.set_hexpand(false);
    progress.set_halign(gtk4::Align::Fill);
    progress.set_valign(gtk4::Align::Center);
    progress.set_visible(false);
    let progress_pulse_active = Rc::new(Cell::new(false));
    progress.update_property(&[gtk4::accessible::Property::Label(&gettext(
        "Collection progress",
    ))]);
    // Keep the aggregate bar compact between the title and the collection
    // actions in both expansion states; expanding must not resize the header.
    let open_folder_btn = icon_button("folder-open-symbolic", &gettext("Open Collection Folder"));
    {
        let ids = Rc::clone(&members);
        let manager = Rc::clone(manager);
        let toasts = Rc::clone(toasts);
        open_folder_btn.connect_clicked(move |_| {
            let ids = ids.borrow().clone();
            let mut directories = ids
                .iter()
                .filter_map(|id| manager.find(*id).map(|item| item.dest_dir()));
            let Some(directory) = directories.next() else {
                return;
            };
            if directories.any(|candidate| candidate != directory) {
                toasts.add_toast(crate::ui_util::plain_toast(&gettext(
                    "This collection uses more than one destination folder",
                )));
                return;
            }
            launch_path(std::path::Path::new(&directory), &toasts, false);
        });
    }

    let remove_btn = icon_button("list-remove-symbolic", &gettext("Remove from List"));
    let trash_btn = icon_button("user-trash-symbolic", &gettext("Move to Trash"));
    trash_btn.add_css_class("destructive-action");
    {
        let ids = Rc::clone(&members);
        let manager = Rc::clone(manager);
        let toasts = Rc::clone(toasts);
        let trash_btn_weak = trash_btn.downgrade();
        let open_folder_btn_weak = open_folder_btn.downgrade();
        let remove_btn_weak = remove_btn.downgrade();
        trash_btn.connect_clicked(move |_| {
            let ids = ids.borrow().clone();
            let owner_id = ids
                .iter()
                .find_map(|id| manager.find(*id).and_then(|item| item.group()))
                .map(|group| group.id())
                .filter(|id| {
                    manager
                        .find(*id)
                        .is_some_and(|owner| collection_trash_available(&owner))
                });
            let Some(owner_id) = owner_id else {
                return;
            };
            let guard = match manager.begin_trash(owner_id) {
                Ok(guard) => guard,
                Err(error) => {
                    toasts.add_toast(crate::ui_util::plain_toast(&error));
                    return;
                }
            };

            if let Some(button) = trash_btn_weak.upgrade() {
                button.set_sensitive(false);
            }
            if let Some(button) = open_folder_btn_weak.upgrade() {
                button.set_sensitive(false);
            }
            if let Some(button) = remove_btn_weak.upgrade() {
                button.set_sensitive(false);
            }
            let manager = Rc::clone(&manager);
            let toasts = Rc::clone(&toasts);
            glib::spawn_future_local(async move {
                match manager.delete_download_with_guard(owner_id, guard).await {
                    Ok(()) => {
                        toasts.add_toast(crate::ui_util::plain_toast(&gettext("Moved to Trash")));
                    }
                    Err(error) => {
                        // Releasing the operation lease refreshes the collection
                        // header and re-enables actions whose state is still valid.
                        toasts.add_toast(crate::ui_util::plain_toast(&error));
                    }
                }
            });
        });
    }

    {
        let ids = Rc::clone(&members);
        let manager = Rc::clone(manager);
        let toasts = Rc::clone(toasts);
        remove_btn.connect_clicked(move |_| {
            let ids = ids.borrow().clone();
            // Collection child rows are projections of one process owner.
            // Remove and Undo the owner as one job; child rows are reconstructed
            // from its persisted state after Undo.
            let collection_owner_id = ids
                .iter()
                .find_map(|id| manager.find(*id).and_then(|item| item.group()))
                .map(|group| group.id())
                .filter(|id| {
                    manager
                        .find(*id)
                        .is_some_and(|item| item.is_collection_parent())
                });
            let removal_ids =
                collection_owner_id.map_or_else(|| ids.clone(), |owner_id| vec![owner_id]);
            if removal_ids.iter().any(|id| manager.is_trash_blocked(*id)) {
                return;
            }
            let snapshots = removal_ids
                .iter()
                .filter_map(|id| {
                    let item = manager.find(*id)?;
                    Some(RemovedSnapshot::capture(&manager, &item))
                })
                .collect::<Vec<_>>();
            if snapshots.is_empty() {
                return;
            }

            let count = ids.len();
            let removed = manager.remove_many(&removal_ids);
            if removed == 0 {
                return;
            }

            let toast = crate::ui_util::plain_toast(&ngettext_count(
                "Removed {n} item",
                "Removed {n} items",
                count,
            ));
            toast.set_button_label(Some(&gettext("Undo")));
            let manager = Rc::clone(&manager);
            let undo_toasts = Rc::clone(&toasts);
            toast.connect_button_clicked(move |_| {
                let snapshots = snapshots.clone();
                let manager = Rc::clone(&manager);
                let toasts = Rc::clone(&undo_toasts);
                glib::spawn_future_local(async move {
                    if let Err(error) = manager.unremove_many_async(snapshots).await {
                        toasts.add_toast(crate::ui_util::plain_toast(&error));
                    }
                });
            });
            toasts.add_toast(toast);
        });
    }

    row.add_suffix(&progress);
    row.add_suffix(&open_folder_btn);
    row.add_suffix(&trash_btn);
    row.add_suffix(&remove_btn);

    DownloadGroupRow {
        row,
        members,
        progress,
        progress_pulse_active,
        open_folder_btn,
        trash_btn,
        remove_btn,
    }
}

impl DownloadGroupRow {
    fn start_indeterminate_pulse(&self, owner: &DownloadItem) {
        if !activate_collection_pulse(&self.progress_pulse_active) {
            return;
        }

        let progress = self.progress.downgrade();
        let owner = owner.downgrade();
        let pulse_active = Rc::clone(&self.progress_pulse_active);
        glib::timeout_add_local(INDETERMINATE_PROGRESS_INTERVAL, move || {
            let (Some(progress), Some(owner)) = (progress.upgrade(), owner.upgrade()) else {
                pulse_active.set(false);
                return glib::ControlFlow::Break;
            };

            let tick = collection_progress_pulse_tick(&owner);
            if tick == PulseTick::Pulse {
                progress.pulse();
            }
            collection_pulse_timer_control(tick, &pulse_active)
        });
    }

    pub(crate) fn update(
        &self,
        section_items: &[DownloadItem],
        group_items: &[DownloadItem],
        manager: &DownloadManager,
    ) {
        *self.members.borrow_mut() = group_items.iter().map(DownloadItem::id).collect();

        let collection_owner = group_items
            .iter()
            .find(|item| item.is_collection_child())
            .and_then(DownloadItem::group)
            .and_then(|group| manager.find(group.id()))
            .filter(|owner| owner.is_collection_parent());
        // Before the collection's first file lands there are no rows to
        // summarize yet; the header says what the tool is doing instead.
        let subtitle = if group_items.is_empty()
            && collection_owner
                .as_ref()
                .is_some_and(|owner| owner.status() == DownloadStatus::Downloading)
        {
            gettext("Finding files…")
        } else {
            group_summary(section_items)
        };
        self.row.set_subtitle(&subtitle);
        if let Some(owner) = collection_owner.as_ref() {
            if let Some(fraction) = collection_progress_fraction(owner) {
                self.progress.set_fraction(fraction);
                self.progress
                    .reset_property(gtk4::AccessibleProperty::ValueText);
                self.progress.set_visible(true);
            } else if collection_progress_is_indeterminate(owner) {
                self.progress
                    .update_property(&[gtk4::accessible::Property::ValueText(&gettext(
                        "In progress",
                    ))]);
                self.start_indeterminate_pulse(owner);
                self.progress.set_visible(true);
            } else {
                self.progress
                    .reset_property(gtk4::AccessibleProperty::ValueText);
                self.progress.set_visible(false);
            }
        } else {
            self.progress
                .reset_property(gtk4::AccessibleProperty::ValueText);
            self.progress.set_visible(false);
        }

        let nonempty = !group_items.is_empty();
        let one_destination = group_items.first().is_some_and(|first| {
            let directory = first.dest_dir();
            group_items.iter().all(|item| item.dest_dir() == directory)
        });
        let trash_blocked = group_items
            .iter()
            .any(|item| manager.is_trash_blocked(item.id()));
        self.open_folder_btn.set_visible(one_destination);
        self.open_folder_btn
            .set_sensitive(one_destination && !trash_blocked);
        let collection_header = collection_owner.is_some();
        let trash_available = collection_owner
            .as_ref()
            .is_some_and(collection_trash_available);
        self.trash_btn.set_visible(collection_header);
        self.trash_btn
            .set_sensitive(trash_available && !trash_blocked);
        self.remove_btn.set_visible(nonempty);
        self.remove_btn.set_sensitive(nonempty && !trash_blocked);
    }
}

/// Pulse only while a collection file has no percentage; finite child rows
/// do not create idle timers in large collections.
fn start_collection_file_pulse(
    progress: &gtk4::ProgressBar,
    item: &DownloadItem,
    pulse_active: &Rc<Cell<bool>>,
) {
    if !collection_file_progress_should_pulse(item.status(), item.progress()) {
        return;
    }
    if !activate_collection_pulse(pulse_active) {
        return;
    }

    let progress = progress.downgrade();
    let item = item.downgrade();
    let pulse_active = Rc::clone(pulse_active);
    glib::timeout_add_local(INDETERMINATE_PROGRESS_INTERVAL, move || {
        let (Some(progress), Some(item)) = (progress.upgrade(), item.upgrade()) else {
            pulse_active.set(false);
            return glib::ControlFlow::Break;
        };

        let tick = collection_file_progress_tick(item.status(), item.progress());
        if tick == PulseTick::Pulse {
            progress.pulse();
        }
        collection_pulse_timer_control(tick, &pulse_active)
    });
}

/// A collection file is a read-only projection of one shared downloader
/// process. It intentionally has no per-file process controls: pause/cancel
/// semantics belong to the parent collection job.
fn build_collection_file_row(item: &crate::download::DownloadItem) -> gtk4::ListBoxRow {
    let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
    outer.set_margin_top(5);
    outer.set_margin_bottom(5);
    outer.set_margin_start(12);
    outer.set_margin_end(12);

    let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let name = gtk4::Label::builder()
        .label(item.filename())
        .halign(gtk4::Align::Start)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .build();
    let status = gtk4::Label::builder()
        .label(item.status().label())
        .css_classes(["dimmed", "caption"])
        .halign(gtk4::Align::End)
        .build();
    top.append(&name);
    top.append(&status);

    let progress = gtk4::ProgressBar::new();
    progress.set_show_text(false);
    let fraction = item.progress().clamp(0.0, 1.0);
    update_progress_bar(&progress, item.status(), false, fraction);
    let detail = gtk4::Label::builder()
        .label(item.detail())
        .halign(gtk4::Align::Start)
        .css_classes(["dimmed", "caption"])
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .build();

    outer.append(&top);
    outer.append(&progress);
    outer.append(&detail);
    let row = gtk4::ListBoxRow::new();
    row.set_child(Some(&outer));
    row.set_activatable(false);
    row.set_selectable(false);

    let name_weak = name.downgrade();
    let status_weak = status.downgrade();
    let progress_weak = progress.downgrade();
    let detail_weak = detail.downgrade();
    let progress_pulse_active = Rc::new(Cell::new(false));
    let pulse_active = Rc::clone(&progress_pulse_active);
    let refresh = move |item: &crate::download::DownloadItem| {
        if let Some(name) = name_weak.upgrade() {
            name.set_text(&item.filename());
        }
        if let Some(status) = status_weak.upgrade() {
            status.set_text(&item.status().label());
        }
        if let Some(progress) = progress_weak.upgrade() {
            let fraction = item.progress().clamp(0.0, 1.0);
            update_progress_bar(&progress, item.status(), false, fraction);
            start_collection_file_pulse(&progress, item, &pulse_active);
        }
        if let Some(detail) = detail_weak.upgrade() {
            detail.set_text(&item.detail());
        }
    };
    let r1 = refresh.clone();
    item.connect_progress_notify(move |item| r1(item));
    let r2 = refresh.clone();
    item.connect_status_notify(move |item| r2(item));
    let r3 = refresh.clone();
    item.connect_detail_notify(move |item| r3(item));
    item.connect_filename_notify(move |item| refresh(item));
    start_collection_file_pulse(&progress, item, &progress_pulse_active);
    row
}

pub(crate) fn build_row(
    item: &crate::download::DownloadItem,
    manager: &Rc<DownloadManager>,
    toasts: &Rc<adw::ToastOverlay>,
) -> gtk4::ListBoxRow {
    if item.is_collection_child() {
        return build_collection_file_row(item);
    }
    let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    outer.set_margin_top(12);
    outer.set_margin_bottom(12);
    outer.set_margin_start(12);
    outer.set_margin_end(12);

    let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);

    // MIME metadata covers opaque URLs without extensions; the filename
    // extension remains the fallback for generic server MIME types.
    let media = row_media_for_item(item, manager);
    let media_icon = gtk4::Image::builder()
        .icon_name(media.icon_name())
        .pixel_size(16)
        .valign(gtk4::Align::Center)
        .build();
    media_icon.update_property(&[gtk4::accessible::Property::Label(&match media {
        RowMedia::Live => gettext("Live recording"),
        RowMedia::Audio => gettext("Audio"),
        RowMedia::Torrent => gettext("Torrent"),
        RowMedia::Video => gettext("Video"),
        RowMedia::Gallery => gettext("Gallery"),
        RowMedia::Image => gettext("Image"),
        RowMedia::VideoFile => gettext("Video file"),
        RowMedia::AudioFile => gettext("Audio file"),
        RowMedia::Document => gettext("Document"),
        RowMedia::Archive => gettext("Archive"),
        RowMedia::Package => gettext("Package"),
        RowMedia::Executable => gettext("Application"),
        RowMedia::DiskImage => gettext("Disc image"),
        RowMedia::Text => gettext("Text file"),
        RowMedia::Ebook => gettext("E-book"),
        RowMedia::File => gettext("Download"),
    })]);

    let name = gtk4::Label::builder()
        .label(item.filename())
        .halign(gtk4::Align::Start)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .css_classes(["heading"])
        .build();
    let status = gtk4::Label::builder()
        .label(row_status_label(item))
        .css_classes(["dimmed", "caption"])
        .valign(gtk4::Align::Center)
        .build();
    let spinner = adw::Spinner::new();
    spinner.set_visible(false);

    let toggle_btn = icon_button("media-playback-pause-symbolic", &gettext("Pause"));
    let stop_btn = icon_button("process-stop-symbolic", &gettext("Cancel"));
    let queue_btn = icon_button("go-down-symbolic", &gettext("Queue for later"));
    let retry_btn = icon_button("view-refresh-symbolic", &gettext("Retry"));
    let reveal_btn = icon_button("folder-open-symbolic", &gettext("Show in Folder"));
    let delete_btn = icon_button("user-trash-symbolic", &gettext("Move to Trash"));
    // Deleting drops the file from disk: HIG destructive-action styling.
    delete_btn.add_css_class("destructive-action");
    let remove_btn = icon_button("list-remove-symbolic", &gettext("Remove from list"));

    top.append(&media_icon);
    top.append(&name);
    top.append(&status);
    top.append(&spinner);
    top.append(&toggle_btn);
    top.append(&stop_btn);
    top.append(&queue_btn);
    top.append(&retry_btn);
    top.append(&reveal_btn);
    top.append(&delete_btn);
    top.append(&remove_btn);

    let detail = gtk4::Label::builder()
        .label(item.detail())
        .halign(gtk4::Align::Start)
        .css_classes(["dimmed", "caption"])
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .build();
    let progress = gtk4::ProgressBar::new();
    progress.set_show_text(false);
    // Screen-reader label: the adjacent detail label is text, but the bar
    // itself needs a name; refresh_row keeps the percent current.
    progress.update_property(&[gtk4::accessible::Property::Label(&gettext(
        "Download progress",
    ))]);

    // Per-piece completion strip under the progress bar, revealed by clicking
    // the row; a DrawingArea (not hundreds of widgets) keeps thousands of
    // pieces cheap and `detail` stays the screen-reader path.
    let id = item.id();
    let expanded = Rc::new(Cell::new(false));
    let blocks = gtk4::DrawingArea::new();
    blocks.set_content_height(48);
    blocks.set_hexpand(true);
    blocks.update_property(&[gtk4::accessible::Property::Label(&gettext(
        "Downloaded blocks",
    ))]);
    {
        let m = Rc::clone(manager);
        blocks.set_draw_func(move |_area, cr, width, height| {
            let cells = aggregate(&m.piece_bitmap(id), BLOCK_CELLS);
            if cells.is_empty() {
                return;
            }
            // Accent for done, washed accent for pending: follows the theme.
            let accent = adw::StyleManager::default().accent_color().to_rgba();
            let (r, g, b) = (
                f64::from(accent.red()),
                f64::from(accent.green()),
                f64::from(accent.blue()),
            );
            let (cols, rows) = (64_usize, 4_usize);
            let (cw, ch) = (width as f64 / cols as f64, height as f64 / rows as f64);
            for (i, done) in cells.iter().enumerate().take(cols * rows) {
                let (col, row) = ((i % cols) as f64, (i / cols) as f64);
                cr.set_source_rgba(r, g, b, if *done { 1.0 } else { 0.18 });
                cr.rectangle(col * cw + 0.5, row * ch + 0.5, cw - 1.0, ch - 1.0);
                let _ = cr.fill();
            }
        });
    }
    let map_revealer = gtk4::Revealer::new();
    map_revealer.set_transition_type(gtk4::RevealerTransitionType::SlideDown);
    // HIG separation: a horizontal separator 6px from each neighbour, inside
    // the revealer so nothing shows while collapsed.
    let map_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    map_box.set_margin_top(6);
    map_box.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    map_box.append(&blocks);
    map_revealer.set_child(Some(&map_box));

    outer.append(&top);
    outer.append(&detail);
    outer.append(&progress);
    outer.append(&map_revealer);

    let row = gtk4::ListBoxRow::new();
    row.set_child(Some(&outer));

    // Right-click menu (rename only): a per-row action group keeps the global
    // menu untouched.
    let rename_menu = gio::Menu::new();
    rename_menu.append(Some(&gettext("Rename…")), Some("row.rename"));
    let pop = gtk4::PopoverMenu::from_model(Some(&rename_menu));
    pop.set_parent(&row);
    {
        let m = Rc::clone(manager);
        // Weak: the row owns this action group, so a strong row here is a
        // cycle that leaks the whole row for the process lifetime.
        let anchor = row.downgrade();
        let actions = gio::SimpleActionGroup::new();
        let act = gio::SimpleAction::new("rename", None);
        act.connect_activate(move |_, _| {
            let Some(anchor) = anchor.upgrade() else {
                return;
            };
            if let Some(it) = m.find(id) {
                show_rename_dialog(m.clone(), id, it.filename(), &anchor);
            }
        });
        actions.add_action(&act);
        row.insert_action_group("row", Some(&actions));
    }

    // Click the row body: single-click reveals the block map on live rows,
    // double-click opens a finished download. Clicks landing on a button
    // belong to the button: walk up from the pick target and ignore those.
    {
        let click = gtk4::GestureClick::new();
        let m = Rc::clone(manager);
        let t = Rc::clone(toasts);
        let rev = map_revealer.clone();
        let blk = blocks.clone();
        let exp = Rc::clone(&expanded);
        let pop_menu = pop.clone();
        click.connect_pressed(move |gesture, n_press, x, y| {
            if gesture.current_button() == gtk4::gdk::BUTTON_SECONDARY {
                pop_menu
                    .set_pointing_to(Some(&gtk4::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                pop_menu.popup();
                return;
            }
            let pick = gesture
                .widget()
                .and_downcast::<gtk4::ListBoxRow>()
                .and_then(|r| r.pick(x, y, gtk4::PickFlags::DEFAULT));
            let mut w = pick;
            while let Some(widget) = w {
                if widget.is::<gtk4::Button>() {
                    return;
                }
                w = widget.parent();
            }
            let Some(it) = m.find(id) else {
                return;
            };
            // Double-click (or double-tap) a finished row opens the file;
            // only the second press opens, so triple-clicks do nothing.
            // Gallery rows open the destination folder (not a file).
            if n_press == 2 && it.status() == DownloadStatus::Done {
                if it.is_gallery() {
                    open_with_default_app(std::path::Path::new(&it.dest_dir()), &t);
                } else {
                    open_with_default_app(&it.display_path(), &t);
                }
                return;
            }
            let live = piece_map_status_available(it.status());
            // No map without data: resolving and chunk-less rows ignore the
            // click, and the toggle stays on the first press so a
            // double-click never flips the map twice.
            if n_press == 1 && live && !m.piece_bitmap(id).is_empty() {
                exp.set(!exp.get());
                rev.set_reveal_child(exp.get());
                blk.queue_draw();
            }
        });
        row.add_controller(click);
    }

    // Enter on a focused finished row opens the file (double-click's keyboard
    // counterpart), F2 renames (the right-click menu's). The row itself must
    // hold focus — not a button inside it — so activating a button never opens
    // the file or pops the rename dialog as a side effect.
    {
        let key = gtk4::EventControllerKey::new();
        let m = Rc::clone(manager);
        let t = Rc::clone(toasts);
        key.connect_key_pressed(move |controller, keyval, _, _| {
            let rename = keyval == gtk4::gdk::Key::F2;
            let open = keyval == gtk4::gdk::Key::Return || keyval == gtk4::gdk::Key::KP_Enter;
            if !rename && !open {
                return glib::Propagation::Proceed;
            }
            let Some(row) = controller
                .widget()
                .and_downcast::<gtk4::ListBoxRow>()
                .filter(|r| r.is_focus())
            else {
                return glib::Propagation::Proceed;
            };
            if rename {
                if let Some(it) = m.find(id) {
                    show_rename_dialog(m.clone(), id, it.filename(), &row);
                }
            } else if let Some(it) = m.find(id)
                && it.status() == DownloadStatus::Done
            {
                // Gallery rows open the destination folder.
                if it.is_gallery() {
                    open_with_default_app(std::path::Path::new(&it.dest_dir()), &t);
                } else {
                    open_with_default_app(&it.display_path(), &t);
                }
            }
            glib::Propagation::Stop
        });
        row.add_controller(key);
    }

    let w = |w: &gtk4::Widget| w.downgrade();
    let weaks = RowWeaks {
        media_icon: w(media_icon.upcast_ref()),
        detail: w(detail.upcast_ref()),
        progress: w(progress.upcast_ref()),
        spinner: w(spinner.upcast_ref()),
        toggle_btn: w(toggle_btn.upcast_ref()),
        stop_btn: w(stop_btn.upcast_ref()),
        queue_btn: w(queue_btn.upcast_ref()),
        retry_btn: w(retry_btn.upcast_ref()),
        reveal_btn: w(reveal_btn.upcast_ref()),
        delete_btn: w(delete_btn.upcast_ref()),
        remove_btn: w(remove_btn.upcast_ref()),
        map_revealer: w(map_revealer.upcast_ref()),
        blocks: w(blocks.upcast_ref()),
        status: w(status.upcast_ref()),
        name: w(name.upcast_ref()),
    };
    let m_sync = Rc::clone(manager);
    let exp_sync = Rc::clone(&expanded);
    let updater = move |it: &crate::download::DownloadItem| {
        let Some(row) = upgrade_row(&weaks, &exp_sync) else {
            return;
        };
        row.name.set_text(&it.filename());
        row.status.set_text(&row_status_label(it));
        refresh_row(
            it,
            &row.widgets,
            another_queued(&m_sync, it),
            m_sync.is_live_video(it.id()),
            m_sync.can_pause_live_capture(it.id()),
            m_sync.can_finish_live_recording(it.id()),
            m_sync.is_manifest_download(it.id()),
        );
    };
    let u1 = updater.clone();
    item.connect_progress_notify(move |it| u1(it));
    let u2 = updater.clone();
    item.connect_status_notify(move |it| u2(it));
    let u3 = updater.clone();
    item.connect_detail_notify(move |it| u3(it));
    let u4 = updater.clone();
    item.connect_filename_notify(move |it| u4(it));
    refresh_row(
        item,
        &RowWidgets {
            media_icon: media_icon.clone(),
            detail: detail.clone(),
            progress: progress.clone(),
            spinner: spinner.clone(),
            toggle_btn: toggle_btn.clone(),
            stop_btn: stop_btn.clone(),
            queue_btn: queue_btn.clone(),
            retry_btn: retry_btn.clone(),
            reveal_btn: reveal_btn.clone(),
            delete_btn: delete_btn.clone(),
            remove_btn: remove_btn.clone(),
            map_revealer: map_revealer.clone(),
            blocks: blocks.clone(),
            expanded: Rc::clone(&expanded),
        },
        another_queued(manager, item),
        manager.is_live_video(item.id()),
        manager.can_pause_live_capture(item.id()),
        manager.can_finish_live_recording(item.id()),
        manager.is_manifest_download(item.id()),
    );
    // Indeterminate activity runs on wall-clock, not progress ticks:
    // resolving ("Resolving media…") emits no property changes, so a pulse
    // driven by refresh_row alone freezes on one frame — the reported hang.
    // This tick advances only indeterminate bars, and stops once the row is
    // Done — which nothing revives. A finished row outlives its widget, so
    // without that arm the tick ran at 8 Hz for every finished row, forever.
    {
        let bar = progress.downgrade();
        let weak_item = item.downgrade();
        let m = Rc::clone(manager);
        glib::timeout_add_local(INDETERMINATE_PROGRESS_INTERVAL, move || {
            let (Some(bar), Some(it)) = (bar.upgrade(), weak_item.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            match pulse_tick(it.status(), m.is_live_video(it.id()), it.progress()) {
                PulseTick::Pulse => {
                    bar.pulse();
                    glib::ControlFlow::Continue
                }
                PulseTick::Idle => glib::ControlFlow::Continue,
                PulseTick::Stop => glib::ControlFlow::Break,
            }
        });
    }

    {
        let m = Rc::clone(manager);
        toggle_btn.connect_clicked(move |_| {
            if let Some(it) = m.find(id) {
                if it.status() == DownloadStatus::Paused {
                    m.resume(id);
                } else {
                    m.pause(id);
                }
            }
        });
    }
    {
        let m = Rc::clone(manager);
        let t = Rc::clone(toasts);
        stop_btn.connect_clicked(move |_| {
            // Read the live flag first: the toast is about the state the user
            // clicked in, not the one `cancel` leaves them in.
            let copy = stop_copy(m.is_live_video(id));
            if copy == StopCopy::FinishRecording {
                if m.finish_live_recording(id) {
                    // Progress, not completion: the remux can still fail, so
                    // promising a finished save would be a promise the code cannot keep.
                    t.add_toast(crate::ui_util::plain_toast(&gettext(
                        "Finalizing recording…",
                    )));
                }
            } else {
                m.cancel(id);
            }
        });
    }
    {
        let m = Rc::clone(manager);
        retry_btn.connect_clicked(move |_| m.retry(id));
    }
    {
        let m = Rc::clone(manager);
        let t = Rc::clone(toasts);
        queue_btn.connect_clicked(move |_| {
            // Re-check: only this row's own ticks refresh the button, so the
            // last waiter may have left since it was shown.
            let Some(it) = m.find(id) else {
                return;
            };
            if another_queued(&m, &it) {
                m.defer(id);
                t.add_toast(crate::ui_util::plain_toast(&gettext("Queued for later")));
            } else {
                t.add_toast(crate::ui_util::plain_toast(&gettext(
                    "No other downloads waiting",
                )));
            }
        });
    }
    {
        let m = Rc::clone(manager);
        let t = Rc::clone(toasts);
        reveal_btn.connect_clicked(move |_| {
            if let Some(it) = m.find(id) {
                launch_path(&it.display_path(), &t, true);
            }
        });
    }
    {
        let m = Rc::clone(manager);
        let t = Rc::clone(toasts);
        let group_remove_btn = remove_btn.clone();
        delete_btn.connect_clicked(move |button| {
            if m.is_live_video(id)
                || m.find(id).is_some_and(|item| {
                    item.status() != DownloadStatus::Done && m.is_manifest_download(id)
                })
            {
                let recording = m.is_live_video(id);
                m.remove(id);
                t.add_toast(crate::ui_util::plain_toast(&if recording {
                    gettext("Deleting recording…")
                } else {
                    gettext("Deleting download…")
                }));
                return;
            }
            // Claim the row and its collection synchronously before spawning
            // the blocking Trash operation, so Remove and Clear Finished cannot
            // race it on the GTK main thread.
            let guard: crate::download::TrashOperationGuard = match m.begin_trash(id) {
                Ok(guard) => guard,
                Err(error) => {
                    t.add_toast(crate::ui_util::plain_toast(&error));
                    return;
                }
            };
            button.set_sensitive(false);
            group_remove_btn.set_sensitive(false);
            let button = button.clone();
            let group_remove_btn = group_remove_btn.clone();
            let m = Rc::clone(&m);
            let t = Rc::clone(&t);
            glib::spawn_future_local(async move {
                let result = m.delete_download_with_guard(id, guard).await;
                match result {
                    Err(e) => {
                        button.set_sensitive(true);
                        group_remove_btn.set_sensitive(true);
                        t.add_toast(crate::ui_util::plain_toast(&e));
                    }
                    Ok(()) => t.add_toast(crate::ui_util::plain_toast(&gettext("Moved to Trash"))),
                }
            });
        });
    }
    {
        let m = Rc::clone(manager);
        let t = Rc::clone(toasts);
        remove_btn.connect_clicked(move |_| {
            let Some(it) = m.find(id) else { return };
            let snapshot = RemovedSnapshot::capture(&m, &it);
            let name = snapshot.filename.clone();
            if !m.try_remove(id) {
                return;
            }
            let message =
                crate::ui_util::format_template(&gettext("Removed {name}"), &[("name", &name)]);
            let toast = crate::ui_util::plain_toast(&message);
            toast.set_button_label(Some(&gettext("Undo")));
            let m2 = Rc::clone(&m);
            let undo_toasts = Rc::clone(&t);
            toast.connect_button_clicked(move |_| {
                let manager = Rc::clone(&m2);
                let toasts = Rc::clone(&undo_toasts);
                let snapshot = snapshot.clone();
                glib::spawn_future_local(async move {
                    if let Err(error) = manager.unremove_async(snapshot).await {
                        toasts.add_toast(crate::ui_util::plain_toast(&error));
                    }
                });
            });
            t.add_toast(toast);
        });
    }
    // Pop the failure dialog on the first transition to Failed per attempt
    // (not on every refresh: the notify fires once per status change).
    // Subsequent active-window failures use a toast instead of stacking
    // dialogs. Inactive windows receive no in-app toast; the failed row remains
    // visible in the queue when the window is shown again.
    // Dialog liveness via glib::WeakRef (closed dialogs stop upgrading);
    // main-thread-only state in thread_local (connect_notify_local).
    {
        let row_weak = row.downgrade();
        let toasts = Rc::clone(toasts);
        let notified = Rc::new(std::cell::Cell::new(false));
        item.connect_notify_local(Some("status"), move |item, _| {
            if item.status() == DownloadStatus::Failed {
                let first = !notified.replace(true);
                let window_active = row_weak
                    .upgrade()
                    .and_then(|r| r.root())
                    .and_then(|root| root.downcast::<gtk4::Window>().ok())
                    .map(|w| w.is_visible() && w.is_active())
                    .unwrap_or(false);
                let dialog_open = FAILURE_DIALOG.with(|d| {
                    d.borrow()
                        .as_ref()
                        .and_then(|weak| weak.upgrade())
                        .is_some()
                });
                match failure_feedback(first, window_active, dialog_open) {
                    FailureFeedback::Dialog => {
                        if let Some(row) = row_weak.upgrade() {
                            let dialog =
                                show_failure_dialog(row.upcast_ref::<gtk4::Widget>(), item);
                            FAILURE_DIALOG.with(|d| {
                                *d.borrow_mut() = Some(dialog.downgrade());
                            });
                        }
                    }
                    FailureFeedback::Toast => {
                        let filename = item.filename();
                        let message = crate::ui_util::format_template(
                            &gettext("Download failed: {name}"),
                            &[("name", filename.as_str())],
                        );
                        toasts.add_toast(crate::ui_util::plain_toast(&message));
                    }
                    FailureFeedback::None => {}
                }
            } else {
                notified.set(false);
            }
        });
    }
    row
}
/// Rename a completed or queued row; the manager enforces what can be renamed.
fn show_rename_dialog(
    manager: Rc<DownloadManager>,
    id: u64,
    current: String,
    anchor: &gtk4::ListBoxRow,
) {
    let dialog = adw::Dialog::builder()
        .title(gettext("Rename Download"))
        .build();
    dialog.set_follows_content_size(true);
    dialog.set_content_width(380);

    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::new();
    page.add(&group);

    let name_row = adw::EntryRow::builder()
        .title(gettext("File name"))
        .text(current)
        .activates_default(true)
        .build();
    group.add(&name_row);

    let error_label = error_label(&group);

    let toolbar = adw::ToolbarView::new();
    let hb = adw::HeaderBar::new();
    hb.set_show_start_title_buttons(false);
    hb.set_show_end_title_buttons(false);
    let cancel_btn = gtk4::Button::builder()
        .label(gettext("_Cancel"))
        .use_underline(true)
        .build();
    let rename_btn = gtk4::Button::builder()
        .label(gettext("_Rename"))
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build();
    hb.pack_start(&cancel_btn);
    hb.pack_end(&rename_btn);
    toolbar.add_top_bar(&hb);
    toolbar.set_content(Some(&page));
    dialog.set_child(Some(&toolbar));
    dialog.set_default_widget(Some(&rename_btn));

    {
        let weak = dialog.downgrade();
        cancel_btn.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.close();
            }
        });
    }
    {
        let m = manager.clone();
        let dialog = dialog.downgrade();
        let error_label = error_label.clone();
        let name_row = name_row.clone();
        // Weak: the button owns this handler, so a strong button here is a
        // cycle that leaks the dialog's widgets on every rename.
        let rename_btn_weak = rename_btn.downgrade();
        rename_btn.connect_clicked(move |_| {
            let Some(rename_button) = rename_btn_weak.upgrade() else {
                return;
            };
            let manager = m.clone();
            let dialog = dialog.clone();
            let error_label = error_label.clone();
            let name_row = name_row.clone();
            let new_name = name_row.text().to_string();
            rename_button.set_sensitive(false);
            glib::spawn_future_local(async move {
                match manager.rename_download(id, &new_name).await {
                    Ok(()) => {
                        if let Some(dialog) = dialog.upgrade() {
                            dialog.close();
                        }
                    }
                    Err(error) => {
                        error_label.set_text(&error);
                        error_label.set_visible(true);
                        name_row.add_css_class("error");
                    }
                }
                rename_button.set_sensitive(true);
            });
        });
    }

    name_row.grab_focus();
    dialog.present(anchor.root().as_ref());
}

#[cfg(test)]
mod group_row_tests {
    use super::*;

    #[test]
    fn collection_trash_is_available_only_for_finished_collection_owners() {
        let playlist = DownloadItem::new(1, "https://example.com/list", "Playlist", "/tmp");
        playlist.set_is_collection_owner(true);
        playlist.set_status(DownloadStatus::Done);
        assert!(collection_trash_available(&playlist));

        playlist.set_status(DownloadStatus::Downloading);
        assert!(!collection_trash_available(&playlist));

        let gallery = DownloadItem::new(2, "https://example.com/gallery", "Gallery", "/tmp");
        gallery.set_is_gallery(true);
        gallery.set_status(DownloadStatus::Done);
        assert!(collection_trash_available(&gallery));

        let ordinary = DownloadItem::new(3, "https://example.com/file", "File", "/tmp");
        ordinary.set_status(DownloadStatus::Done);
        assert!(!collection_trash_available(&ordinary));
    }

    #[test]
    fn collection_progress_fraction_uses_known_owner_progress() {
        let owner = DownloadItem::new(1, "https://example.com/list", "List", "/tmp");
        assert_eq!(collection_progress_fraction(&owner), None);

        owner.set_gallery_file_count(4);
        owner.set_progress(0.375);
        assert_eq!(collection_progress_fraction(&owner), Some(0.375));

        owner.set_progress(1.5);
        assert_eq!(collection_progress_fraction(&owner), Some(1.0));
    }

    #[test]
    fn idle_collection_pulse_releases_timer_guard_and_allows_restart() {
        let active = Cell::new(false);
        assert!(activate_collection_pulse(&active));
        assert!(!activate_collection_pulse(&active));

        assert_eq!(
            collection_pulse_timer_control(PulseTick::Idle, &active),
            glib::ControlFlow::Break
        );
        assert!(!active.get());

        assert!(activate_collection_pulse(&active));
        assert_eq!(
            collection_pulse_timer_control(PulseTick::Pulse, &active),
            glib::ControlFlow::Continue
        );
        assert!(active.get());

        assert_eq!(
            collection_pulse_timer_control(PulseTick::Stop, &active),
            glib::ControlFlow::Break
        );
        assert!(!active.get());
    }

    #[test]
    fn seeding_rows_show_the_seeding_phase_without_an_indeterminate_download_bar() {
        let item = DownloadItem::new(
            4,
            "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
            "Torrent",
            "/tmp",
        );
        item.set_status(DownloadStatus::Seeding);
        item.set_progress(1.0);

        assert_eq!(row_status_label(&item), "Seeding");
        assert!(!should_pulse(item.status(), false, item.progress()));
        assert_eq!(
            pulse_tick(item.status(), false, item.progress()),
            PulseTick::Idle
        );
        assert!(group_summary(std::slice::from_ref(&item)).contains("1 seeding"));
        assert!(!group_summary(std::slice::from_ref(&item)).contains("1 downloading"));
    }

    #[test]
    fn unknown_collection_totals_use_indeterminate_progress_only_while_downloading() {
        let gallery = DownloadItem::new(1, "https://example.com/gallery", "Gallery", "/tmp");
        gallery.set_is_gallery(true);
        gallery.set_status(DownloadStatus::Downloading);
        assert!(collection_progress_is_indeterminate(&gallery));
        assert_eq!(collection_progress_pulse_tick(&gallery), PulseTick::Pulse);

        gallery.set_status(DownloadStatus::Paused);
        assert!(!collection_progress_is_indeterminate(&gallery));
        assert_eq!(collection_progress_pulse_tick(&gallery), PulseTick::Idle);

        gallery.set_status(DownloadStatus::Downloading);
        gallery.set_gallery_file_count(8);
        assert!(!collection_progress_is_indeterminate(&gallery));
        assert_eq!(collection_progress_pulse_tick(&gallery), PulseTick::Idle);

        gallery.set_status(DownloadStatus::Done);
        assert_eq!(collection_progress_pulse_tick(&gallery), PulseTick::Stop);

        let playlist = DownloadItem::new(2, "https://example.com/list", "Playlist", "/tmp");
        playlist.set_is_collection_owner(true);
        playlist.set_status(DownloadStatus::Downloading);
        assert!(collection_progress_is_indeterminate(&playlist));
        assert_eq!(collection_progress_pulse_tick(&playlist), PulseTick::Pulse);
    }

    #[test]
    #[ignore = "needs a display; run under Xvfb"]
    fn expandable_playlist_group_row_shows_trash_only_for_a_finished_owner() {
        gtk4::init().expect("gtk::init (run under Xvfb)");
        // SAFETY: this UI test runs in its own process before constructing GSettings.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }

        let store = gio::ListStore::new::<DownloadItem>();
        let manager = DownloadManager::new(store.clone(), crate::settings::AppSettings::new());
        let owner = DownloadItem::new(9, "https://example.com/course", "Course playlist", "/tmp");
        owner.set_is_collection_owner(true);
        owner.set_status(DownloadStatus::Done);
        let membership =
            crate::download_store::DownloadGroup::try_new(owner.id(), "Course playlist")
                .expect("valid collection identity");
        owner.set_group(Some(membership.clone()));
        store.append(&owner);

        let child = DownloadItem::new(10, "https://example.com/lesson", "Lesson.mp4", "/tmp");
        child.set_is_collection_child(true);
        child.set_group(Some(membership));
        child.set_status(DownloadStatus::Done);
        store.append(&child);

        let toasts = Rc::new(adw::ToastOverlay::new());
        let group = build_download_group_row("Course playlist", &manager, &toasts);
        group.update(
            std::slice::from_ref(&child),
            std::slice::from_ref(&child),
            &manager,
        );

        assert!(group.trash_btn.is_visible());
        assert!(group.trash_btn.is_sensitive());

        owner.set_status(DownloadStatus::Downloading);
        group.update(
            std::slice::from_ref(&child),
            std::slice::from_ref(&child),
            &manager,
        );
        assert!(group.trash_btn.is_visible());
        assert!(!group.trash_btn.is_sensitive());

        owner.set_status(DownloadStatus::Done);
        let manager_weak = Rc::downgrade(&manager);
        let group_for_refresh = group.clone();
        let child_for_refresh = child.clone();
        manager.set_on_change(move || {
            if let Some(manager) = manager_weak.upgrade() {
                group_for_refresh.update(
                    std::slice::from_ref(&child_for_refresh),
                    std::slice::from_ref(&child_for_refresh),
                    &manager,
                );
            }
        });

        let guard = manager
            .begin_trash(owner.id())
            .expect("claim the complete collection for Trash");
        assert!(!group.trash_btn.is_sensitive());

        drop(guard);
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !group.trash_btn.is_sensitive() && std::time::Instant::now() < deadline {
            context.iteration(false);
            if !group.trash_btn.is_sensitive() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert!(
            group.trash_btn.is_sensitive(),
            "releasing the Trash lease must refresh the collection header automatically"
        );
    }

    #[test]
    #[ignore = "needs a display; run under Xvfb"]
    fn expandable_playlist_group_row_exposes_only_remove_and_open_folder() {
        gtk4::init().expect("gtk::init (run under Xvfb)");
        // SAFETY: this UI test runs in its own process before constructing GSettings.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }

        let manager = DownloadManager::new(
            gio::ListStore::new::<DownloadItem>(),
            crate::settings::AppSettings::new(),
        );
        let toasts = Rc::new(adw::ToastOverlay::new());
        let group = build_download_group_row("Course playlist", &manager, &toasts);

        let first = DownloadItem::new(10, "https://example.com/one", "One.mp4", "/tmp");
        first.set_status(DownloadStatus::Downloading);
        let second = DownloadItem::new(11, "https://example.com/two", "Two.mp4", "/tmp");
        second.set_status(DownloadStatus::Queued);

        let first_row = gtk4::ListBoxRow::new();
        let second_row = gtk4::ListBoxRow::new();
        group.row.add_row(&first_row);
        group.row.add_row(&second_row);
        group.update(
            std::slice::from_ref(&first),
            &[first.clone(), second.clone()],
            &manager,
        );

        assert!(first_row.parent().is_some());
        assert!(second_row.parent().is_some());
        assert!(group.open_folder_btn.is_visible());
        assert!(group.open_folder_btn.is_sensitive());
        assert!(group.remove_btn.is_visible());
        assert!(group.remove_btn.is_sensitive());
        assert!(!group.trash_btn.is_visible());

        // The aggregate bar stays compact between the title and the collection
        // actions in both expansion states; expanding must not resize it.
        group.progress.set_visible(true);
        for expanded in [false, true, false] {
            group.row.set_expanded(expanded);
            assert!(group.progress.is_visible());
            assert_eq!(group.progress.property::<i32>("width-request"), 112);
            assert!(!group.progress.property::<bool>("hexpand"));
        }

        // Group-level actions are independent of each child's status.
        second.set_status(DownloadStatus::Failed);
        group.update(
            std::slice::from_ref(&second),
            &[first.clone(), second.clone()],
            &manager,
        );
        assert!(group.open_folder_btn.is_sensitive());
        assert!(group.remove_btn.is_sensitive());

        // A collection spanning multiple download directories has no single
        // folder to open. Keep the collection-level removal action available.
        let third = DownloadItem::new(12, "https://example.com/three", "Three.mp4", "/var/tmp");
        group.update(
            std::slice::from_ref(&third),
            &[first.clone(), second.clone(), third.clone()],
            &manager,
        );
        assert!(!group.open_folder_btn.is_visible());
        assert!(!group.open_folder_btn.is_sensitive());
        assert!(group.remove_btn.is_visible());
        assert!(group.remove_btn.is_sensitive());

        group.update(&[], &[], &manager);
        assert!(!group.open_folder_btn.is_visible());
        assert!(!group.remove_btn.is_visible());
    }
}
