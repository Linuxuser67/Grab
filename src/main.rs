mod application;
mod attempt_gate;
mod backend_debug;
mod bounded_file;
mod caption_intake;
mod content_range;
mod cookies;
mod dash_subtitle;
mod dash_subtitle_stpp;
mod dash_subtitle_webm;
mod dir_fd;
mod direct_resource_intake;
mod download;
mod download_auth;
mod download_emulation;
mod download_fetch;
mod download_intake;
mod download_net;
mod download_pieces;
mod download_rate;
mod download_row;
mod download_store;
mod engine_msg;
mod event_nonce;
mod extension_server;
mod file_names;
mod fmp4_validate;
mod inline_add;
mod inline_gallery;
mod install_help;
mod install_progress;
mod live_capture_state;
mod manifest;
mod manifest_caption_probe;
mod manifest_cenc;
mod manifest_destination;
mod manifest_intake;
mod manifest_keys;
mod manifest_plan;
mod manifest_publish;
mod manifest_recovery;
mod manifest_runner;
mod manifest_sample_aes;
mod manifest_transmux;
mod manifest_ts_damage;
mod manifest_ts_probe;
mod manifest_types;
mod manifest_writer;
mod media_types;
mod mp4_reader;
mod net_types;
mod picker_context;
mod preferences;
mod referrer;
mod response_body;
mod runtime;
mod secret_login;
mod settings;
mod staged_file;
mod subprocess_proxy;
mod torrent;
mod ui_util;
mod update_cache;
// gallery-dl: image galleries + fallback video downloads.
mod gallery_argv;
mod gallery_card;
mod gallery_grid;
#[cfg(test)]
mod gallery_integration_tests;
mod gallery_probe;
mod gallery_progress;
mod gallery_runner;
mod gallery_tools;
// Video-page extraction + resolver worker: card, prefs, queue and engine entry.
mod video;
mod video_argv;
mod video_cache;
mod video_plan;
mod video_playlist_cache;
mod video_prefs;
mod video_probe;
mod video_progress;
mod video_quality;
mod video_runner;
mod video_spawn;
mod video_staging;
mod video_tools;
mod video_types;
mod window;
mod window_rows;

use gtk4::gio::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;

pub const APP_ID: &str = "io.github.linuxuser67.Grab";

/// Metainfo catalog for About, embedded: `from_appdata` reads GResource paths, and OUT_DIR is absent at runtime.
static GRESOURCE_DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/grab.gresource"));

/// Locale for translated UI: compiled .mo under prefix or GRAB_LOCALEDIR override; missing catalogs fall back to English.
fn init_locale() {
    // First existing dir wins (override, Flatpak /app, build prefix); missing dir falls back to English.
    let compiled = env!("GRAB_LOCALEDIR").to_string();
    let dir = std::env::var("GRAB_LOCALEDIR")
        .ok()
        .into_iter()
        .chain(["/app/share/locale".to_string(), compiled])
        .find(|d| std::path::Path::new(d).exists())
        .unwrap_or_default();
    gettextrs::bindtextdomain("grab", dir).ok();
    gettextrs::textdomain("grab").ok();
}

/// Whether `dir` provides our schema via explicit source (never the cached process-wide default).
fn schema_in_dir(dir: &str) -> bool {
    gio::SettingsSchemaSource::from_directory(dir, None::<&gio::SettingsSchemaSource>, true)
        .ok()
        .and_then(|source| source.lookup(APP_ID, false))
        .is_some()
}

fn ensure_schema_dir() {
    // Preset dir honored only if it provides our schema, else fall through to our install tree.
    if let Some(preset) = std::env::var_os("GSETTINGS_SCHEMA_DIR")
        && preset.to_string_lossy().split(':').any(schema_in_dir)
    {
        return;
    }
    // Compile-time dir exists only for `cargo run`; fallback is the install tree of this binary (tarball works anywhere).
    let mut candidates = vec![env!("GRAB_SCHEMA_DIR").to_string()];
    if let Ok(exe) = std::env::current_exe()
        && let Some(prefix) = exe.parent().and_then(|b| b.parent())
    {
        candidates.push(
            prefix
                .join("share/glib-2.0/schemas")
                .to_string_lossy()
                .into_owned(),
        );
    }
    if let Some(dir) = candidates
        .into_iter()
        .find(|d| std::path::Path::new(&format!("{d}/gschemas.compiled")).exists())
    {
        // SAFETY: no other thread can observe or mutate the environment here.
        // The edition-2024 `set_var` contract is about thread visibility, not
        // GSettings: the tokio runtime (the only thread spawner) is created
        // lazily via `OnceLock` on first use, which happens after startup.
        unsafe { std::env::set_var("GSETTINGS_SCHEMA_DIR", dir) };
    }
}

fn main() -> glib::ExitCode {
    // Schema dir first: the schema may not be in the default source
    // (tarball/uninstalled run).
    ensure_schema_dir();
    tracing_subscriber::fmt::init();
    backend_debug::init();
    // Register before dialogs open; corrupt bundle only loses release notes (About guards the missing case).
    if let Ok(res) = gio::Resource::from_data(&glib::Bytes::from_static(GRESOURCE_DATA)) {
        gio::resources_register(&res);
    }
    init_locale();
    // Warm the one-shot `--impersonate` support probe before anything spawns
    // yt-dlp, but only when the user picked a browser: with impersonation
    // off (yt-dlp default) the flag never enters any argv, so the probe is
    // pure startup cost.
    if !crate::settings::AppSettings::new()
        .impersonate_browser()
        .is_empty()
    {
        runtime::tokio_rt().spawn(async {
            // Tool resolution walks PATH and stats candidate directories; do
            // not perform that work before app.run() on the GTK main thread.
            match runtime::tokio_rt()
                .spawn_blocking(video_tools::resolve_libraries)
                .await
            {
                Ok(Ok(libs)) => {
                    video_tools::ytdlp_supports_impersonation(&libs.youtube).await;
                }
                Ok(Err(error)) => {
                    tracing::debug!(error = %error, "impersonation probe skipped: media tools unavailable");
                }
                Err(error) => {
                    tracing::warn!(error = ?error, "impersonation tool resolution worker failed");
                }
            }
        });
    }

    // Warm cached version checks off the GTK thread. Deno prewarming only
    // checks existing candidates; unlike ensure_deno(), it never installs or
    // downloads a runtime as a side effect of application startup.
    runtime::tokio_rt().spawn(async {
        if let Ok(Ok(bin)) = runtime::tokio_rt()
            .spawn_blocking(video_tools::resolve_ytdlp)
            .await
        {
            let _ = video_tools::ensure_ytdlp_version(&bin).await;
        }
    });
    runtime::tokio_rt().spawn(async {
        video_tools::prewarm_deno_probe().await;
    });

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    application::setup(&app);
    app.run()
}
