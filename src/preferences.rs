use adw::prelude::*;
use gettextrs::gettext;
use gtk4::gio;
use gtk4::prelude::*;
use libadwaita as adw;

/// Tool identifiers for the install filter. Must match the strings in
/// `install_progress.rs` `include()` calls exactly.
const TOOL_DENO: &str = "deno";
const TOOL_GALLERY_DL: &str = "gallery-dl";

/// Two-way ComboRow <-> GSettings sync via index/value mapping (plain bind can't map index vs string).
fn bind_combo_row(
    row: &adw::ComboRow,
    settings: &crate::settings::AppSettings,
    key: &'static str,
    get: impl Fn(&crate::settings::AppSettings) -> String,
    index_of: fn(&str) -> usize,
    value_of: fn(usize) -> &'static str,
) {
    row.set_selected(index_of(&get(settings)) as u32);
    {
        let row = row.downgrade();
        settings.connect_changed(Some(key), move |s, _| {
            if let Some(row) = row.upgrade() {
                row.set_selected(index_of(&s.string(key)) as u32);
            }
        });
    }
    row.connect_selected_notify({
        let s = settings.clone();
        move |row| {
            let _ = s.set_string(key, value_of(row.selected() as usize));
        }
    });
}

/// Empty and `0` mean unlimited; all other values must parse before they are stored.
fn valid_rate_text(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || text == "0" || crate::download_rate::parse_rate(text).is_some()
}

/// Show inline validation without relying on color alone.
fn mark_rate_row(live: &adw::EntryRow) {
    let message =
        gettext("Invalid rate — use e.g. 500K, 500KB, or 1.5 MiB/s; leave empty for unlimited");
    let icon = gtk4::Image::from_icon_name("dialog-error-symbolic");
    icon.set_tooltip_text(Some(&message));
    icon.set_visible(false);
    live.add_suffix(&icon);
    let mark = move |row: &adw::EntryRow| {
        if valid_rate_text(row.text().as_str()) {
            row.remove_css_class("error");
            icon.set_visible(false);
            row.upcast_ref::<gtk4::Widget>()
                .update_property(&[gtk4::accessible::Property::Description("")]);
        } else {
            row.add_css_class("error");
            icon.set_visible(true);
            row.upcast_ref::<gtk4::Widget>()
                .update_property(&[gtk4::accessible::Property::Description(&message)]);
        }
    };
    mark(live);
    live.connect_changed(mark);
}

/// Keep a rate entry synchronized with GSettings, but never persist invalid text.
fn bind_rate_row(row: &adw::EntryRow, settings: &crate::settings::AppSettings, key: &'static str) {
    let initial = settings.string(key);
    row.set_text(initial.as_str());

    {
        let row = row.downgrade();
        settings.connect_changed(Some(key), move |settings, _| {
            if let Some(row) = row.upgrade() {
                let value = settings.string(key);
                if row.text().as_str() != value.as_str() {
                    row.set_text(value.as_str());
                }
            }
        });
    }

    // Persist on commit (Enter/apply or focus-out), not on every keystroke:
    // a half-typed "5" on the way to "500K" must not survive quit or crash.
    let commit: std::rc::Rc<dyn Fn()> = {
        let settings = settings.clone();
        let row = row.downgrade();
        std::rc::Rc::new(move || {
            let Some(row) = row.upgrade() else {
                return;
            };
            let value = row.text();
            let value = value.trim();
            if valid_rate_text(value) {
                let _ = settings.set_string(key, value);
            }
        })
    };
    {
        let commit = std::rc::Rc::clone(&commit);
        row.connect_entry_activated(move |_| commit());
    }
    {
        let focus = gtk4::EventControllerFocus::new();
        let commit = std::rc::Rc::clone(&commit);
        focus.connect_leave(move |_| commit());
        row.add_controller(focus);
    }

    mark_rate_row(row);
}

/// Flatpak-only row under "Cookies from Browser": when the picked profile is
/// unreachable in the sandbox, show the `flatpak override` command as a
/// copyable action row. Re-runs on dialog open and `COOKIES_BROWSER` changes;
/// overrides apply only at sandbox startup, so a companion row tells the user
/// to restart. Takes `&gio::Settings` because that is what `connect_changed`
/// hands the signal.
fn sync_cookies_override_row(
    row: &adw::ActionRow,
    restart_row: &adw::ActionRow,
    settings: &gio::Settings,
) {
    let browser = settings
        .string(crate::settings::key::COOKIES_BROWSER)
        .to_string();
    let flatpak = crate::video_tools::in_flatpak();
    let row = row.downgrade();
    let restart_row = restart_row.downgrade();
    let settings = settings.clone();

    // Profile discovery scans browser directories and may read profiles.ini.
    // Keep that filesystem work off the GTK thread.
    let lookup_browser = browser.clone();
    let lookup = crate::runtime::tokio_rt().spawn_blocking(move || {
        flatpak
            && lookup_browser != "none"
            && crate::video_tools::browser_profile_dir(&lookup_browser).is_none()
    });
    gtk4::glib::MainContext::default().spawn_local(async move {
        let missing_profile = match lookup.await {
            Ok(missing_profile) => missing_profile,
            Err(error) => {
                tracing::warn!(
                    %error,
                    browser = %browser,
                    "browser profile lookup task failed"
                );
                false
            }
        };
        // Ignore stale results when the setting changed while the scan ran.
        if settings
            .string(crate::settings::key::COOKIES_BROWSER)
            .as_str()
            != browser.as_str()
        {
            return;
        }
        // The Secret Service grant is opt-in too (only Chromium-family
        // cookie keys need it): an unreachable keyring shows this same
        // row, whose command now includes the talk-name.
        let missing_secrets = !missing_profile
            && flatpak
            && crate::video_tools::browser_needs_secret_service(&browser)
            && !crate::secret_login::direct_service_available().await;
        let command = if missing_profile || missing_secrets {
            crate::video_tools::browser_override_command(&browser)
        } else {
            None
        };
        let (Some(row), Some(restart_row)) = (row.upgrade(), restart_row.upgrade()) else {
            return;
        };
        match command {
            Some(command) => {
                row.set_subtitle(&command);
                row.set_visible(true);
                restart_row.set_visible(true);
            }
            None => {
                row.set_visible(false);
                restart_row.set_visible(false);
            }
        }
    });
}

/// Whether proxy mode selects manual setup; takes raw value for signal payload and getter.
fn is_manual_proxy(mode: &str) -> bool {
    mode == crate::download::PROXY_MODE_MANUAL
}

