use super::*;

#[test]
#[ignore = "needs a display; run under Xvfb (see ci.yml)"]
fn collection_actions_keep_queue_all_as_the_only_suggested_action() {
    gtk4::init().expect("gtk::init (run under Xvfb)");

    let controls = build_url_controls();

    assert!(
        !controls.select_files_btn.has_css_class("suggested-action"),
        "Select files is a secondary action"
    );
    assert!(
        controls.add_btn.has_css_class("suggested-action"),
        "Queue all remains the primary action"
    );
}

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
    let live_source = (
        live_url.to_string(),
        "https://live.example/page".to_string(),
    );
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
    pending
        .borrow_mut()
        .push_back(("https://example.test/c".to_string(), None, Vec::new(), None));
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
            Ok::<DownloadItem, String>(DownloadItem::new(1, "https://example.com/f", "f", "/dl"))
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

#[cfg(test)]
mod extracted_test_clusters {
    use super::*;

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
}