// Video pages resolve via yt-dlp tools; this page holds defaults plus tool setup.
async fn inspect_tool_version(
    name: &str,
    version_arg: &str,
    dirs: &[std::path::PathBuf],
) -> Option<(
    std::path::PathBuf,
    Result<String, crate::video_tools::ToolProbeError>,
)> {
    // PATH can contain slow mounts; keep executable checks off the GTK
    // context along with the asynchronous version subprocess.
    let name = name.to_owned();
    let dirs = dirs.to_vec();
    let path = crate::runtime::tokio_rt()
        .spawn_blocking(move || crate::video_tools::find_in_dirs(&name, &dirs))
        .await
        .ok()
        .flatten()?;
    let version = crate::video_tools::probe_first_line(&path, version_arg).await;
    Some((path, version))
}
/// The row only needs to know whether both required video tools are present.
/// Check filesystem paths only: do not launch subprocesses or contact upstream
/// services just to choose between Install and Check for Updates.
fn core_tools_installed() -> bool {
    crate::video_tools::managed_core_tools_installed()
}
/// What the tools-row button does: Install when tools are missing, Check to
/// probe each tool's upstream for a newer release, Update once one is
/// known. The check-then-act shape keeps a permanent Update button off
/// fresh installs while leaving on-demand updates one click away.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolAction {
    Install,
    Check,
    Update,
}
fn paint_tools_state(
    row: &adw::ActionRow,
    btn: &gtk4::Button,
    action: &std::rc::Rc<std::cell::Cell<ToolAction>>,
    installed: bool,
) {
    // Outside Flatpak, installation is user-managed: don't present an
    // update action that actually opens installation instructions.
    if !crate::video_tools::in_flatpak() {
        row.set_subtitle(&gettext(if installed {
            "Tools available"
        } else {
            "Not installed"
        }));
        btn.set_label(&gettext("Show Install Instructions"));
        btn.set_tooltip_text(Some(&gettext("Show terminal install instructions")));
        action.set(ToolAction::Install);
        return;
    }
    btn.set_tooltip_text(None);
    // Tool names live in the group description; the row carries state
    // only, with no versions or optional-tool noise.
    if installed {
        row.set_subtitle(&gettext("Ready"));
        btn.set_label(&gettext("Check for Updates"));
        action.set(ToolAction::Check);
    } else {
        row.set_subtitle(&gettext("Not installed"));
        btn.set_label(&gettext("Install"));
        action.set(ToolAction::Install);
    }
}
fn refresh_video_tools(
    row: &adw::ActionRow,
    btn: &gtk4::Button,
    spin: &adw::Spinner,
    action: &std::rc::Rc<std::cell::Cell<ToolAction>>,
    generation: &std::rc::Rc<std::cell::Cell<u64>>,
    status_override: Option<String>,
) {
    spin.set_visible(false);
    btn.set_sensitive(false);
    btn.set_label(&gettext("Checking…"));
    // A click or a newer refresh invalidates older presence probes, so a
    // late completion cannot overwrite an action's state or re-enable it.
    let probe_id = generation.get().wrapping_add(1);
    generation.set(probe_id);
    let (row, btn, action, generation) =
        (row.clone(), btn.clone(), action.clone(), generation.clone());
    gtk4::glib::spawn_future_local(async move {
        let installed = gio::spawn_blocking(core_tools_installed)
            .await
            .unwrap_or(false);
        if generation.get() != probe_id {
            return;
        }
        paint_tools_state(&row, &btn, &action, installed);
        if let Some(subtitle) = status_override {
            row.set_subtitle(&subtitle);
        }
        btn.set_sensitive(true);
    });
}

pub fn show(
    parent: &impl gtk4::glib::object::IsA<gtk4::Widget>,
    settings: &crate::settings::AppSettings,
) {
    let dialog = adw::PreferencesDialog::builder()
        .title(gettext("Preferences"))
        .search_enabled(true)
        .build();

    // Advanced page keeps main pages approachable; every advanced row keeps its safe default.
    let advanced_page = adw::PreferencesPage::builder()
        .title(gettext("Advanced"))
        .icon_name("applications-engineering-symbolic")
        .build();

    let advanced_general_group = adw::PreferencesGroup::builder()
        .title(gettext("General"))
        .build();
    let advanced_media_group = adw::PreferencesGroup::builder()
        .title(gettext("Media"))
        .build();

    let page = downloads_page(parent, settings, &advanced_page, &advanced_general_group);
    dialog.add(&page);
    let net_page = network_page(settings, &advanced_general_group);
    let (torrent_page, share_group) = torrent_page(settings);
    let (video_page, video_post_group, video_live_group) =
        media_page(&dialog, settings, &advanced_media_group);
    dialog.add(&video_page);
    // In-page group order: the General/Network/Media/Torrent taxonomy, keeping
    // each family's related groups adjacent.
    advanced_page.add(&advanced_general_group);
    advanced_page.add(&advanced_media_group);
    advanced_page.add(&video_post_group);
    advanced_page.add(&video_live_group);
    advanced_page.add(&share_group);
    // Page order: Downloads, Media, Torrent, Network, Advanced (Advanced last).
    dialog.add(&torrent_page);
    dialog.add(&net_page);
    dialog.add(&advanced_page);
    dialog.present(Some(parent));
}

/// Browser extension install links as (button label, URL). Chromium browsers
/// have no Chrome Web Store listing yet, so they install from the releases.
/// Labels are translated here so xgettext can extract the literals.
fn extension_links() -> [(String, &'static str); 2] {
    [
        (
            gettext("Firefox"),
            "https://addons.mozilla.org/en-US/firefox/addon/grab-extension/",
        ),
        (
            gettext("Chromium"),
            "https://github.com/Linuxuser67/Grab-browser-extension/releases/latest",
        ),
    ]
}

fn downloads_page(
    parent: &impl gtk4::glib::object::IsA<gtk4::Widget>,
    settings: &crate::settings::AppSettings,
    advanced_page: &adw::PreferencesPage,
    advanced_general_group: &adw::PreferencesGroup,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title(gettext("Downloads"))
        .icon_name("folder-download-symbolic")
        .build();

    let dest_group = adw::PreferencesGroup::builder()
        .title(gettext("Destination"))
        .build();
    let current = settings.download_dir();
    let shown = if current.is_empty() {
        gettext("(System Downloads folder)")
    } else {
        current
    };
    let dest_label = gtk4::Label::builder()
        .label(&shown)
        .css_classes(["dimmed", "caption"])
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .hexpand(true)
        .halign(gtk4::Align::Start)
        .build();
    let dest_btn = gtk4::Button::builder()
        .label(gettext("Choose…"))
        .tooltip_text(gettext("Choose download folder"))
        .valign(gtk4::Align::Center)
        .build();
    let reset_btn = gtk4::Button::builder()
        .icon_name("edit-clear-symbolic")
        .css_classes(["flat"])
        .tooltip_text(gettext("Use system default"))
        .valign(gtk4::Align::Center)
        .build();
    reset_btn.update_property(&[gtk4::accessible::Property::Label(&gettext(
        "Use system default",
    ))]);
    let dest_row = adw::ActionRow::builder()
        .title(gettext("Download folder"))
        .build();
    dest_row.add_suffix(&dest_label);
    dest_row.add_suffix(&reset_btn);
    dest_row.add_suffix(&dest_btn);
    dest_group.add(&dest_row);
    let restrict_filenames = adw::SwitchRow::builder()
        .title(gettext("Restrict filenames to ASCII"))
        .subtitle(gettext("Use only ASCII characters in filenames"))
        .build();
    restrict_filenames.set_tooltip_text(Some(&gettext(
        "Avoids broken names on USB drives, network shares and older systems",
    )));
    settings
        .bind(
            crate::settings::key::RESTRICT_FILENAMES,
            &restrict_filenames,
            "active",
        )
        .build();
    advanced_general_group.add(&restrict_filenames);
    {
        let s = settings.clone();
        let l = dest_label.clone();
        let root = parent.root().and_downcast::<gtk4::Window>();
        dest_btn.connect_clicked(move |_| {
            let chooser = gtk4::FileDialog::builder()
                .title(gettext("Choose download folder"))
                .accept_label(gettext("Select Folder"))
                .build();
            let s2 = s.clone();
            let l2 = l.clone();
            chooser.select_folder(root.as_ref(), gio::Cancellable::NONE, move |res| {
                if let Ok(f) = res
                    && let Some(p) = f.path()
                {
                    let dir = p.to_string_lossy().into_owned();
                    if s2
                        .set_string(crate::settings::key::DOWNLOAD_DIR, &dir)
                        .is_ok()
                    {
                        l2.set_text(&dir);
                    }
                }
            });
        });
    }
    {
        let s = settings.clone();
        let l = dest_label.clone();
        reset_btn.connect_clicked(move |_| {
            if s.set_string(crate::settings::key::DOWNLOAD_DIR, "").is_ok() {
                l.set_text(&gettext("(System Downloads folder)"));
            }
        });
    }

    let notif_group = adw::PreferencesGroup::builder()
        .title(gettext("Notifications"))
        .build();
    let notif = adw::SwitchRow::builder()
        .title(gettext("Notify when downloads finish"))
        .build();
    settings
        .bind(crate::settings::key::SHOW_NOTIFICATIONS, &notif, "active")
        .build();
    notif_group.add(&notif);
    let bg_notif = adw::SwitchRow::builder()
        .title(gettext("Background download notifications"))
        .subtitle(gettext("When closing with downloads still running"))
        .build();
    settings
        .bind(crate::settings::key::NOTIFY_BACKGROUND, &bg_notif, "active")
        .build();
    notif_group.add(&bg_notif);

    let power_group = adw::PreferencesGroup::builder()
        .title(gettext("Power"))
        .build();
    let inhibit = adw::SwitchRow::builder()
        .title(gettext("Prevent sleep during downloads"))
        .subtitle(gettext(
            "Keep the computer awake while downloads are active",
        ))
        .build();
    settings
        .bind(crate::settings::key::INHIBIT_SUSPEND, &inhibit, "active")
        .build();
    power_group.add(&inhibit);

    let auto_add = adw::SwitchRow::builder()
        .title(gettext("Add downloads automatically"))
        .subtitle(gettext(
            "Pasted links start looking up on their own; single videos download after lookup",
        ))
        .build();
    auto_add.set_tooltip_text(Some(&gettext(
        "Paired browser handoffs and links opened from other apps start without asking; unpaired browser handoffs and links to local or private addresses always ask first",
    )));
    settings
        .bind(
            crate::settings::key::AUTO_ADD_DOWNLOADS,
            &auto_add,
            "active",
        )
        .build();
    dest_group.add(&auto_add);

    page.add(&dest_group);
    let sched_group = adw::PreferencesGroup::builder()
        .title(gettext("Scheduling"))
        .build();
    let sched = adw::SwitchRow::builder()
        .title(gettext("Scheduled downloads"))
        .subtitle(gettext("Allow downloads to start at a specific time"))
        .build();
    settings
        .bind(
            crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS,
            &sched,
            "active",
        )
        .build();
    sched_group.add(&sched);
    page.add(&sched_group);
    page.add(&power_group);
    page.add(&notif_group);
    // Pairing code for the browser extension: without it the extension sends
    // links only, never cookies (see extension_server).
    if let (Some(pairing), Some(pairing_path)) = (
        crate::extension_server::pairing(),
        crate::extension_server::pairing_path(),
    ) {
        let pairing_description = if crate::extension_server::pairing_secret_recovered() {
            gettext(
                "The previous pairing code could not be read safely, so Grab generated a new one. Enter this code in the extension's settings to restore cookie forwarding.",
            )
        } else {
            gettext(
                "Enter this code in the extension's settings. Without it the extension sends links only, never cookies.",
            )
        };
        let ext_group = adw::PreferencesGroup::builder()
            .title(gettext("Browser extension"))
            .description(pairing_description)
            .build();
        let code_row = adw::ActionRow::builder()
            .title(gettext("Pairing code"))
            .subtitle(pairing.code())
            .subtitle_selectable(true)
            .build();
        let copy_btn = gtk4::Button::builder()
            .icon_name("edit-copy-symbolic")
            .valign(gtk4::Align::Center)
            .tooltip_text(gettext("Copy"))
            .css_classes(["flat"])
            .build();
        copy_btn.update_property(&[gtk4::accessible::Property::Label(&gettext(
            "Copy pairing code",
        ))]);
        {
            let pairing = pairing.clone();
            copy_btn.connect_clicked(move |btn| {
                btn.clipboard().set_text(&pairing.code());
                // HIG: show the copy happened by swapping to a checkmark,
                // then revert after a beat.
                btn.set_icon_name("object-select-symbolic");
                glib::timeout_add_local_once(
                    std::time::Duration::from_millis(1000),
                    glib::clone!(
                        #[weak]
                        btn,
                        move || {
                            btn.set_icon_name("edit-copy-symbolic");
                        }
                    ),
                );
            });
        }
        let regen_btn = gtk4::Button::builder()
            .icon_name("view-refresh-symbolic")
            .valign(gtk4::Align::Center)
            .tooltip_text(gettext("Generate a new code"))
            .css_classes(["flat"])
            .build();
        regen_btn.update_property(&[gtk4::accessible::Property::Label(&gettext(
            "Generate a new pairing code",
        ))]);
        {
            let row = code_row.clone();
            regen_btn.connect_clicked(move |button| {
                button.set_sensitive(false);
                let button = button.clone();
                let row = row.clone();
                let pairing = pairing.clone();
                let pairing_path = pairing_path.clone();
                glib::spawn_future_local(async move {
                    let result =
                        gio::spawn_blocking(move || pairing.regenerate(&pairing_path)).await;
                    let error = match result {
                        Ok(Ok(code)) => {
                            row.set_subtitle(&code);
                            None
                        }
                        Ok(Err(error)) => Some(error.to_string()),
                        Err(_) => Some(gettext("The background pairing task failed")),
                    };
                    button.set_sensitive(true);
                    if let Some(error) = error {
                        tracing::warn!(
                            error = %error,
                            "could not regenerate browser extension pairing code"
                        );
                        let body = error;
                        let alert = adw::AlertDialog::new(
                            Some(&gettext("Could not generate a new pairing code")),
                            Some(&body),
                        );
                        alert.add_response("close", &gettext("Close"));
                        alert.set_close_response("close");
                        let root = button.root().and_downcast::<gtk4::Window>();
                        alert.present(root.as_ref());
                    }
                });
            });
        }
        code_row.add_suffix(&copy_btn);
        code_row.add_suffix(&regen_btn);
        ext_group.add(&code_row);
        // Install links share the pairing group. The row is a plain label:
        // only the flat buttons act, and each URL goes to the system browser.
        let install_row = adw::ActionRow::builder()
            .title(gettext("Browser Extension"))
            .activatable(false)
            .build();
        let install_buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        for (label, url) in extension_links() {
            let button = gtk4::Button::builder()
                .label(label.as_str())
                .css_classes(["flat"])
                .halign(gtk4::Align::Start)
                .valign(gtk4::Align::Center)
                .build();
            button.update_property(&[gtk4::accessible::Property::Label(&label)]);
            button.connect_clicked(move |button| {
                let root = button.root().and_downcast::<gtk4::Window>();
                gtk4::UriLauncher::new(url).launch(root.as_ref(), gio::Cancellable::NONE, |_| {});
            });
            install_buttons.append(&button);
        }
        install_row.add_suffix(&install_buttons);
        ext_group.add(&install_row);
        advanced_page.add(&ext_group);
    }
    page
}

fn network_page(
    settings: &crate::settings::AppSettings,
    advanced_general_group: &adw::PreferencesGroup,
) -> adw::PreferencesPage {
    let net_page = adw::PreferencesPage::builder()
        .title(gettext("Network"))
        .icon_name("network-wired-symbolic")
        .build();

    let net_group = adw::PreferencesGroup::builder()
        .title(gettext("Network and Queue"))
        .build();

    let concurrent = adw::SpinRow::builder()
        .title(gettext("Simultaneous downloads"))
        .adjustment(&gtk4::Adjustment::new(3.0, 1.0, 10.0, 1.0, 1.0, 0.0))
        .build();
    settings
        .bind(crate::settings::key::MAX_CONCURRENT, &concurrent, "value")
        .build();
    net_group.add(&concurrent);

    let connections = adw::SpinRow::builder()
        .title(gettext("Connections per download"))
        .subtitle(gettext("Parallel connections for large files"))
        .adjustment(&gtk4::Adjustment::new(4.0, 1.0, 16.0, 1.0, 1.0, 0.0))
        .build();
    connections.set_tooltip_text(Some(&gettext(
        "Files under ~16 MB always use one connection",
    )));
    settings
        .bind(crate::settings::key::CONNECTIONS, &connections, "value")
        .build();
    net_group.add(&connections);

    let limit = adw::EntryRow::builder()
        .title(gettext("Speed limit"))
        .build();
    limit.set_tooltip_text(Some(&gettext(
        "Per download, e.g. 500K, 500KB, or 1.5 MiB/s; empty means unlimited",
    )));
    limit.set_input_purpose(gtk4::InputPurpose::FreeForm);
    bind_rate_row(&limit, settings, crate::settings::key::SPEED_LIMIT);
    net_group.add(&limit);

    let keep_date = adw::SwitchRow::builder()
        .title(gettext("Keep original file dates"))
        .subtitle(gettext("Use the server's date instead of download time"))
        .build();
    keep_date.set_tooltip_text(Some(&gettext(
        "Handy for archives; otherwise files are dated when you downloaded them",
    )));
    settings
        .bind(crate::settings::key::KEEP_SERVER_DATE, &keep_date, "active")
        .build();
    advanced_general_group.add(&keep_date);

    let proxy_mode = adw::ComboRow::builder()
        .title(gettext("Proxy"))
        .subtitle(gettext(
            "Torrents follow SOCKS5 proxies only. Changes take effect after restarting Grab.",
        ))
        .build();
    {
        let labels = crate::download::proxy_mode_labels();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        proxy_mode.set_model(Some(&gtk4::StringList::new(&refs)));
    }
    bind_combo_row(
        &proxy_mode,
        settings,
        crate::settings::key::PROXY_MODE,
        crate::settings::AppSettings::proxy_mode,
        crate::download::proxy_mode_index,
        crate::download::proxy_mode_value,
    );
    net_group.add(&proxy_mode);
    let proxy_group = adw::PreferencesGroup::builder()
        .title(gettext("Manual proxy"))
        .build();
    let proxy_type = adw::ComboRow::builder().title(gettext("Type")).build();
    {
        let labels = crate::download::proxy_type_labels();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        proxy_type.set_model(Some(&gtk4::StringList::new(&refs)));
    }
    bind_combo_row(
        &proxy_type,
        settings,
        crate::settings::key::PROXY_TYPE,
        crate::settings::AppSettings::proxy_type,
        crate::download::proxy_type_index,
        crate::download::proxy_type_value,
    );
    proxy_group.add(&proxy_type);
    let proxy_host = adw::EntryRow::builder().title(gettext("Host")).build();
    settings
        .bind(crate::settings::key::PROXY_HOST, &proxy_host, "text")
        .build();
    proxy_group.add(&proxy_host);
    let proxy_port = adw::SpinRow::builder()
        .title(gettext("Port"))
        .adjustment(&gtk4::Adjustment::new(9050.0, 1.0, 65535.0, 1.0, 10.0, 0.0))
        .build();
    settings
        .bind(crate::settings::key::PROXY_PORT, &proxy_port, "value")
        .build();
    proxy_group.add(&proxy_port);
    // Manual rows exist only in manual mode; group hides otherwise.
    fn sync_proxy_group(group: &gtk4::glib::WeakRef<adw::PreferencesGroup>, manual: bool) {
        if let Some(group) = group.upgrade() {
            group.set_visible(manual);
        }
    }
    {
        let group = proxy_group.downgrade();
        settings.connect_changed(Some(crate::settings::key::PROXY_MODE), move |s, _| {
            sync_proxy_group(
                &group,
                is_manual_proxy(s.string(crate::settings::key::PROXY_MODE).as_str()),
            );
        });
    }
    proxy_mode.connect_selected_notify({
        let s = settings.clone();
        let group = proxy_group.downgrade();
        move |_row| {
            sync_proxy_group(&group, is_manual_proxy(&s.proxy_mode()));
        }
    });
    sync_proxy_group(
        &proxy_group.downgrade(),
        is_manual_proxy(&settings.proxy_mode()),
    );

    net_page.add(&net_group);
    // Place conditional controls after the Proxy selector group.
    net_page.add(&proxy_group);
    net_page
}

fn torrent_page(
    settings: &crate::settings::AppSettings,
) -> (adw::PreferencesPage, adw::PreferencesGroup) {
    let torrent_page = adw::PreferencesPage::builder()
        .title(gettext("Torrent"))
        .icon_name("network-workgroup-symbolic")
        .build();

    let share_group = adw::PreferencesGroup::builder()
        .title(gettext("Sharing"))
        .build();
    let seed = adw::SwitchRow::builder()
        .title(gettext("Seed finished downloads"))
        .build();
    seed.set_tooltip_text(Some(&gettext(
        "Keep sharing the finished file with other downloaders",
    )));
    settings
        .bind(crate::settings::key::TORRENT_SEED_FINISHED, &seed, "active")
        .build();
    share_group.add(&seed);
    let seed_ratio = adw::SpinRow::builder()
        .title(gettext("Seed to ratio"))
        .subtitle(gettext(
            "Stop seeding at this upload ratio. 0 means unlimited.",
        ))
        .adjustment(&gtk4::Adjustment::new(0.0, 0.0, 100.0, 0.1, 1.0, 0.0))
        .digits(1)
        .build();
    seed_ratio.set_tooltip_text(Some(&gettext(
        "Upload relative to download size; 2.0 means twice as much up as down",
    )));
    settings
        .bind(
            crate::settings::key::TORRENT_SEED_RATIO,
            &seed_ratio,
            "value",
        )
        .build();
    seed.bind_property("active", &seed_ratio, "sensitive")
        .sync_create()
        .build();
    share_group.add(&seed_ratio);
    let seed_time = adw::SpinRow::builder()
        .title(gettext("Seed time limit"))
        .subtitle(gettext(
            "Stop seeding this many minutes after finishing. 0 means unlimited.",
        ))
        .adjustment(&gtk4::Adjustment::new(0.0, 0.0, 43200.0, 5.0, 60.0, 0.0))
        .build();
    seed_time.set_tooltip_text(Some(&gettext(
        "Counts from the moment your download finished",
    )));
    settings
        .bind(crate::settings::key::TORRENT_SEED_TIME, &seed_time, "value")
        .build();
    seed.bind_property("active", &seed_time, "sensitive")
        .sync_create()
        .build();
    share_group.add(&seed_time);
    let listen_port = adw::SpinRow::builder()
        .title(gettext("Listen port"))
        .subtitle(gettext(
            "Port for incoming connections. 0 disables listening. 1024+ recommended; binds all interfaces. Takes effect on restart.",
        ))
        .adjustment(&gtk4::Adjustment::new(0.0, 0.0, 65535.0, 1.0, 10.0, 0.0))
        .build();
    listen_port.set_tooltip_text(Some(&gettext(
        "Required for effective seeding behind NAT; enable UPnP below to forward it automatically",
    )));
    settings
        .bind(
            crate::settings::key::TORRENT_LISTEN_PORT,
            &listen_port,
            "value",
        )
        .build();
    seed.bind_property("active", &listen_port, "sensitive")
        .sync_create()
        .build();
    share_group.add(&listen_port);
    let upnp = adw::SwitchRow::builder()
        .title(gettext("UPnP port forwarding"))
        .subtitle(gettext(
            "Ask the router to forward the listen port. Only applies when a listen port is set. Takes effect on restart.",
        ))
        .build();
    upnp.set_tooltip_text(Some(&gettext(
        "Lets the router forward the port automatically; without it, incoming connections fail behind NAT",
    )));
    settings
        .bind(crate::settings::key::TORRENT_UPNP, &upnp, "active")
        .build();
    seed.bind_property("active", &upnp, "sensitive")
        .sync_create()
        .build();
    share_group.add(&upnp);

    let torrent_net_group = adw::PreferencesGroup::builder()
        .title(gettext("Connectivity"))
        .build();
    let dht = adw::SwitchRow::builder()
        .title(gettext("Use DHT"))
        .subtitle(gettext(
            "Find peers without trackers. Takes effect on restart.",
        ))
        .build();
    dht.set_tooltip_text(Some(&gettext(
        "Lets magnet links and trackerless torrents find peers",
    )));
    settings
        .bind(crate::settings::key::TORRENT_DHT, &dht, "active")
        .build();
    torrent_net_group.add(&dht);
    let lsd = adw::SwitchRow::builder()
        .title(gettext("Find peers on the local network"))
        .subtitle(gettext(
            "Discover peers on your local network. Applies when the torrent engine first starts.",
        ))
        .build();
    settings
        .bind(crate::settings::key::TORRENT_LSD, &lsd, "active")
        .build();
    torrent_net_group.add(&lsd);
    let upload_limit = adw::EntryRow::builder()
        .title(gettext("Upload speed limit"))
        .build();
    upload_limit.set_tooltip_text(Some(&gettext(
        "Per torrent, e.g. 500K, 500KB, or 1.5 MiB/s; empty means unlimited",
    )));
    upload_limit.set_input_purpose(gtk4::InputPurpose::FreeForm);
    bind_rate_row(
        &upload_limit,
        settings,
        crate::settings::key::TORRENT_UPLOAD_LIMIT,
    );
    torrent_net_group.add(&upload_limit);
    let blocklist = adw::EntryRow::builder()
        .title(gettext("Peer blocklist"))
        .build();
    blocklist.set_tooltip_text(Some(&gettext(
        "URL of a peer blocklist (eMule ipfilter.dat format); empty means disabled. Fetched directly, bypassing any proxy.",
    )));
    blocklist.set_input_purpose(gtk4::InputPurpose::Url);
    settings
        .bind(
            crate::settings::key::TORRENT_BLOCKLIST_URL,
            &blocklist,
            "text",
        )
        .build();
    {
        let icon = gtk4::Image::from_icon_name("dialog-error-symbolic");
        icon.set_tooltip_text(Some(&gettext("Invalid URL")));
        icon.set_visible(false);
        blocklist.add_suffix(&icon);
        let l = blocklist.clone();
        let mark = move |row: &adw::EntryRow| {
            let t = row.text().to_string();
            let ok = crate::torrent::blocklist_url_of(t.trim()).is_ok();
            if ok {
                l.remove_css_class("error");
                icon.set_visible(false);
                row.upcast_ref::<gtk4::Widget>()
                    .update_property(&[gtk4::accessible::Property::Description("")]);
            } else {
                l.add_css_class("error");
                icon.set_visible(true);
                row.upcast_ref::<gtk4::Widget>().update_property(&[
                    gtk4::accessible::Property::Description(&gettext("Invalid URL")),
                ]);
            }
        };
        mark(&blocklist);
        blocklist.connect_changed(mark);
    }
    torrent_net_group.add(&blocklist);
    torrent_page.add(&torrent_net_group);
    (torrent_page, share_group)
}

fn media_page(
    dialog: &adw::PreferencesDialog,
    settings: &crate::settings::AppSettings,
    advanced_media_group: &adw::PreferencesGroup,
) -> (
    adw::PreferencesPage,
    adw::PreferencesGroup,
    adw::PreferencesGroup,
) {
    let video_page = adw::PreferencesPage::builder()
        .title(gettext("Media"))
        .icon_name("video-display-symbolic")
        .build();
    let video_quality_group = adw::PreferencesGroup::builder()
        .title(gettext("Quality"))
        .build();
    let video_labels = crate::video::quality_labels();
    let video_refs: Vec<&str> = video_labels.iter().map(String::as_str).collect();
    let video_quality = adw::ComboRow::builder()
        .title(gettext("Preferred quality"))
        .subtitle(gettext("Used for new media downloads"))
        .model(&gtk4::StringList::new(&video_refs))
        .build();
    bind_combo_row(
        &video_quality,
        settings,
        crate::settings::key::VIDEO_QUALITY,
        crate::settings::AppSettings::video_quality,
        crate::media_types::quality_index,
        crate::media_types::quality_value,
    );
    video_quality_group.add(&video_quality);
    let codec_labels = crate::video::codec_priority_labels();
    let codec_refs: Vec<&str> = codec_labels.iter().map(String::as_str).collect();
    let impersonate = adw::ComboRow::builder()
        .title(gettext("Impersonate a browser"))
        .subtitle(gettext(
            "Send a browser's TLS fingerprint with yt-dlp's requests.",
        ))
        .build();
    impersonate.set_tooltip_text(Some(&gettext(
        "Some sites drop plain HTTP clients mid-stream; forcing impersonation on every request may slow transfers",
    )));
    let labels = crate::video_prefs::impersonate_labels();
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    impersonate.set_model(Some(&gtk4::StringList::new(&refs)));
    bind_combo_row(
        &impersonate,
        settings,
        crate::settings::key::IMPERSONATE_BROWSER,
        crate::settings::AppSettings::impersonate_browser,
        crate::video_prefs::impersonate_index,
        crate::video_prefs::impersonate_value,
    );
    advanced_media_group.add(&impersonate);

    let video_codec = adw::ComboRow::builder()
        .title(gettext("Preferred video codec"))
        .subtitle(gettext("Newest codecs first, or widest playback"))
        .model(&gtk4::StringList::new(&codec_refs))
        .build();
    video_codec.set_tooltip_text(Some(&gettext(
        "Ranks available formats; the closest match wins when your pick isn't offered",
    )));
    bind_combo_row(
        &video_codec,
        settings,
        crate::settings::key::VIDEO_CODEC_PRIORITY,
        crate::settings::AppSettings::video_codec_priority,
        crate::video::codec_priority_index,
        crate::video::codec_priority_value,
    );
    advanced_media_group.add(&video_codec);

    let extractor_args = adw::EntryRow::builder()
        .title(gettext("Additional yt-dlp extractor arguments"))
        .build();
    extractor_args.set_tooltip_text(Some(&gettext(
        "Example: youtube:player_client=android. Passed as one yt-dlp argument, not executed by a shell; leave empty for yt-dlp's defaults.",
    )));
    extractor_args.set_input_purpose(gtk4::InputPurpose::FreeForm);
    settings
        .bind(
            crate::settings::key::YTDLP_EXTRACTOR_ARGS,
            &extractor_args,
            "text",
        )
        .build();
    advanced_media_group.add(&extractor_args);

    let subtitle_labels = crate::video::subtitle_language_labels();
    let subtitle_refs: Vec<&str> = subtitle_labels.iter().map(String::as_str).collect();
    let subtitle_lang = adw::ComboRow::builder()
        .title(gettext("Subtitles"))
        .subtitle(gettext("Download subtitles beside the video"))
        .model(&gtk4::StringList::new(&subtitle_refs))
        .build();
    bind_combo_row(
        &subtitle_lang,
        settings,
        crate::settings::key::SUBTITLE_LANGUAGE,
        crate::settings::AppSettings::subtitle_language,
        crate::video::subtitle_language_index,
        crate::video::subtitle_language_value,
    );
    video_quality_group.add(&subtitle_lang);
    let video_auth_group = adw::PreferencesGroup::builder()
        .title(gettext("Authentication"))
        .description(gettext("Age gates and member-only pages."))
        .build();
    let browser_labels = crate::video::cookies_browser_labels();
    let browser_refs: Vec<&str> = browser_labels.iter().map(String::as_str).collect();
    let browser_row = adw::ComboRow::builder()
        .title(gettext("Cookies from Browser"))
        .subtitle(gettext("Reads this browser's profile directly"))
        .model(&gtk4::StringList::new(&browser_refs))
        .build();
    bind_combo_row(
        &browser_row,
        settings,
        crate::settings::key::COOKIES_BROWSER,
        crate::settings::AppSettings::cookies_browser,
        crate::video::cookies_browser_index,
        crate::video::cookies_browser_value,
    );
    video_auth_group.add(&browser_row);
    let cookies_override_row =
        crate::install_help::command_row(&video_auth_group, &gettext("Grant browser access"), "");
    let override_app_id =
        std::env::var("FLATPAK_ID").unwrap_or_else(|_| "io.github.linuxuser67.Grab".to_string());
    cookies_override_row.set_tooltip_text(Some(&format!(
        "{} flatpak override --user --reset {override_app_id}",
        gettext(
            "For Chromium browsers, the override also grants keyring access, where they store their cookie keys. Remove overrides later with:"
        )
    )));
    cookies_override_row.set_visible(false);
    // Overrides apply at sandbox startup: a running app can never observe the
    // grant, so no live re-check — the companion row says to restart instead.
    let cookies_restart_row = adw::ActionRow::builder()
        .title(gettext("Restart Grab after running the command"))
        .activatable(false)
        .build();
    cookies_restart_row.set_visible(false);
    video_auth_group.add(&cookies_restart_row);
    sync_cookies_override_row(&cookies_override_row, &cookies_restart_row, settings);
    {
        let grant = cookies_override_row.downgrade();
        let restart = cookies_restart_row.downgrade();
        settings.connect_changed(Some(crate::settings::key::COOKIES_BROWSER), move |s, _| {
            if let (Some(grant), Some(restart)) = (grant.upgrade(), restart.upgrade()) {
                sync_cookies_override_row(&grant, &restart, s);
            }
        });
    }
    let video_post_group = adw::PreferencesGroup::builder()
        .title(gettext("Post-processing"))
        .description(gettext("Applied while finishing downloads"))
        .build();
    let embed_subs = adw::SwitchRow::builder()
        .title(gettext("Embed subtitles"))
        .subtitle(gettext("Mux downloaded subtitles into the video file"))
        .build();
    embed_subs.set_tooltip_text(Some(&gettext(
        "Applies to downloaded subtitles and captions forwarded by the browser extension",
    )));
    settings
        .bind(crate::settings::key::EMBED_SUBS, &embed_subs, "active")
        .build();
    video_post_group.add(&embed_subs);
    let sponsorblock = adw::SwitchRow::builder()
        .title(gettext("Remove sponsored segments"))
        .subtitle(gettext("Cut SponsorBlock-flagged sponsor segments"))
        .build();
    sponsorblock.set_tooltip_text(Some(&gettext(
        "Works where SponsorBlock has data, mostly YouTube",
    )));
    settings
        .bind(
            crate::settings::key::SPONSORBLOCK_REMOVE,
            &sponsorblock,
            "active",
        )
        .build();
    video_post_group.add(&sponsorblock);
    let sponsorblock_mark = adw::SwitchRow::builder()
        .title(gettext("Mark sponsored segments"))
        .subtitle(gettext(
            "Tag SponsorBlock-flagged sponsor segments as chapters",
        ))
        .build();
    sponsorblock_mark.set_tooltip_text(Some(&gettext(
        "Lets you skip sponsors with chapter navigation instead of cutting them",
    )));
    settings
        .bind(
            crate::settings::key::SPONSORBLOCK_MARK,
            &sponsorblock_mark,
            "active",
        )
        .build();
    // Removing segments makes marking them moot: grey the Mark row out
    // while Remove is on.
    sponsorblock
        .bind_property("active", &sponsorblock_mark, "sensitive")
        .invert_boolean()
        .sync_create()
        .build();
    video_post_group.add(&sponsorblock_mark);
    let embed_chapters = adw::SwitchRow::builder()
        .title(gettext("Embed chapters"))
        .subtitle(gettext("Write chapter markers into the finished file"))
        .build();
    embed_chapters.set_tooltip_text(Some(&gettext(
        "Players with chapter support let you jump between sections",
    )));
    settings
        .bind(
            crate::settings::key::EMBED_CHAPTERS,
            &embed_chapters,
            "active",
        )
        .build();
    video_post_group.add(&embed_chapters);
    let embed_thumbnail = adw::SwitchRow::builder()
        .title(gettext("Embed thumbnail"))
        .subtitle(gettext("Use the video thumbnail as cover art"))
        .build();
    embed_thumbnail.set_tooltip_text(Some(&gettext(
        "Players that show cover art display the video thumbnail",
    )));
    settings
        .bind(
            crate::settings::key::EMBED_THUMBNAIL,
            &embed_thumbnail,
            "active",
        )
        .build();
    video_post_group.add(&embed_thumbnail);
    // ComboRow holds an index, GSettings a string: sync both ways by hand
    // (same pattern as the subtitle language row).
    let remux_labels = crate::video::remux_video_labels();
    let remux_refs: Vec<&str> = remux_labels.iter().map(String::as_str).collect();
    let remux_row = adw::ComboRow::builder()
        .title(gettext("Remux video"))
        .subtitle(gettext(
            "Change the finished file's container without re-encoding",
        ))
        .model(&gtk4::StringList::new(&remux_refs))
        .build();
    remux_row.set_tooltip_text(Some(&gettext(
        "Useful when a player or editor dislikes the original container",
    )));
    bind_combo_row(
        &remux_row,
        settings,
        crate::settings::key::REMUX_VIDEO,
        crate::settings::AppSettings::remux_video,
        crate::video::remux_video_index,
        crate::video::remux_video_value,
    );
    video_post_group.add(&remux_row);
    let video_live_group = adw::PreferencesGroup::builder()
        .title(gettext("Live"))
        .description(gettext("Live stream recording"))
        .build();
    let live_from_start = adw::SwitchRow::builder()
        .title(gettext("Live from start"))
        .subtitle(gettext("Record live streams from the beginning"))
        .build();
    live_from_start.set_tooltip_text(Some(&gettext(
        "Needs the site to keep a replay; otherwise recording starts from the live edge",
    )));
    settings
        .bind(
            crate::settings::key::LIVE_FROM_START,
            &live_from_start,
            "active",
        )
        .build();
    video_live_group.add(&live_from_start);
    let video_tools_group = adw::PreferencesGroup::builder()
        .title(gettext("Support tools"))
        .description(gettext("yt-dlp and gallery-dl resolve media pages"))
        .build();
    let video_tools_row = adw::ActionRow::builder()
        .title(gettext("Media support tools"))
        // Subtitles carry version strings and raw install errors: plain text.
        .use_markup(false)
        .build();
    let video_tools_button = gtk4::Button::builder()
        .label(gettext("Install"))
        .valign(gtk4::Align::Center)
        .build();
    video_tools_row.set_activatable_widget(Some(&video_tools_button));
    video_tools_row.add_suffix(&video_tools_button);
    let video_tools_spin = adw::Spinner::new();
    video_tools_spin.set_visible(false);
    video_tools_row.add_suffix(&video_tools_spin);
    video_tools_group.add(&video_tools_row);
    // Nothing is probed on open: versions and updates are checked only when
    // the user presses Check for Updates.
    let tool_action = std::rc::Rc::new(std::cell::Cell::new(ToolAction::Install));
    let tool_probe_generation = std::rc::Rc::new(std::cell::Cell::new(0u64));
    // Keep the install/update distinction so the row can report the exact
    // tools changed after the operation completes.
    let pending_changes: std::rc::Rc<std::cell::RefCell<(Vec<String>, Vec<String>)>> =
        std::rc::Rc::new(std::cell::RefCell::new((Vec::new(), Vec::new())));
    // Start in the safe fresh-install state; the local presence probe below
    // switches to Check for Updates only when the core tools are present.
    video_tools_row.set_subtitle(&gettext("Not installed"));
    {
        let row_weak = video_tools_row.downgrade();
        let btn_weak = video_tools_button.downgrade();
        let spin_weak = video_tools_spin.downgrade();
        let dialog_weak = dialog.downgrade();
        let action = tool_action.clone();
        let generation = tool_probe_generation.clone();
        let pending = pending_changes.clone();
        let settings_b = settings.clone();
        video_tools_button.connect_clicked(move |_| {
            let (Some(row), Some(btn), Some(spin)) =
                (row_weak.upgrade(), btn_weak.upgrade(), spin_weak.upgrade())
            else {
                return;
            };
            // Do not let row activation bypass a pending presence probe.
            if !btn.is_sensitive() {
                return;
            }
            // Cancel any older local presence probe before starting an action.
            generation.set(generation.get().wrapping_add(1));
            if !crate::video_tools::in_flatpak() {
                let (row_b, btn_b, spin_b) = (row.clone(), btn.clone(), spin.clone());
                let dialog_b = dialog_weak.clone();
                let action_b = action.clone();
                let generation_b = generation.clone();
                crate::install_help::show(&btn, move || {
                    if dialog_b.upgrade().is_none() {
                        return;
                    }
                    refresh_video_tools(&row_b, &btn_b, &spin_b, &action_b, &generation_b, None);
                });
                return;
            }
            if action.get() == ToolAction::Check {
                // One user-initiated probe; see `ToolAction` for the Check→Update shape.
                let (row_b, btn_b, spin_b) = (row.clone(), btn.clone(), spin.clone());
                let dialog_b = dialog_weak.clone();
                let action_b = action.clone();
                let pending_b = pending.clone();
                let settings_c = settings_b.clone();
                *pending_b.borrow_mut() = (Vec::new(), Vec::new());
                btn.set_sensitive(false);
                spin.set_visible(true);
                row.set_subtitle(&gettext("Checking for updates…"));
                gtk4::glib::spawn_future_local(async move {
                    // The update probe cannot go through the proxy: a proxied check
                    // would leak the machine IP to GitHub, so skip loudly.
                    let proxied = update_check_proxied(
                        crate::download::DownloadOptions::from_settings(&settings_c).proxy_config(),
                    );
                    if proxied {
                        if dialog_b.upgrade().is_none() {
                            return;
                        }
                        spin_b.set_visible(false);
                        row_b.set_subtitle(&gettext(
                            "Update checks are skipped while a proxy is configured",
                        ));
                        btn_b.set_sensitive(true);
                        return;
                    }
                    // Probe installed versions off-thread, then ask each managed
                    // tool's upstream for a newer stable release: yt-dlp/yt-dlp,
                    // denoland/deno, and mikf/gallery-dl on Codeberg.
                    let dirs = crate::video_tools::tool_search_dirs();
                    let (yt, deno, gdl) = tokio::join!(
                        inspect_tool_version("yt-dlp", "--version", &dirs),
                        inspect_tool_version("deno", "--version", &dirs),
                        inspect_tool_version("gallery-dl", "--version", &dirs),
                    );
                    let installed = Some((yt, deno, gdl));
                    // Upstream tags come from the update cache: a click reuses a
                    // check from the last 15 minutes. The lookups run on Grab's
                    // Tokio runtime inside update_cache, never on this GLib task.
                    let max_age = crate::update_cache::MANUAL_MAX_AGE_SECS;
                    let latest = crate::update_cache::latest(max_age).await;
                    let yt_tag = latest.ytdlp;
                    let deno_tag = latest.deno;
                    let gdl_tag = latest.gallerydl;
                    let gdl_digest = latest.gallerydl_digest;
                    // Grab's own gallery-dl is judged by its bytes, read off-thread.
                    let gdl_managed =
                        gio::spawn_blocking(crate::gallery_tools::managed_gallerydl_sha)
                            .await
                            .unwrap_or(None);
                    let gdl_needs_update = crate::gallery_tools::gallerydl_needs_update(
                        gdl_managed.as_ref().map(|m| m.as_deref()),
                        gdl_digest.as_deref(),
                    );
                    if dialog_b.upgrade().is_none() {
                        return;
                    }
                    spin_b.set_visible(false);
                    let mut updates: Vec<String> = Vec::new();
                    let mut missing: Vec<String> = Vec::new();
                    let mut current: Vec<String> = Vec::new();
                    let mut timed_out: Vec<String> = Vec::new();
                    let mut indeterminate = installed.is_none();
                    if let Some((yt, deno, gdl)) = installed {
                        // Presence is independent for each binary. In particular,
                        // resolve_libraries() must not hide all missing tools just
                        // because a fresh profile has no yt-dlp yet.
                        match (yt.as_ref(), yt_tag.as_deref()) {
                            (Some((_, Ok(installed))), Some(tag))
                                if crate::video_tools::tool_update_available(installed, tag) =>
                            {
                                updates.push(format!(
                                    "yt-dlp {} → {}",
                                    installed.trim(),
                                    tag.trim()
                                ));
                            }
                            (Some((_, Ok(installed))), Some(_)) => {
                                current.push(format!("yt-dlp {}", installed.trim()));
                            }
                            (Some((_, Ok(_))), None) => indeterminate = true,
                            (Some((_, Err(crate::video_tools::ToolProbeError::Timeout))), _) => {
                                timed_out.push("yt-dlp".to_string());
                                indeterminate = true;
                            }
                            (Some(_), _) => indeterminate = true,
                            (None, _) => missing.push("yt-dlp".to_string()),
                        }
                        // Optional tools are offered for installation whenever
                        // absent, even if their latest-release lookup is offline.
                        match (deno.as_ref(), deno_tag.as_deref()) {
                            (Some((_, Ok(installed))), Some(tag))
                                if crate::video_tools::tool_update_available(installed, tag) =>
                            {
                                updates.push(format!("deno {} → {}", installed.trim(), tag.trim()));
                            }
                            (Some((_, Ok(installed))), Some(_)) => {
                                current.push(format!("Deno {}", installed.trim()));
                            }
                            (Some((_, Ok(_))), None) => indeterminate = true,
                            (Some((_, Err(crate::video_tools::ToolProbeError::Timeout))), _) => {
                                timed_out.push("Deno".to_string());
                                indeterminate = true;
                            }
                            (Some(_), _) => indeterminate = true,
                            (None, _) => missing.push(TOOL_DENO.to_string()),
                        }
                        match (gdl.as_ref(), gdl_tag.as_deref()) {
                            (Some((_, Ok(installed))), Some(tag)) if gdl_needs_update => {
                                updates.push(format!(
                                    "gallery-dl {} → {}",
                                    installed.trim(),
                                    tag.trim()
                                ));
                            }
                            (Some((_, Ok(installed))), Some(_)) => {
                                current.push(format!("gallery-dl {}", installed.trim()));
                            }
                            (Some((_, Ok(_))), None) => indeterminate = true,
                            (Some((_, Err(crate::video_tools::ToolProbeError::Timeout))), _) => {
                                timed_out.push("gallery-dl".to_string());
                                indeterminate = true;
                            }
                            (Some(_), _) => indeterminate = true,
                            (None, _) => missing.push(TOOL_GALLERY_DL.to_string()),
                        }
                    }
                    if !missing.is_empty() || !updates.is_empty() {
                        // Combine missing and updates: the install popup handles
                        // both (installs missing, updates the rest).
                        let update_names: Vec<String> = updates
                            .iter()
                            .filter_map(|update| {
                                update.split_whitespace().next().map(str::to_string)
                            })
                            .collect();
                        *pending_b.borrow_mut() = (missing.clone(), update_names);
                        // Build subtitle: "Not installed: ..." and/or
                        // "Update available: ..."
                        let mut parts: Vec<String> = Vec::new();
                        if !missing.is_empty() {
                            parts.push(
                                gettext("Not installed: {list}")
                                    .replace("{list}", &missing.join(", ")),
                            );
                        }
                        if !updates.is_empty() {
                            parts.push(
                                gettext("Update available: {list}")
                                    .replace("{list}", &updates.join(", ")),
                            );
                        }
                        if !timed_out.is_empty() {
                            parts.push(
                                gettext("Timed out checking: {list}")
                                    .replace("{list}", &timed_out.join(", ")),
                            );
                        }
                        row_b.set_subtitle(&parts.join(" • "));
                        // Button says "Install" if anything is missing (you can't
                        // update what isn't there), else "Update".
                        if !missing.is_empty() {
                            btn_b.set_label(&gettext("Install"));
                        } else {
                            btn_b.set_label(&gettext("Update"));
                        }
                        action_b.set(ToolAction::Update);
                    } else if !timed_out.is_empty() {
                        row_b.set_subtitle(
                            &gettext("Timed out checking: {list}")
                                .replace("{list}", &timed_out.join(", ")),
                        );
                        btn_b.set_label(&gettext("Check for Updates"));
                        action_b.set(ToolAction::Check);
                    } else if !indeterminate {
                        row_b.set_subtitle(
                            &gettext("Up to date • {list}").replace("{list}", &current.join(" • ")),
                        );
                        btn_b.set_label(&gettext("Check for Updates"));
                        action_b.set(ToolAction::Check);
                    } else {
                        row_b.set_subtitle(&gettext("Couldn't check for updates"));
                        btn_b.set_label(&gettext("Check for Updates"));
                        action_b.set(ToolAction::Check);
                    }
                    btn_b.set_sensitive(true);
                });
                return;
            }
            let (row_stage, row_err, row_ok) = (row.clone(), row.clone(), row.clone());
            let (dialog_stage, dialog_err, dialog_ok) = (
                dialog_weak.clone(),
                dialog_weak.clone(),
                dialog_weak.clone(),
            );
            let (btn_b, spin_b, action_b) = (btn.clone(), spin.clone(), action.clone());
            let generation_ok = generation.clone();
            let (tools_to_install, tools_to_update) = pending.borrow().clone();
            let operation = if action.get() == ToolAction::Update && tools_to_install.is_empty() {
                crate::install_progress::ToolOperation::Update
            } else {
                crate::install_progress::ToolOperation::Install
            };
            let tools_to_update_for_error = tools_to_update.clone();
            let mut selected_tools = tools_to_install;
            selected_tools.extend(tools_to_update.iter().cloned());
            // For updates, install only the missing or outdated tools.
            // For a fresh install, None selects all support tools.
            let tools_filter = if action.get() == ToolAction::Update {
                Some(crate::install_progress::parse_tool_ids(selected_tools))
            } else {
                None
            };
            crate::install_progress::run(
                &btn,
                operation,
                move |stage| {
                    if dialog_stage.upgrade().is_some() {
                        row_stage.set_subtitle(&stage);
                    }
                },
                move |error, completed| {
                    if dialog_err.upgrade().is_none() {
                        return;
                    }
                    let summary = crate::install_progress::summarize_changes(
                        &completed,
                        &tools_to_update_for_error,
                    );
                    let subtitle = if completed.is_empty() {
                        error
                    } else {
                        format!("{summary} • {error}")
                    };
                    row_err.set_subtitle(&subtitle);
                },
                move |completed| {
                    if dialog_ok.upgrade().is_none() {
                        return;
                    }
                    let summary =
                        crate::install_progress::summarize_changes(&completed, &tools_to_update);
                    refresh_video_tools(
                        &row_ok,
                        &btn_b,
                        &spin_b,
                        &action_b,
                        &generation_ok,
                        Some(summary),
                    );
                },
                tools_filter,
            );
        });
    }
    // Do not make a fresh Flatpak-data profile ask for updates before its tools
    // exist. This is a local executable-presence check, not an upstream lookup.
    refresh_video_tools(
        &video_tools_row,
        &video_tools_button,
        &video_tools_spin,
        &tool_action,
        &tool_probe_generation,
        None,
    );
    video_page.add(&video_quality_group);
    video_page.add(&video_auth_group);
    video_page.add(&video_tools_group);
    (video_page, video_post_group, video_live_group)
}

/// Whether the update check must skip its upstream lookups: a configured
/// proxy is skipped because a proxied check would leak the machine IP, and
/// a resolution error in manual mode must skip the same way rather than
/// falling through to a direct connection.
fn update_check_proxied(config: Result<Option<crate::net_types::ResolvedProxy>, String>) -> bool {
    // Manual mode errors here; treat Err like a configured proxy so the
    // check skips loudly instead of leaking the machine IP directly.
    config.map(|proxy| proxy.is_some()).unwrap_or(true)
}

#[cfg(test)]
mod update_check_proxied_tests {
    use super::update_check_proxied;

    #[test]
    fn update_check_skips_when_manual_proxy_resolution_fails() {
        assert!(
            update_check_proxied(Err("empty manual proxy host".to_string())),
            "a failed manual-proxy resolution must skip loudly, not contact upstreams directly"
        );
        assert!(!update_check_proxied(Ok(None)), "direct mode still checks");
    }
}

#[cfg(test)]
mod extension_links_tests {
    use super::extension_links;
    use gettextrs::gettext;

    #[test]
    fn firefox_button_opens_mozilla_addons() {
        let links = extension_links();
        assert_eq!(links[0].0, gettext("Firefox"), "Firefox button label");
        assert_eq!(
            links[0].1, "https://addons.mozilla.org/en-US/firefox/addon/grab-extension/",
            "Firefox installs from Mozilla Add-ons"
        );
    }

    #[test]
    fn chromium_button_opens_latest_release() {
        let links = extension_links();
        assert_eq!(links[1].0, gettext("Chromium"), "Chromium button label");
        assert_eq!(
            links[1].1, "https://github.com/Linuxuser67/Grab-browser-extension/releases/latest",
            "Chromium browsers install from GitHub releases"
        );
    }

    #[test]
    fn labels_and_urls_are_present() {
        for (label, url) in extension_links() {
            assert!(!label.is_empty(), "every install button needs a label");
            assert!(url.starts_with("https://"), "{url} must use https");
        }
    }
}
