#![allow(clippy::unwrap_used)]

use super::*;
use crossterm::event::{KeyCode, KeyModifiers};
use spotuify_core::MediaKind;
use spotuify_core::{ProviderDescriptor, TransportCaps, UriScheme};

/// Guards the terminal capability query. A query nobody answers leaks a
/// thread blocked on stdin that later eats a keystroke and restores the
/// pre-TUI termios, so the cost of a wrong "safe" here is a dead TUI.
#[test]
fn the_terminal_query_is_skipped_wherever_nothing_would_answer() {
    // Explicit opt-out wins over everything, including a healthy terminal.
    assert!(!query_is_safe(Some("1"), true, Some("xterm-kitty"), None));
    assert!(!query_is_safe(
        Some("TRUE"),
        true,
        Some("xterm-kitty"),
        None
    ));
    assert!(query_is_safe(Some("0"), true, Some("xterm-kitty"), None));
    assert!(query_is_safe(Some(""), true, Some("xterm-kitty"), None));

    // Piped stdin: nothing will ever send the reply the parser waits for.
    assert!(!query_is_safe(None, false, Some("xterm-kitty"), None));

    // tmux is decided by whether a client can actually see this window,
    // and that decision has to beat the `TERM=screen-*` tmux sets by
    // default. A non-answer is not a yes.
    assert!(query_is_safe(
        None,
        true,
        Some("screen-256color"),
        Some(TmuxProbe::Visible)
    ));
    assert!(!query_is_safe(
        None,
        true,
        Some("screen-256color"),
        Some(TmuxProbe::NotVisible)
    ));
    assert!(!query_is_safe(
        None,
        true,
        Some("screen-256color"),
        Some(TmuxProbe::Unknown)
    ));

    // GNU screen outside tmux has no graphics passthrough to detect.
    assert!(!query_is_safe(None, true, Some("screen.xterm"), None));

    // The ordinary case still asks.
    assert!(query_is_safe(None, true, Some("xterm-kitty"), None));
    assert!(query_is_safe(None, true, None, None));
}

/// Which constructor each outcome picks.
///
/// Worth its own assertion because the two fallbacks are indistinguishable
/// from the outside in a test environment — with no tmux and no
/// `ITERM_SESSION_ID`, `from_fontsize` and `halfblocks` both hand back
/// Halfblocks at (10, 20). Inspecting the built `Picker` would pass either
/// way.
#[test]
fn a_tmux_that_did_not_answer_gets_no_guesses_read_out_of_its_environment() {
    // A safe query beats everything: it is the only accurate answer.
    assert_eq!(picker_source(true, None), PickerSource::Query);
    assert_eq!(
        picker_source(true, Some(TmuxProbe::Visible)),
        PickerSource::Query
    );

    // tmux answered, so its environment breadcrumbs describe a session we
    // just confirmed. Read them.
    assert_eq!(
        picker_source(false, Some(TmuxProbe::NotVisible)),
        PickerSource::Environment
    );
    // Not in tmux at all: nothing to distrust.
    assert_eq!(picker_source(false, None), PickerSource::Environment);

    // tmux is not talking to us, so TERM/ITERM_SESSION_ID describe a
    // session we cannot confirm. Guess nothing.
    assert_eq!(
        picker_source(false, Some(TmuxProbe::Unknown)),
        PickerSource::Plain
    );
}

/// A stand-in `tmux` that behaves the way the probe has to cope with.
///
/// Written to its own directory and invoked by absolute path rather than
/// dropped on `PATH`: `PATH` is process-global, so mutating it would race
/// every other test in this binary.
struct FakeTmux {
    dir: tempfile::TempDir,
}

impl FakeTmux {
    /// `body` is the shell the fake runs.
    fn new(body: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tmux");
        std::fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = warm-up ] && exit 0\n{body}\n"),
        )
        .expect("write fake tmux");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake tmux");
            let status = std::process::Command::new(&path)
                .arg("warm-up")
                .status()
                .expect("warm up fake tmux");
            assert!(status.success(), "fake tmux warm-up failed: {status}");
        }
        Self { dir }
    }

    fn program(&self) -> String {
        self.dir.path().join("tmux").to_string_lossy().into_owned()
    }

    /// PIDs still alive whose command line names this fake. The tempdir
    /// name is unique per fake, so this cannot pick up another test's.
    fn strays(&self) -> String {
        let output = std::process::Command::new("pgrep")
            .args(["-f", &self.program()])
            .output()
            .expect("pgrep");
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[cfg(unix)]
fn answer_for_pane_7(clients: u32) -> String {
    format!(
        "[ \"$*\" = 'display-message -p -t %7 #{{window_active_clients}}' ] || exit 64\necho {clients}"
    )
}

#[cfg(unix)]
#[tokio::test]
async fn the_tmux_probe_does_not_guess_which_pane_invoked_it() {
    let watched = FakeTmux::new("echo 1");
    for pane in [
        None,
        Some(""),
        Some("%"),
        Some("1"),
        Some("q:0"),
        Some("%7x"),
    ] {
        assert_eq!(
            tmux_window_visibility(&watched.program(), pane).await,
            TmuxProbe::Unknown,
            "TMUX_PANE={pane:?}"
        );
    }
}

/// The probe drives a real child process, so the timeout, `kill_on_drop`,
/// and the reply parsing are all live here. Asserting only on the pure
/// `query_is_safe` would stay green with the bound removed entirely.
#[cfg(unix)]
#[tokio::test]
async fn the_tmux_probe_is_bounded_and_leaves_no_child_behind() {
    // A wedged server: never answers, never exits.
    //
    // `exec tail -f "$0"` rather than `sleep`: exec means the fake IS the
    // process the probe spawned (no grandchild to muddy the count), and
    // `$0` puts this fake's unique path in the blocked process's command
    // line, which is what `strays()` looks for. A `sleep` grandchild would
    // carry neither, and the leak assertion below would pass vacuously.
    let hung = FakeTmux::new(r#"exec tail -f "$0""#);
    let start = std::time::Instant::now();
    let watcher = {
        let program = hung.program();
        tokio::spawn(async move {
            for _ in 0..40 {
                let output = std::process::Command::new("pgrep")
                    .args(["-f", &program])
                    .output()
                    .expect("pgrep");
                let pids = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !pids.is_empty() {
                    return Some(pids);
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            None
        })
    };
    let verdict = tmux_window_visibility(&hung.program(), Some("%7")).await;
    let elapsed = start.elapsed();
    let spawned_pid = watcher.await.expect("pid watcher");

    assert_eq!(
        verdict,
        TmuxProbe::Unknown,
        "a tmux that never answers must not read as visible"
    );
    assert!(
        elapsed < TMUX_PROBE_TIMEOUT * 4,
        "probe took {elapsed:?}, which is past its {TMUX_PROBE_TIMEOUT:?} bound"
    );
    // Sanity: the fake really was running, or the leak check below proves
    // nothing.
    assert!(
        spawned_pid.is_some(),
        "the hung fake never started, so this test cannot see a leak"
    );
    // kill_on_drop reaps asynchronously; give it a moment before judging.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        hung.strays(),
        "",
        "the timed-out probe left {} running",
        spawned_pid.unwrap_or_default()
    );

    // A clean "nobody is watching". The fakes answer only the target and
    // format string the probe is supposed to ask for, so dropping `-t` or
    // swapping back to `#{session_attached}` turns every clean answer into
    // `Unknown`.
    let idle = FakeTmux::new(&answer_for_pane_7(0));
    assert_eq!(
        tmux_window_visibility(&idle.program(), Some("%7")).await,
        TmuxProbe::NotVisible
    );

    // A clean "someone is watching".
    let watched = FakeTmux::new(&answer_for_pane_7(1));
    assert_eq!(
        tmux_window_visibility(&watched.program(), Some("%7")).await,
        TmuxProbe::Visible
    );

    // Answered, but with something we cannot read: not a yes.
    let babbling = FakeTmux::new("echo not-a-number");
    assert_eq!(
        tmux_window_visibility(&babbling.program(), Some("%7")).await,
        TmuxProbe::Unknown
    );

    // Answered with a failure status: not a yes either.
    let failing = FakeTmux::new("exit 1");
    assert_eq!(
        tmux_window_visibility(&failing.program(), Some("%7")).await,
        TmuxProbe::Unknown
    );

    // No binary at all — the common non-tmux case — must not hang.
    assert_eq!(
        tmux_window_visibility("/nonexistent/spotuify-no-such-tmux", Some("%7")).await,
        TmuxProbe::Unknown
    );
}

/// Build an empty `RefreshSnapshot` for tests that only care about
/// a single field. Keeps tests insulated from `RefreshSnapshot`
/// shape churn — when we add or drop a poll-only field, only this
/// helper needs updating.
fn empty_refresh_snapshot() -> RefreshSnapshot {
    RefreshSnapshot {
        playlists: None,
        library: None,
        recent: None,
        doctor: None,
        cache_status: None,
        logs: None,
        operations: None,
        lyrics: None,
        lyrics_error: None,
        lyrics_error_track_uri: None,
        library_refresh_attempted: false,
        errors: Vec::new(),
        elapsed_ms: 0,
    }
}

fn auth_session(state: AuthSessionState) -> AuthSessionData {
    AuthSessionData {
        session_id: spotuify_protocol::AuthSessionId::new_v7(),
        provider: ProviderId::new("spotify").unwrap(),
        method: "dev_app".to_string(),
        state,
        created_at_ms: 1,
        expires_at_ms: 2,
    }
}

fn test_app() -> App {
    App {
        playback: Playback::default(),
        queue: Queue::default(),
        devices: Vec::new(),
        provider_catalog: None,
        playlists: Vec::new(),
        inaccessible_playlist_ids: HashSet::new(),
        last_played: None,
        recent_items: Vec::new(),
        library_items: Vec::new(),
        playlist_tracks: Vec::new(),
        search_results: Vec::new(),
        search_version: 0,
        search_provider: None,
        search_source: spotuify_protocol::SearchSourceData::legacy_default_remote(),
        search_panes: std::collections::HashMap::new(),
        search_user_steered: false,
        is_searching: false,
        action_in_flight: false,
        screen: Screen::Player,
        search_query: String::new(),
        search_input_active: false,
        list_filter_query: String::new(),
        list_filter_active: false,
        selected: 0,
        playlist_selected: 0,
        selected_playlist_id: None,
        selected_playlist_name: None,
        selected_podcast_show_uri: None,
        selected_podcast_show_name: None,
        podcast_episodes: Vec::new(),
        podcasts_loading: false,
        podcasts_error: None,
        toast: None,
        notifications: Vec::new(),
        reminders: Vec::new(),
        history_sessions: Vec::new(),
        history_loading: false,
        history_error: None,
        search_sort: SearchSortData::Relevance,
        search_kind_filter: None,
        error: None,
        active_provider_policies: std::collections::BTreeMap::new(),
        dismissed_provider_policies: HashSet::new(),
        last_progress_tick: Instant::now(),
        awaiting_track_change_until: None,
        current_art_url: None,
        cover: None,
        palette: UiPalette::default(),
        selected_art_url: None,
        selected_art_cover: None,
        playback_updated_at: None,
        provider_policy_updated_at: None,
        latest_seed_generation: 0,
        latest_seed_requested_generation: 0,
        queue_updated_at: None,
        devices_updated_at: None,
        playback_known: false,
        started_at: Instant::now(),
        auth_revoked_observed: false,
        pending_auth_modal_until: None,
        picker: Picker::halfblocks(),
        spotifyd_status: None,
        is_syncing: false,
        last_sync: None,
        last_library_sync: None,
        show_help: false,
        eq: EqSettings::default(),
        eq_applied: false,
        eq_limiting: EqLimiting::IDLE,
        eq_overlay: None,
        eq_pending: None,
        help_query: String::new(),
        command_palette: CommandPalette::default(),
        marked_uris: HashSet::new(),
        mark_anchor: None,
        playlist_marked_positions: HashSet::new(),
        playlist_marks_playlist_id: None,
        player_large: true,
        right_rail: RightRailMode::Hidden,
        fullscreen_panel: None,
        viz_enabled: false,
        viz_configured_source: spotuify_protocol::VizSourceKindData::Auto,
        viz_active_source: spotuify_protocol::VizActiveSource::None,
        spectrum_bands: [0.0; 12],
        spectrum_waveform: Vec::new(),
        spectrum_peak: 0.0,
        viz_color_scheme: "spotify-green".to_string(),
        viz_style: spotuify_protocol::DEFAULT_VIZ_STYLE.to_string(),
        viz_states: std::array::from_fn(|_| {
            std::cell::RefCell::new(crate::widgets::viz::VizState::default())
        }),
        viz_style_picker: None,
        theme: spotuify_core::ThemeSpec::terminal_default(),
        theme_picker: None,
        viz_last_frame_at: None,
        viz_hint: None,
        viz_backend_kind: None,
        diagnostics_report: None,
        cache_status: None,
        diagnostics_logs: Vec::new(),
        lyrics: None,
        lyrics_track_uri: None,
        lyrics_failed_track_uri: None,
        lyrics_offset_ms: 0,
        lyrics_loading: false,
        lyrics_error: None,
        confirm_modal: None,
        playlist_picker: None,
        device_picker: None,
        audio_output_picker: None,
        reminder_picker: None,
        bookmarks: Vec::new(),
        bookmark_note: None,
        login_modal: None,
        operations: Vec::new(),
        operations_cursor: 0,
        pending_receipts: Vec::new(),
        banner: None,
        binary_fingerprint: None,
        update_available: false,
        restart_daemon_on_exit: false,
        artist_view: None,
        refresh_requested: false,
        undecodable_event_warned_at: std::collections::HashMap::new(),
        pending_g: false,
        hit_map: std::cell::RefCell::new(crate::hit::HitMap::default()),
    }
}

fn provider_catalog(capabilities: ProviderCaps) -> ProviderCatalog {
    let id = ProviderId::new("fake").expect("valid test provider id");
    ProviderCatalog {
        default_provider: Some(id.clone()),
        providers: vec![ProviderDescriptor {
            id,
            uri_scheme: UriScheme::Fake,
            display_name: "Fake".to_string(),
            capabilities,
            is_default: true,
        }],
    }
}

fn test_artist_view(is_followed: Option<bool>) -> ArtistViewState {
    ArtistViewState {
        artist_uri: "fake:artist:one".to_string(),
        artist_name: "Artist One".to_string(),
        albums: Vec::new(),
        album_selected: 0,
        album_tracks: Vec::new(),
        track_selected: 0,
        focus: ArtistViewSide::Albums,
        loading_albums: false,
        loading_tracks: false,
        error: None,
        library_only: false,
        is_followed,
        pending_album_uri: None,
        top_tracks: Vec::new(),
        top_selected: 0,
        top_tracks_state: TopTracksState::Loading,
    }
}

fn top_track(name: &str) -> MediaItem {
    MediaItem {
        uri: format!("fake:track:{name}"),
        name: name.to_string(),
        kind: MediaKind::Track,
        album: Some("Greatest".to_string()),
        ..Default::default()
    }
}

#[test]
fn artist_top_tracks_fill_the_popular_pane_for_the_open_artist_only() {
    let mut app = test_app();
    app.artist_view = Some(test_artist_view(None));

    app.apply_async_result(AsyncResult::ArtistTopTracks {
        artist_uri: "fake:artist:other".to_string(),
        result: Ok(vec![top_track("stale")]),
    });
    let view = app.artist_view.as_ref().unwrap();
    assert_eq!(view.top_tracks_state, TopTracksState::Loading);
    assert!(
        view.top_tracks.is_empty(),
        "a late result for another artist is dropped"
    );

    app.apply_async_result(AsyncResult::ArtistTopTracks {
        artist_uri: "fake:artist:one".to_string(),
        result: Ok(vec![top_track("a"), top_track("b")]),
    });
    let view = app.artist_view.as_ref().unwrap();
    assert_eq!(view.top_tracks_state, TopTracksState::Loaded);
    assert_eq!(view.top_tracks.len(), 2);
    assert!(view.popular_focusable());
}

#[test]
fn artist_top_tracks_failure_stays_out_of_the_discography() {
    let mut app = test_app();
    let mut view = test_artist_view(None);
    view.albums = vec![MediaItem {
        uri: "fake:album:one".to_string(),
        kind: MediaKind::Album,
        ..Default::default()
    }];
    view.focus = ArtistViewSide::Popular;
    app.artist_view = Some(view);

    app.apply_async_result(AsyncResult::ArtistTopTracks {
        artist_uri: "fake:artist:one".to_string(),
        result: Err("session offline".to_string()),
    });
    let view = app.artist_view.as_ref().unwrap();
    assert_eq!(
        view.top_tracks_state,
        TopTracksState::Failed("session offline".to_string())
    );
    assert_eq!(
        view.error, None,
        "album errors belong to the albums request"
    );
    assert_eq!(view.albums.len(), 1);
    assert_eq!(
        view.focus,
        ArtistViewSide::Albums,
        "focus leaves the empty pane"
    );
}

#[test]
fn popular_joins_the_focus_cycle_only_when_it_has_tracks() {
    let mut view = test_artist_view(None);
    view.focus = ArtistViewSide::Tracks;
    assert_eq!(view.cycle_focus(true), ArtistViewSide::Albums);

    view.top_tracks = vec![top_track("a")];
    view.top_tracks_state = TopTracksState::Loaded;
    assert_eq!(view.cycle_focus(true), ArtistViewSide::Popular);
    view.focus = ArtistViewSide::Popular;
    assert_eq!(view.cycle_focus(true), ArtistViewSide::Albums);
    assert_eq!(view.cycle_focus(false), ArtistViewSide::Tracks);
}

#[test]
fn artist_top_tracks_need_an_advertising_daemon() {
    let mut app = test_app();
    assert!(
        !app.supports_artist_top_tracks("fake:artist:one"),
        "no catalog means an older daemon that predates the request"
    );

    app.provider_catalog = Some(provider_catalog(ProviderCaps::default()));
    assert!(!app.supports_artist_top_tracks("fake:artist:one"));

    app.provider_catalog = Some(provider_catalog(ProviderCaps {
        extras: spotuify_core::ProviderExtrasCaps {
            artist_top_tracks: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    assert!(app.supports_artist_top_tracks("fake:artist:one"));
}

#[tokio::test]
async fn popular_tracks_play_and_queue_like_album_tracks() {
    let mut app = test_app();
    let mut view = test_artist_view(None);
    view.top_tracks = vec![top_track("first"), top_track("second")];
    view.top_tracks_state = TopTracksState::Loaded;
    view.focus = ArtistViewSide::Popular;
    app.artist_view = Some(view);
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('j')), &tx).expect("move down");
    assert_eq!(app.artist_view.as_ref().unwrap().top_selected, 1);

    handle_key(&mut app, key(KeyCode::Char('e')), &tx).expect("queue");
    assert_eq!(app.toast, Some(Toast::info("Queued second")));
    assert!(app.artist_view.is_some(), "queueing keeps the view open");

    handle_key(&mut app, key(KeyCode::Enter), &tx).expect("play");
    assert_eq!(app.toast, Some(Toast::info("Playing second")));
    assert!(
        app.artist_view.is_none(),
        "playing closes the view, like album tracks"
    );
}

fn two_provider_catalog(
    default_capabilities: ProviderCaps,
    secondary_capabilities: ProviderCaps,
) -> ProviderCatalog {
    let default = ProviderId::new("default").unwrap();
    ProviderCatalog {
        default_provider: Some(default.clone()),
        providers: vec![
            ProviderDescriptor {
                id: default,
                uri_scheme: UriScheme::new("default").unwrap(),
                display_name: "Default".to_string(),
                capabilities: default_capabilities,
                is_default: true,
            },
            ProviderDescriptor {
                id: ProviderId::new("secondary").unwrap(),
                uri_scheme: UriScheme::new("secondary").unwrap(),
                display_name: "Secondary".to_string(),
                capabilities: secondary_capabilities,
                is_default: false,
            },
        ],
    }
}

fn playlist_add_capabilities() -> ProviderCaps {
    ProviderCaps {
        playlists: spotuify_core::PlaylistCaps {
            add: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn missing_catalog_preserves_legacy_action_availability() {
    let app = test_app();

    assert!(app.action_supported(TuiAction::OpenSearch));
    assert!(app.action_supported(TuiAction::PlaySelected));
    assert!(app.action_supported(TuiAction::OpenDevicePicker));
}

#[test]
fn internal_resource_capabilities_follow_the_default_provider() {
    let mut app = test_app();
    app.provider_catalog = Some(two_provider_catalog(
        ProviderCaps::default(),
        ProviderCaps::default(),
    ));

    let provider = app
        .provider_descriptor_for_resource(Some(LIKED_SONGS_CONTEXT))
        .unwrap();
    assert_eq!(provider.id.as_str(), "default");
}

#[test]
fn explicit_empty_catalog_blocks_and_hides_provider_actions() {
    let mut app = test_app();
    app.provider_catalog = Some(ProviderCatalog::default());
    let (tx, _rx) = mpsc::unbounded_channel();

    assert!(app.action_supported(TuiAction::OpenSearch));
    assert_eq!(
        app.search_route(),
        (spotuify_protocol::SearchSourceData::Local, None)
    );
    assert!(!app.action_supported(TuiAction::PlaySelected));
    assert!(!apply_tui_action(&mut app, TuiAction::PlaySelected, &tx).unwrap());
    assert_eq!(
        app.toast.as_deref(),
        Some("Play Selected is not supported by selected provider")
    );

    apply_tui_action(&mut app, TuiAction::OpenCommandPalette, &tx).unwrap();
    let visible = app.command_palette.visible_commands();
    assert!(visible
        .iter()
        .any(|command| command.id == TuiAction::OpenSearch));
    assert!(!visible.iter().any(|command| {
        matches!(
            command.id,
            TuiAction::PlaySelected | TuiAction::OpenDevicePicker
        )
    }));
}

#[test]
fn tab_navigation_skips_capability_blocked_provider_screens() {
    let mut app = test_app();
    app.provider_catalog = Some(ProviderCatalog::default());
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Tab), &tx).unwrap();

    assert_eq!(app.screen, Screen::Search);
}

#[test]
fn local_only_provider_routes_search_to_its_cache_partition() {
    let mut app = test_app();
    let id = ProviderId::new("fake").unwrap();
    app.provider_catalog = Some(provider_catalog(ProviderCaps::default()));

    assert_eq!(
        app.search_route(),
        (spotuify_protocol::SearchSourceData::Local, Some(id.clone()))
    );

    let mut capabilities = ProviderCaps::default();
    capabilities.search.remote = true;
    capabilities.search.kinds = vec![MediaKind::Track];
    app.provider_catalog = Some(provider_catalog(capabilities));
    assert_eq!(
        app.search_route(),
        (
            spotuify_protocol::SearchSourceData::Remote(id.clone()),
            Some(id)
        )
    );
}

#[test]
fn search_kind_filter_cycles_only_advertised_provider_kinds() {
    let mut app = test_app();
    let mut capabilities = ProviderCaps::default();
    capabilities.search.remote = true;
    capabilities.search.kinds = vec![MediaKind::Album, MediaKind::Track];
    app.provider_catalog = Some(provider_catalog(capabilities));
    app.search_source = app.search_route().0;

    app.cycle_search_kind_filter();
    assert_eq!(app.search_kind_filter, Some(MediaKind::Track));
    app.cycle_search_kind_filter();
    assert_eq!(app.search_kind_filter, Some(MediaKind::Album));
    app.cycle_search_kind_filter();
    assert_eq!(app.search_kind_filter, None);
}

#[test]
fn local_search_filters_are_not_limited_by_remote_capabilities() {
    let mut app = test_app();
    app.provider_catalog = Some(provider_catalog(ProviderCaps::default()));
    app.search_source = spotuify_protocol::SearchSourceData::Local;

    app.cycle_search_kind_filter();
    assert_eq!(app.search_kind_filter, Some(MediaKind::Track));
    app.cycle_search_kind_filter();
    assert_eq!(app.search_kind_filter, Some(MediaKind::Artist));

    app.provider_catalog = Some(ProviderCatalog::default());
    app.search_kind_filter = Some(MediaKind::Episode);
    app.reconcile_search_kind_filter();
    assert_eq!(app.search_kind_filter, Some(MediaKind::Episode));
}

#[test]
fn provider_catalog_change_clears_a_stale_search_kind_filter() {
    let mut app = test_app();
    app.search_kind_filter = Some(MediaKind::Episode);
    let mut capabilities = ProviderCaps::default();
    capabilities.search.remote = true;
    capabilities.search.kinds = vec![MediaKind::Track];
    app.search_source = spotuify_protocol::SearchSourceData::Remote(
        ProviderId::new("fake").expect("valid provider"),
    );

    app.apply_async_result(AsyncResult::Seed {
        generation: 1,
        playback: None,
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: Some(Some(provider_catalog(capabilities))),
        preferences: None,
        provider_policies: None,
        recent: None,
        fetched_at: Instant::now(),
    });

    assert_eq!(app.search_kind_filter, None);
    assert_eq!(app.selected, 0);
}

#[test]
fn opening_playlist_requires_item_read_not_only_list() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    let mut capabilities = ProviderCaps::default();
    capabilities.playlists.list = true;
    app.provider_catalog = Some(provider_catalog(capabilities));
    let (tx, _rx) = mpsc::unbounded_channel();

    assert!(app.action_supported(TuiAction::OpenPlaylists));
    assert!(
        app.action_supported(TuiAction::OpenSelected),
        "pinned Liked Songs opens the local saved-track cache"
    );
    app.playlist_selected = 1;
    assert!(!app.action_supported(TuiAction::OpenSelected));
    assert!(!apply_tui_action(&mut app, TuiAction::OpenSelected, &tx).unwrap());
    assert_eq!(
        app.toast.as_deref(),
        Some("Open Selected is not supported by fake")
    );
}

#[test]
fn transportless_catalog_keeps_search_but_blocks_transport() {
    let mut app = test_app();
    let mut capabilities = ProviderCaps::default();
    capabilities.search.remote = true;
    capabilities.search.kinds = vec![MediaKind::Track];
    app.provider_catalog = Some(provider_catalog(capabilities));

    assert!(app.action_supported(TuiAction::OpenSearch));
    assert!(!app.action_supported(TuiAction::PlaySelected));
    assert!(!app.action_supported(TuiAction::QueueSelection));
    assert!(!app.action_supported(TuiAction::OpenDevicePicker));
    assert_eq!(
        app.queue_unavailable_reason().as_deref(),
        Some("Fake does not support playback queues.")
    );
    assert_eq!(
        app.devices_unavailable_reason().as_deref(),
        Some("Fake does not support playback devices.")
    );
}

#[test]
fn transportless_visible_queue_rail_can_close_but_not_reopen() {
    let mut app = test_app();
    app.provider_catalog = Some(provider_catalog(ProviderCaps::default()));
    app.right_rail = RightRailMode::Queue;
    let (tx, _rx) = mpsc::unbounded_channel();

    assert!(app.action_supported(TuiAction::ToggleQueueRail));
    assert!(!app.action_supported(TuiAction::OpenQueue));
    handle_key(&mut app, key(KeyCode::Char('Q')), &tx).expect("visible rail should close");
    assert_eq!(app.right_rail, RightRailMode::Hidden);

    assert!(!app.action_supported(TuiAction::ToggleQueueRail));
    handle_key(&mut app, key(KeyCode::Char('Q')), &tx)
        .expect("unsupported rail should remain closed");
    assert_eq!(app.right_rail, RightRailMode::Hidden);
}

#[test]
fn declared_transport_capabilities_enable_matching_actions_only() {
    let mut app = test_app();
    let capabilities = ProviderCaps {
        transport: Some(TransportCaps {
            play: true,
            queue_add: true,
            ..TransportCaps::default()
        }),
        ..ProviderCaps::default()
    };
    app.provider_catalog = Some(provider_catalog(capabilities));

    assert!(app.action_supported(TuiAction::PlaySelected));
    assert!(app.action_supported(TuiAction::PlayPause));
    assert!(app.action_supported(TuiAction::QueueSelection));
    assert!(!app.action_supported(TuiAction::Next));
    assert!(!app.action_supported(TuiAction::OpenDevicePicker));
    assert_eq!(
        app.queue_unavailable_reason().as_deref(),
        Some("Fake does not support playback queues.")
    );
    assert_eq!(
        app.devices_unavailable_reason().as_deref(),
        Some("Fake does not support playback devices.")
    );
}

#[test]
fn selected_resource_actions_use_secondary_provider_capabilities() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![item("secondary:track:one", "One")];
    app.provider_catalog = Some(two_provider_catalog(
        ProviderCaps::default(),
        ProviderCaps {
            library: spotuify_core::LibraryCaps {
                save_kinds: vec![MediaKind::Track],
                ..Default::default()
            },
            transport: Some(TransportCaps {
                play: true,
                queue_add: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    ));

    assert!(app.action_supported(TuiAction::PlaySelected));
    assert!(app.action_supported(TuiAction::QueueSelection));
    assert!(app.action_supported(TuiAction::LikeSelection));

    app.provider_catalog = Some(two_provider_catalog(
        ProviderCaps {
            library: spotuify_core::LibraryCaps {
                save_kinds: vec![MediaKind::Track],
                ..Default::default()
            },
            transport: Some(TransportCaps {
                play: true,
                queue_add: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        ProviderCaps::default(),
    ));

    assert!(!app.action_supported(TuiAction::PlaySelected));
    assert!(!app.action_supported(TuiAction::QueueSelection));
    assert!(!app.action_supported(TuiAction::LikeSelection));
}

#[test]
fn playlist_add_requires_the_default_provider_resource_scheme() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.provider_catalog = Some(two_provider_catalog(
        playlist_add_capabilities(),
        playlist_add_capabilities(),
    ));
    let (tx, _rx) = mpsc::unbounded_channel();

    app.search_results = vec![item("secondary:track:one", "One")];
    assert!(!app.action_supported(TuiAction::AddSelectionToPlaylist));
    apply_tui_action(&mut app, TuiAction::AddSelectionToPlaylist, &tx).unwrap();
    assert!(app.playlist_picker.is_none());

    app.search_results = vec![item("default:track:one", "One")];
    assert!(app.action_supported(TuiAction::AddSelectionToPlaylist));
    apply_tui_action(&mut app, TuiAction::AddSelectionToPlaylist, &tx).unwrap();
    assert_eq!(
        app.playlist_picker.as_ref().map(|picker| &picker.uris),
        Some(&vec!["default:track:one".to_string()])
    );

    app.provider_catalog = Some(two_provider_catalog(
        ProviderCaps::default(),
        playlist_add_capabilities(),
    ));
    assert!(!app.action_supported(TuiAction::AddSelectionToPlaylist));
}

#[test]
fn playlist_add_fallback_requires_the_default_provider_resource_scheme() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.provider_catalog = Some(two_provider_catalog(
        playlist_add_capabilities(),
        playlist_add_capabilities(),
    ));

    app.playback.item = Some(item("secondary:track:one", "One"));
    assert!(!app.action_supported(TuiAction::AddSelectionToPlaylist));

    app.playback.item = Some(item("default:track:one", "One"));
    assert!(app.action_supported(TuiAction::AddSelectionToPlaylist));
}

#[test]
fn current_transport_actions_use_any_capable_provider() {
    let mut app = test_app();
    app.playback.item = Some(item("secondary:track:one", "One"));
    app.playback.is_playing = true;
    app.provider_catalog = Some(two_provider_catalog(
        ProviderCaps {
            transport: Some(TransportCaps {
                pause: true,
                next: true,
                queue_read: true,
                devices: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        ProviderCaps::default(),
    ));

    assert!(app.action_supported(TuiAction::PlayPause));
    assert!(app.action_supported(TuiAction::Next));
    assert!(app.action_supported(TuiAction::OpenQueue));
    assert!(app.action_supported(TuiAction::OpenDevicePicker));
    assert_eq!(app.queue_unavailable_reason(), None);
    assert_eq!(app.devices_unavailable_reason(), None);

    app.provider_catalog = Some(two_provider_catalog(
        ProviderCaps::default(),
        ProviderCaps {
            transport: Some(TransportCaps {
                pause: true,
                next: true,
                queue_read: true,
                devices: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    ));

    assert!(app.action_supported(TuiAction::PlayPause));
    assert!(app.action_supported(TuiAction::Next));
    assert!(app.action_supported(TuiAction::OpenQueue));
    assert!(app.action_supported(TuiAction::OpenDevicePicker));
}

#[test]
fn unknown_current_transport_owner_defers_to_any_capable_provider() {
    let mut app = test_app();
    app.provider_catalog = Some(two_provider_catalog(
        ProviderCaps::default(),
        ProviderCaps {
            transport: Some(TransportCaps {
                next: true,
                queue_read: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    ));

    assert!(app.playback.item.is_none());
    assert!(app.action_supported(TuiAction::Next));
    assert!(app.action_supported(TuiAction::OpenQueue));
    assert_eq!(app.queue_unavailable_reason(), None);
}

#[test]
fn play_pause_gates_the_operation_needed_for_current_state() {
    let mut app = test_app();
    let mut capabilities = ProviderCaps {
        transport: Some(TransportCaps {
            play: true,
            ..TransportCaps::default()
        }),
        ..ProviderCaps::default()
    };
    app.provider_catalog = Some(provider_catalog(capabilities.clone()));
    assert!(app.action_supported(TuiAction::PlayPause));

    app.playback.item = Some(item("fake:track:one", "One"));
    assert!(!app.action_supported(TuiAction::PlayPause));

    capabilities.transport.as_mut().unwrap().resume = true;
    app.provider_catalog = Some(provider_catalog(capabilities.clone()));
    assert!(app.action_supported(TuiAction::PlayPause));

    app.playback.is_playing = true;
    assert!(!app.action_supported(TuiAction::PlayPause));
    capabilities.transport.as_mut().unwrap().pause = true;
    app.provider_catalog = Some(provider_catalog(capabilities));
    assert!(app.action_supported(TuiAction::PlayPause));
}

#[test]
fn artist_like_uses_follow_capability_and_request() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![item_kind(
        "fake:artist:one",
        "Artist One",
        MediaKind::Artist,
    )];
    let mut capabilities = ProviderCaps::default();
    capabilities.library.follow_kinds = vec![MediaKind::Artist];
    app.provider_catalog = Some(provider_catalog(capabilities));

    assert!(app.action_supported(TuiAction::LikeSelection));
    assert_eq!(
        app.requests_for_action(TuiAction::LikeSelection),
        vec![Request::ArtistFollow {
            artist: "fake:artist:one".to_string(),
        }]
    );
}

#[test]
fn artist_unsave_uses_unfollow_capability_and_request() {
    let mut app = test_app();
    app.screen = Screen::Library;
    app.library_items = vec![item_kind(
        "fake:artist:one",
        "Artist One",
        MediaKind::Artist,
    )];
    let mut capabilities = ProviderCaps::default();
    capabilities.library.follow_kinds = vec![MediaKind::Artist];
    app.provider_catalog = Some(provider_catalog(capabilities));

    assert!(app.action_supported(TuiAction::UnsaveSelection));
    assert_eq!(
        app.requests_for_action(TuiAction::UnsaveSelection),
        vec![Request::ArtistUnfollow {
            artist: "fake:artist:one".to_string(),
        }]
    );
}

#[test]
fn artist_follow_waits_for_daemon_owned_state() {
    let mut app = test_app();
    app.artist_view = Some(test_artist_view(Some(true)));
    app.action_in_flight = true;
    let (tx, mut rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('F')), &tx).expect("follow key should handle");

    assert_eq!(
        app.artist_view.as_ref().and_then(|view| view.is_followed),
        Some(true),
        "the TUI must wait for daemon-owned state"
    );
    assert_eq!(app.toast, Some(Toast::info("Still working...")));
    assert!(rx.try_recv().is_err());
}

#[test]
fn artist_follow_state_changes_only_from_matching_daemon_event() {
    let mut app = test_app();
    app.artist_view = Some(test_artist_view(Some(false)));

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::LibraryChanged {
        action: "artist-follow".to_string(),
        uris: vec!["fake:artist:other".to_string()],
        provider: None,
    }));
    assert_eq!(
        app.artist_view.as_ref().and_then(|view| view.is_followed),
        Some(false)
    );

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::LibraryChanged {
        action: "artist-follow".to_string(),
        uris: vec!["fake:artist:one".to_string()],
        provider: None,
    }));
    assert_eq!(
        app.artist_view.as_ref().and_then(|view| view.is_followed),
        Some(true)
    );
}

#[test]
fn empty_unsave_selection_is_a_noop_not_a_capability_error() {
    let mut app = test_app();
    app.screen = Screen::Library;
    app.library_items = Vec::new();
    let mut capabilities = ProviderCaps::default();
    capabilities.library.save_kinds = vec![MediaKind::Track];
    app.provider_catalog = Some(provider_catalog(capabilities));

    // Nothing selected: the action is a no-op, never a "not supported"
    // capability error.
    assert!(app.selected_target_uris().is_empty());
    assert!(app.action_supported(TuiAction::UnsaveSelection));

    let (tx, _rx) = mpsc::unbounded_channel();
    assert!(!apply_tui_action(&mut app, TuiAction::UnsaveSelection, &tx).unwrap());
    assert!(
        app.toast.is_none(),
        "empty unsave must not toast a capability error: {:?}",
        app.toast
    );
}

#[test]
fn unsupported_message_names_the_blocking_resource_owner_provider() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![item_kind(
        "secondary:artist:one",
        "Artist One",
        MediaKind::Artist,
    )];
    // The default provider can follow artists; the secondary resource owner
    // cannot, so it is the provider that actually blocks the action.
    let mut default_caps = ProviderCaps::default();
    default_caps.library.follow_kinds = vec![MediaKind::Artist];
    app.provider_catalog = Some(two_provider_catalog(default_caps, ProviderCaps::default()));

    assert!(!app.action_supported(TuiAction::LikeSelection));
    let (tx, _rx) = mpsc::unbounded_channel();
    assert!(!apply_tui_action(&mut app, TuiAction::LikeSelection, &tx).unwrap());
    assert_eq!(
        app.toast.as_deref(),
        Some("Like Selected is not supported by secondary")
    );
}

#[test]
fn local_search_completion_terminalizes_every_pane_and_disables_paging() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_query = "needle".to_string();
    app.search_version = 7;
    app.search_source = spotuify_protocol::SearchSourceData::Local;
    app.search_results = vec![item("fake:track:one", "One")];
    app.search_panes.insert(
        MediaKind::Track,
        SearchPaneState {
            loading: true,
            exhausted: false,
            next_offset: 1,
            pages: [(0, app.search_results.clone())].into_iter().collect(),
            error: None,
        },
    );
    app.search_panes.insert(
        MediaKind::Album,
        SearchPaneState {
            loading: true,
            ..SearchPaneState::default()
        },
    );

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::SearchComplete {
        query: "needle".to_string(),
        version: 7,
        provider: None,
    }));
    assert!(app
        .search_panes
        .values()
        .all(|pane| !pane.loading && pane.exhausted));

    let (tx, _rx) = mpsc::unbounded_channel();
    app.search_panes
        .get_mut(&MediaKind::Track)
        .unwrap()
        .exhausted = false;
    maybe_trigger_search_page(&mut app, &tx);
    assert!(!app.search_panes[&MediaKind::Track].loading);
}

#[test]
fn search_events_from_another_provider_are_discarded() {
    let mut app = test_app();
    let current = ProviderId::new("fake").unwrap();
    app.search_query = "needle".to_string();
    app.search_version = 7;
    app.search_provider = Some(current);

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::SearchPage {
        query: "needle".to_string(),
        kind: MediaKind::Track,
        offset: 0,
        version: 7,
        items: vec![item("other:track:wrong", "Wrong provider")],
        provider: Some(ProviderId::new("other").unwrap()),
    }));

    assert!(app.search_results.is_empty());
    assert!(app.search_panes.is_empty());
}

#[test]
fn unknown_catalog_accepts_default_provider_tag_from_new_daemon() {
    let mut app = test_app();
    app.search_query = "needle".to_string();
    app.search_version = 7;
    app.search_provider = None;

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::SearchPage {
        query: "needle".to_string(),
        kind: MediaKind::Track,
        offset: 0,
        version: 7,
        items: vec![item("fake:track:found", "Found")],
        provider: Some(ProviderId::new("fake").unwrap()),
    }));

    assert_eq!(app.search_results.len(), 1);
}

#[test]
fn refresh_plan_fetches_diagnostics_only_for_diagnostics_overlay() {
    let mut app = test_app();
    app.last_library_sync = Some(Instant::now());

    let plan = refresh_plan(&app);
    assert!(!plan.diagnostics);

    app.fullscreen_panel = Some(FullscreenPanel::Diagnostics);
    let plan = refresh_plan(&app);
    assert!(plan.diagnostics);
}

fn item(uri: &str, name: &str) -> MediaItem {
    item_kind(uri, name, MediaKind::Track)
}

fn item_kind(uri: &str, name: &str, kind: MediaKind) -> MediaItem {
    MediaItem {
        id: Some(
            ResourceUri::parse(uri)
                .map(|resource| resource.bare_id().to_string())
                .unwrap_or_else(|_| uri.to_string()),
        ),
        uri: uri.to_string(),
        name: name.to_string(),
        subtitle: "Artist".to_string(),
        context: "Album".to_string(),
        duration_ms: 180_000,
        image_url: None,
        kind,
        source: None,
        freshness: None,
        explicit: None,
        is_playable: None,
        ..Default::default()
    }
}

fn device(id: &str, name: &str, active: bool, restricted: bool) -> Device {
    Device {
        id: Some(id.to_string()),
        name: name.to_string(),
        kind: "computer".to_string(),
        is_active: active,
        is_restricted: restricted,
        volume_percent: Some(50),
        supports_volume: true,
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// The visualizer picker is pure client state — no daemon, no runtime —
/// so these drive `handle_viz_style_picker_key` directly.
fn open_picker_at(style: &str) -> App {
    let mut app = test_app();
    app.set_viz_style(style);
    open_viz_style_picker(&mut app);
    app
}

fn selected_row(app: &App) -> VizPickerRow {
    app.selected_viz_picker_row().expect("picker row")
}

/// The picker never awaits the daemon inline; commits are fire-and-report
/// through `async_tx`, and these tests only care about the local state
/// machine, so the receiver is dropped.
fn handle_viz_style_picker_key_for_test(app: &mut App, key: KeyEvent) {
    let (tx, _rx) = mpsc::unbounded_channel();
    handle_viz_style_picker_key(app, key, &tx);
}

#[test]
fn esc_reaches_a_picker_opened_over_the_fullscreen_visualizer() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Visualizer);
    app.set_viz_style("bars");
    open_viz_style_picker(&mut app);
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.viz_style, "bars-dot", "preview is live");

    handle_key(&mut app, key(KeyCode::Esc), &tx).unwrap();

    // The picker owns the keyboard, so Esc cancels it — not the screen
    // underneath, which would leave an invisible picker still holding
    // every subsequent keystroke.
    assert!(
        app.viz_style_picker.is_none(),
        "Esc should close the picker"
    );
    assert_eq!(app.viz_style, "bars", "cancelling restores the style");
    assert_eq!(
        app.fullscreen_panel,
        Some(FullscreenPanel::Visualizer),
        "the screen underneath stays open"
    );

    // Only once nothing is stacked on top does Esc close the screen.
    handle_key(&mut app, key(KeyCode::Esc), &tx).unwrap();
    assert!(app.fullscreen_panel.is_none());
}

#[test]
fn a_failed_style_commit_puts_the_previous_style_back() {
    let mut app = test_app();
    app.set_viz_style("matrix");
    // Enter already applied the pick locally — that is what the user is
    // looking at while the daemon writes.
    app.set_viz_style("flame");

    app.apply_async_result(AsyncResult::VizStyleCommitted {
        previous: "matrix".to_string(),
        result: Err("config file is read-only".to_string()),
    });

    assert_eq!(
        app.viz_style, "matrix",
        "a rejected write must not leave the client disagreeing with the daemon"
    );
    let toast = app.toast.as_ref().expect("failure should be surfaced");
    assert!(
        toast.message.contains("read-only"),
        "toast was {:?}",
        toast.message
    );
}

/// The rollback target used to be `app.viz_style` — the preview being
/// committed — so a failed write "restored" the value it had just failed
/// to set, and threw away a style another client had set meanwhile.
#[test]
fn a_style_commit_rolls_back_to_what_the_daemon_set_mid_preview() {
    let mut app = open_picker_at("bars");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.viz_style, "bars-dot", "preview is live");
    assert_eq!(
        viz_style_rollback_target(&app),
        "bars",
        "with no daemon event, rollback goes to the style the picker opened on"
    );

    // Another client sets the style while the picker is open.
    app.apply_client_preferences(spotuify_core::ClientPreferences {
        viz_color_scheme: None,
        viz_style: Some("mirror".to_string()),
        theme: None,
    });

    assert_eq!(
        viz_style_rollback_target(&app),
        "mirror",
        "rollback must land on what the daemon holds, never on the preview"
    );
    assert_ne!(
        viz_style_rollback_target(&app),
        app.viz_style,
        "rolling back to the preview would undo nothing"
    );
}

fn viz_diagnostics(
    enabled: bool,
    configured: spotuify_protocol::VizSourceKindData,
) -> spotuify_protocol::VizDiagnostics {
    spotuify_protocol::VizDiagnostics {
        enabled,
        configured_source: configured,
        ..Default::default()
    }
}

/// Two toggles can be in flight at once — `v` is not modal — so a
/// rejected write cannot restore a snapshot taken when it was sent.
/// Press `v` twice against a read-only config and the two snapshots are
/// opposites: replayed in order they leave the TUI on the first toggle's
/// starting value, which is not where the daemon is. Failure re-reads the
/// daemon instead.
#[test]
fn two_failed_viz_toggles_leave_the_tui_where_the_daemon_is() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    // The daemon holds `false` throughout: every write is rejected.
    app.apply_viz_diagnostics(viz_diagnostics(
        false,
        spotuify_protocol::VizSourceKindData::Auto,
    ));

    toggle_viz(&mut app, &tx);
    assert!(app.viz_enabled, "first toggle flips optimistically");
    toggle_viz(&mut app, &tx);
    assert!(!app.viz_enabled, "second toggle flips back");

    // Both rejections land, in order.
    for _ in 0..2 {
        app.apply_async_result(AsyncResult::VizEnabledCommitted {
            result: Err("config file is read-only".to_string()),
        });
    }
    let toast = app.toast.as_ref().expect("failure should be surfaced");
    assert!(
        toast.message.contains("read-only"),
        "toast was {:?}",
        toast.message
    );

    // The re-read the failures asked for.
    app.apply_async_result(AsyncResult::VizStatusRefetched {
        diagnostics: Box::new(viz_diagnostics(
            false,
            spotuify_protocol::VizSourceKindData::Auto,
        )),
    });

    assert!(
        !app.viz_enabled,
        "the TUI must end on the daemon's value, not on either snapshot"
    );
}

#[test]
fn a_failed_viz_enable_commit_re_reads_the_daemon_rather_than_guessing() {
    let mut app = test_app();
    app.viz_enabled = false;
    // The toggle already flipped it — that is what the user is looking at
    // while the daemon writes the config file.
    app.viz_enabled = true;

    app.apply_async_result(AsyncResult::VizEnabledCommitted {
        result: Err("config file is read-only".to_string()),
    });

    // The error arm itself writes no state: guessing is exactly the bug.
    assert!(
        app.viz_enabled,
        "the failure arm must not flip anything itself"
    );
    let toast = app.toast.as_ref().expect("failure should be surfaced");
    assert!(
        toast.message.contains("read-only"),
        "toast was {:?}",
        toast.message
    );

    app.apply_async_result(AsyncResult::VizStatusRefetched {
        diagnostics: Box::new(viz_diagnostics(
            false,
            spotuify_protocol::VizSourceKindData::Auto,
        )),
    });
    assert!(
        !app.viz_enabled,
        "a rejected write must leave the client agreeing with the daemon"
    );
}

#[test]
fn a_failed_viz_source_commit_re_reads_the_daemon_rather_than_guessing() {
    let mut app = test_app();
    app.viz_configured_source = spotuify_protocol::VizSourceKindData::Loopback;

    app.apply_async_result(AsyncResult::VizSourceCommitted {
        result: Err("config file is read-only".to_string()),
    });
    assert_eq!(
        app.viz_configured_source,
        spotuify_protocol::VizSourceKindData::Loopback,
        "the failure arm must not flip anything itself"
    );

    app.apply_async_result(AsyncResult::VizStatusRefetched {
        diagnostics: Box::new(viz_diagnostics(
            false,
            spotuify_protocol::VizSourceKindData::Auto,
        )),
    });
    assert_eq!(
        app.viz_configured_source,
        spotuify_protocol::VizSourceKindData::Auto
    );
    let toast = app.toast.as_ref().expect("failure should be surfaced");
    assert!(
        toast.message.contains("read-only"),
        "toast was {:?}",
        toast.message
    );
}

#[test]
fn a_successful_viz_enable_commit_leaves_the_layout_alone() {
    let mut app = test_app();
    app.viz_enabled = true;
    app.toast = None;

    app.apply_async_result(AsyncResult::VizEnabledCommitted { result: Ok(()) });

    assert!(app.viz_enabled);
    assert!(app.toast.is_none());
}

#[test]
fn a_successful_style_commit_leaves_the_applied_style_alone() {
    let mut app = test_app();
    app.set_viz_style("flame");
    app.toast = None;

    app.apply_async_result(AsyncResult::VizStyleCommitted {
        previous: "matrix".to_string(),
        result: Ok(()),
    });

    // `ClientPreferencesChanged` is the confirmation; the Ack itself has
    // nothing to say.
    assert_eq!(app.viz_style, "flame");
    assert!(app.toast.is_none());
}

#[test]
fn fullscreen_visualizer_q_yields_to_a_modal_opened_on_top_of_it() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Visualizer);

    // With nothing on top, `q` closes the visualizer instead of quitting.
    let quit = handle_key(&mut app, key(KeyCode::Char('q')), &tx).unwrap();
    assert!(!quit, "q must not quit the TUI from the visualizer");
    assert!(app.fullscreen_panel.is_none());

    // With a modal over it, the modal gets the key first and the
    // visualizer stays put.
    app.fullscreen_panel = Some(FullscreenPanel::Visualizer);
    app.confirm_modal = Some(ConfirmModal {
        title: "Delete".to_string(),
        body: "Really?".to_string(),
        on_confirm: ConfirmAction::Tui(TuiAction::Refresh),
    });

    let quit = handle_key(&mut app, key(KeyCode::Char('q')), &tx).unwrap();

    assert!(!quit);
    assert!(app.confirm_modal.is_some(), "the modal consumes the key");
    assert_eq!(
        app.fullscreen_panel,
        Some(FullscreenPanel::Visualizer),
        "a modal on top must outrank the visualizer's q"
    );
}

/// Same clobber as the viz picker: a theme set elsewhere while this one
/// is open must not overwrite the preview, and Esc must land on it.
#[test]
fn theme_picker_esc_restores_a_theme_set_while_it_was_open() {
    let mut app = open_theme_picker_at("nord");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.theme.name, "winamp", "preview is live");

    let elsewhere = theme("solarized", "#B58900");
    app.apply_client_preferences(spotuify_core::ClientPreferences {
        viz_color_scheme: None,
        viz_style: None,
        theme: Some(elsewhere.clone()),
    });
    assert_eq!(
        app.theme.name, "winamp",
        "the preview the user is looking at must survive the event"
    );

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Esc));

    assert!(app.theme_picker.is_none());
    assert_eq!(
        app.theme, elsewhere,
        "cancel restores what the daemon holds now, not what it held before"
    );
}

#[test]
fn theme_picker_enter_beats_a_theme_set_while_it_was_open() {
    let mut app = open_theme_picker_at("nord");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));
    app.apply_client_preferences(spotuify_core::ClientPreferences {
        viz_color_scheme: None,
        viz_style: None,
        theme: Some(theme("solarized", "#B58900")),
    });
    let committed = app
        .selected_theme_picker_row()
        .map(|theme| theme.name.clone());
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Enter));

    assert!(app.theme_picker.is_none());
    assert_eq!(committed, Some("winamp".to_string()));
    assert_eq!(
        app.theme.name, "winamp",
        "the row the user pressed Enter on wins over the concurrent set"
    );
}

fn theme(name: &str, accent: &str) -> spotuify_core::ThemeSpec {
    spotuify_core::ThemeSpec {
        name: name.to_string(),
        source: spotuify_core::ThemeSource::Builtin,
        bg: Some("#000000".to_string()),
        accent: Some(accent.to_string()),
        bright_fg: Some("#FFFFFF".to_string()),
        fg: Some("#969696".to_string()),
        green: Some("#29CE10".to_string()),
        yellow: Some("#D6B521".to_string()),
        red: Some("#EF3110".to_string()),
    }
}

/// A picker over the sentinel plus two themes, opened on `active`.
fn open_theme_picker_at(active: &str) -> App {
    let mut app = test_app();
    let themes = vec![
        spotuify_core::ThemeSpec::terminal_default(),
        theme("nord", "#81A1C1"),
        theme("winamp", "#00FF00"),
    ];
    app.theme = themes
        .iter()
        .find(|theme| theme.name == active)
        .expect("active theme in the list")
        .clone();
    open_theme_picker(&mut app, themes);
    app
}

fn handle_theme_picker_key_for_test(app: &mut App, key: KeyEvent) {
    let (tx, _rx) = mpsc::unbounded_channel();
    handle_theme_picker_key(app, key, &tx);
}

#[test]
fn theme_picker_opens_on_the_theme_in_effect() {
    let app = open_theme_picker_at("nord");

    assert_eq!(
        app.selected_theme_picker_row()
            .map(|theme| theme.name.clone()),
        Some("nord".to_string())
    );
    assert_eq!(
        app.theme_picker
            .as_ref()
            .map(|picker| picker.previous.name.clone()),
        Some("nord".to_string())
    );
}

/// Deleting a theme's file drops it from the daemon's list but not from
/// the screen. The picker has to open on what is applied, or it says
/// `terminal-default` while the terminal is plainly not.
#[test]
fn theme_picker_opens_on_an_applied_theme_whose_file_is_gone() {
    let mut app = test_app();
    app.theme = theme("mine", "#ABCDEF");
    open_theme_picker(
        &mut app,
        vec![
            spotuify_core::ThemeSpec::terminal_default(),
            theme("nord", "#81A1C1"),
        ],
    );

    let picker = app.theme_picker.as_ref().expect("picker open");
    assert_eq!(picker.orphaned.as_deref(), Some("mine"));
    assert_eq!(
        app.selected_theme_picker_row()
            .map(|theme| theme.name.clone()),
        Some("mine".to_string()),
        "the applied theme must be selected, not row 0"
    );
    assert_eq!(
        app.theme_picker_rows()
            .iter()
            .map(|theme| theme.name.clone())
            .collect::<Vec<_>>(),
        vec!["mine", "terminal-default", "nord"],
        "and listed first, so it is visible without scrolling"
    );

    // Esc still restores it, and moving away still previews normally.
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.theme.name, "terminal-default");
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Esc));
    assert_eq!(app.theme.name, "mine");
}

/// Enter on the orphan row must not ask the daemon for a theme it just
/// told us it no longer has: the user would get "unknown theme" for
/// keeping the theme already on their screen.
#[test]
fn enter_on_an_orphaned_theme_just_closes_the_picker() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.theme = theme("mine", "#ABCDEF");
    open_theme_picker(
        &mut app,
        vec![
            spotuify_core::ThemeSpec::terminal_default(),
            theme("nord", "#81A1C1"),
        ],
    );
    assert_eq!(
        app.selected_theme_picker_row().map(|t| t.name.clone()),
        Some("mine".to_string())
    );

    handle_theme_picker_key(&mut app, key(KeyCode::Enter), &tx);

    assert!(app.theme_picker.is_none(), "Enter still closes the picker");
    assert_eq!(app.theme.name, "mine", "and keeps what was applied");
    assert!(
        rx.try_recv().is_err(),
        "no commit should have been attempted"
    );
    assert!(
        app.toast.is_none(),
        "keeping the current theme is not an event worth announcing"
    );
}

#[test]
fn theme_picker_arrows_preview_the_highlighted_theme() {
    let mut app = open_theme_picker_at("nord");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));

    assert_eq!(app.theme.name, "winamp", "moving must preview");
    assert_eq!(app.theme.accent.as_deref(), Some("#00FF00"));
    // Previewing is not committing: the picker is still open and still
    // remembers what to put back.
    let picker = app.theme_picker.as_ref().expect("picker still open");
    assert_eq!(picker.previous.name, "nord");
}

#[test]
fn theme_picker_esc_restores_every_preview() {
    let mut app = open_theme_picker_at("nord");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.theme.name, "winamp");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Esc));

    assert!(app.theme_picker.is_none());
    assert_eq!(app.theme.name, "nord", "cancel must undo every preview");
}

#[test]
fn theme_picker_q_closes_unless_the_filter_is_taking_keys() {
    let mut app = open_theme_picker_at("nord");
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Char('q')));
    assert!(app.theme_picker.is_none(), "`q` closes the picker");

    let mut app = open_theme_picker_at("nord");
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Char('/')));
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Char('q')));
    assert!(
        app.theme_picker.is_some(),
        "while filtering, `q` is a letter, not a command"
    );
    assert_eq!(
        app.theme_picker
            .as_ref()
            .map(|picker| picker.filter.clone()),
        Some("q".to_string())
    );
}

#[test]
fn theme_picker_enter_commits_the_highlighted_theme() {
    let mut app = open_theme_picker_at("nord");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Enter));

    assert!(app.theme_picker.is_none());
    assert_eq!(app.theme.name, "winamp");
}

#[test]
fn a_failed_theme_commit_puts_the_old_colours_back() {
    let mut app = open_theme_picker_at("nord");
    let previous = app.theme.clone();
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Enter));
    assert_eq!(app.theme.name, "winamp");

    // The TUI switched on Enter without waiting for the daemon, so a
    // write the daemon refused has to be undone here.
    app.apply_async_result(AsyncResult::ThemeCommitted {
        previous: Box::new(previous),
        result: Err("config is read-only".to_string()),
    });

    assert_eq!(app.theme.name, "nord");
    assert!(
        app.toast
            .as_ref()
            .is_some_and(|toast| toast.message.contains("read-only")),
        "a failed commit must say why"
    );
}

#[test]
fn theme_picker_filter_narrows_rows_and_resets_the_selection() {
    let mut app = open_theme_picker_at("terminal-default");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Char('/')));
    for c in "wina".chars() {
        handle_theme_picker_key_for_test(&mut app, key(KeyCode::Char(c)));
    }

    let names = app
        .theme_picker_rows()
        .iter()
        .map(|theme| theme.name.clone())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["winamp".to_string()]);
    let picker = app.theme_picker.as_ref().expect("picker open");
    assert_eq!(picker.selected, 0, "narrowing must not strand the cursor");
    assert_eq!(app.theme.name, "winamp", "the sole match previews");

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Backspace));
    assert_eq!(
        app.theme_picker
            .as_ref()
            .map(|picker| picker.filter.clone()),
        Some("win".to_string())
    );
}

#[test]
fn theme_picker_survives_a_filter_that_matches_nothing() {
    let mut app = open_theme_picker_at("nord");
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Char('/')));
    for c in "zzz".chars() {
        handle_theme_picker_key_for_test(&mut app, key(KeyCode::Char(c)));
    }
    assert!(app.theme_picker_rows().is_empty());

    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Down));
    handle_theme_picker_key_for_test(&mut app, key(KeyCode::Enter));

    assert!(
        app.theme_picker.is_some(),
        "an empty filter should not close the picker"
    );
    assert_eq!(app.theme.name, "nord");
}

#[test]
fn client_preferences_carry_the_resolved_theme() {
    let mut app = test_app();
    assert!(app.theme.is_terminal_default());

    app.apply_async_result(AsyncResult::DaemonEvent(
        DaemonEvent::ClientPreferencesChanged {
            preferences: spotuify_core::ClientPreferences {
                viz_color_scheme: None,
                viz_style: None,
                theme: Some(theme("winamp", "#00FF00")),
            },
        },
    ));

    assert_eq!(app.theme.name, "winamp");
    assert_eq!(app.theme.accent.as_deref(), Some("#00FF00"));
}

#[test]
fn viz_style_picker_opens_on_the_style_in_effect() {
    let app = open_picker_at("matrix");

    assert_eq!(selected_row(&app), VizPickerRow::Style("matrix"));
    assert_eq!(
        app.viz_style_picker
            .as_ref()
            .map(|p| p.previous_style.clone()),
        Some("matrix".to_string())
    );
}

#[test]
fn viz_style_picker_arrows_preview_the_highlighted_style() {
    let mut app = open_picker_at("bars");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));

    // `bars-dot` follows `bars` in the roster.
    assert_eq!(selected_row(&app), VizPickerRow::Style("bars-dot"));
    assert_eq!(app.viz_style, "bars-dot", "moving must preview");
    // Previewing is not committing: the picker is still open and still
    // remembers what to put back.
    let picker = app.viz_style_picker.as_ref().expect("picker still open");
    assert_eq!(picker.previous_style, "bars");
}

#[test]
fn viz_style_picker_esc_restores_the_previewed_style() {
    let mut app = open_picker_at("bars");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.viz_style, "bars-outline");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Esc));

    assert!(app.viz_style_picker.is_none());
    assert_eq!(app.viz_style, "bars", "cancel must undo every preview");
}

/// A `ClientPreferencesChanged` landing mid-preview used to paint over
/// the preview and leave Esc restoring the pre-picker style, i.e. undoing
/// somebody else's change.
#[test]
fn viz_style_picker_esc_restores_a_style_set_while_it_was_open() {
    let mut app = open_picker_at("bars");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.viz_style, "bars-dot", "preview is live");

    app.apply_client_preferences(spotuify_core::ClientPreferences {
        viz_color_scheme: None,
        viz_style: Some("mirror".to_string()),
        theme: None,
    });
    assert_eq!(
        app.viz_style, "bars-dot",
        "the preview the user is looking at must survive the event"
    );

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Esc));

    assert!(app.viz_style_picker.is_none());
    assert_eq!(
        app.viz_style, "mirror",
        "cancel restores what the daemon holds now, not what it held before"
    );
}

#[test]
fn viz_style_picker_enter_beats_a_style_set_while_it_was_open() {
    let mut app = open_picker_at("bars");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    app.apply_client_preferences(spotuify_core::ClientPreferences {
        viz_color_scheme: None,
        viz_style: Some("mirror".to_string()),
        theme: None,
    });
    let committed = selected_row(&app);
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Enter));

    assert!(app.viz_style_picker.is_none());
    assert_eq!(committed, VizPickerRow::Style("bars-dot"));
    assert_eq!(
        app.viz_style, "bars-dot",
        "the row the user pressed Enter on wins over the concurrent set"
    );
}

#[test]
fn viz_style_picker_enter_commits_the_highlighted_style() {
    let mut app = open_picker_at("bars");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    let committed = selected_row(&app);
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Enter));

    assert!(app.viz_style_picker.is_none());
    assert_eq!(committed, VizPickerRow::Style("bars-dot"));
    assert_eq!(app.viz_style, "bars-dot");
}

#[test]
fn viz_style_picker_filter_narrows_rows_and_resets_the_selection() {
    let mut app = open_picker_at("bars");
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    assert_eq!(app.viz_style, "bars-dot");

    // `matr` matches exactly one style. Substrings that look unique can
    // stop being so as the roster grows — "rain" also matches "terrain".
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Char('/')));
    for c in "matr".chars() {
        handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Char(c)));
    }

    let rows = app.viz_picker_rows();
    assert_eq!(rows, vec![VizPickerRow::Style("matrix")]);
    let picker = app.viz_style_picker.as_ref().expect("picker open");
    assert_eq!(picker.selected, 0, "narrowing must not strand the cursor");
    assert_eq!(picker.filter, "matr");
    assert_eq!(app.viz_style, "matrix", "the sole match previews");

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Backspace));
    assert_eq!(
        app.viz_style_picker.as_ref().map(|p| p.filter.clone()),
        Some("mat".to_string())
    );
}

#[test]
fn viz_style_picker_survives_a_filter_that_matches_nothing() {
    let mut app = open_picker_at("bars");
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Char('/')));
    for c in "zzz".chars() {
        handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Char(c)));
    }
    assert!(app.viz_picker_rows().is_empty());

    // Navigating and committing a dead end must be inert, not a panic or
    // a silent commit of whatever was highlighted before.
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Up));
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Enter));

    assert!(
        app.viz_style_picker.is_some(),
        "an empty filter should not close the picker"
    );
    assert_eq!(app.viz_style, "bars");
}

#[test]
fn viz_style_picker_q_closes_but_types_into_an_active_filter() {
    let mut app = open_picker_at("bars");
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Char('q')));
    assert!(app.viz_style_picker.is_none(), "q closes the picker");

    let mut app = open_picker_at("bars");
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Char('/')));
    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Char('q')));

    let picker = app
        .viz_style_picker
        .as_ref()
        .expect("filtering keeps it open");
    assert_eq!(picker.filter, "q");
}

#[test]
fn viz_style_picker_committing_a_source_drops_the_previewed_style() {
    let mut app = open_picker_at("bars");
    app.viz_configured_source = spotuify_protocol::VizSourceKindData::None;

    // Walk past the last style into the source rows. Source rows do not
    // preview, so the style previewed on the way down is still on screen
    // when the highlight lands on one.
    for _ in 0..spotuify_protocol::VIZ_STYLES.len() {
        handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Down));
    }
    assert_eq!(
        selected_row(&app),
        VizPickerRow::Source(spotuify_protocol::VizSourceKindData::Auto)
    );
    assert_eq!(
        app.viz_style,
        spotuify_protocol::VIZ_STYLES
            .last()
            .expect("roster is not empty")
            .name,
        "the last style stepped over is still previewed"
    );

    handle_viz_style_picker_key_for_test(&mut app, key(KeyCode::Enter));

    assert!(app.viz_style_picker.is_none());
    assert_eq!(
        app.viz_configured_source,
        spotuify_protocol::VizSourceKindData::Auto
    );
    assert_eq!(
        app.viz_style, "bars",
        "a source commit must not persist a style the user only previewed"
    );
}

#[test]
fn delete_on_second_duplicate_playlist_row_targets_only_raw_position_one() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![
        item("fake:track:duplicate", "Duplicate"),
        item("fake:track:duplicate", "Duplicate"),
    ];
    app.selected = 1;
    app.provider_catalog = Some(provider_catalog(ProviderCaps {
        playlists: spotuify_core::PlaylistCaps {
            remove: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");

    let modal = app.confirm_modal.expect("playlist removal must confirm");
    assert_eq!(modal.title, "Remove 1 track from Mix?");
    assert!(modal.body.contains("cannot be undone"));
    assert!(!modal.body.contains("spotuify ops undo"));
    assert_eq!(
        modal.on_confirm,
        ConfirmAction::PlaylistRemoveOccurrences {
            playlist: "fake:playlist:mix".to_string(),
            items: vec![PlaylistItemOccurrenceRef::new(
                ResourceUri::parse("fake:track:duplicate").unwrap(),
                vec![1],
            )
            .unwrap()],
            message: "Removed 1 track from Mix".to_string(),
        }
    );
}

#[test]
fn versioned_playlist_occurrence_delete_advertises_undo() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![item("fake:track:one", "One")];
    app.provider_catalog = Some(provider_catalog(ProviderCaps {
        playlists: spotuify_core::PlaylistCaps {
            remove: true,
            version_tokens: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");

    let modal = app.confirm_modal.expect("playlist removal must confirm");
    assert!(modal.body.contains("spotuify ops undo"));
    assert!(!modal.body.contains("cannot be undone"));
}

#[test]
fn duplicate_playlist_marks_preserve_occurrence_multiplicity_under_filter() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![
        item("fake:track:duplicate", "Duplicate"),
        item("fake:track:hidden", "Hidden"),
        item("fake:track:duplicate", "Duplicate"),
    ];
    app.list_filter_query = "Duplicate".to_string();
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('m')), &tx).expect("mark first duplicate");
    handle_key(&mut app, key(KeyCode::Down), &tx).expect("select second duplicate");
    handle_key(&mut app, key(KeyCode::Char('m')), &tx).expect("mark second duplicate");
    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");

    let modal = app.confirm_modal.expect("playlist removal must confirm");
    assert_eq!(modal.title, "Remove 2 tracks from Mix?");
    assert_eq!(
        modal.on_confirm,
        ConfirmAction::PlaylistRemoveOccurrences {
            playlist: "fake:playlist:mix".to_string(),
            items: vec![PlaylistItemOccurrenceRef::new(
                ResourceUri::parse("fake:track:duplicate").unwrap(),
                vec![0, 2],
            )
            .unwrap()],
            message: "Removed 2 tracks from Mix".to_string(),
        }
    );
}

#[test]
fn playlist_delete_warns_about_hidden_marks_and_freezes_every_occurrence() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![
        item("fake:track:visible", "Visible"),
        item("fake:track:hidden-one", "Hidden One"),
        item("fake:track:hidden-two", "Hidden Two"),
    ];
    let (tx, _rx) = mpsc::unbounded_channel();

    for position in 0..3 {
        handle_key(&mut app, key(KeyCode::Char('m')), &tx).expect("mark row");
        if position < 2 {
            handle_key(&mut app, key(KeyCode::Down), &tx).expect("select next row");
        }
    }
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("start filter");
    for character in "Visible".chars() {
        handle_key(&mut app, key(KeyCode::Char(character)), &tx).expect("type filter");
    }
    handle_key(&mut app, key(KeyCode::Enter), &tx).expect("finish filter");
    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");

    app.list_filter_query = "Hidden".to_string();
    app.playlist_marked_positions = HashSet::from([2]);
    let modal = app.confirm_modal.expect("playlist removal must confirm");
    assert!(modal
        .body
        .contains("2 marked tracks are hidden by the current filter"));
    assert_eq!(
        modal.on_confirm,
        ConfirmAction::PlaylistRemoveOccurrences {
            playlist: "fake:playlist:mix".to_string(),
            items: vec![
                PlaylistItemOccurrenceRef::new(
                    ResourceUri::parse("fake:track:visible").unwrap(),
                    vec![0],
                )
                .unwrap(),
                PlaylistItemOccurrenceRef::new(
                    ResourceUri::parse("fake:track:hidden-one").unwrap(),
                    vec![1],
                )
                .unwrap(),
                PlaylistItemOccurrenceRef::new(
                    ResourceUri::parse("fake:track:hidden-two").unwrap(),
                    vec![2],
                )
                .unwrap(),
            ],
            message: "Removed 3 tracks from Mix".to_string(),
        }
    );
}

#[test]
fn playlist_occurrence_delete_is_refused_when_provider_remove_is_off() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![item("fake:track:one", "One")];
    app.provider_catalog = Some(provider_catalog(ProviderCaps {
        playlists: spotuify_core::PlaylistCaps {
            remove: false,
            unfollow: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let before = app.playlist_tracks.clone();
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete is handled safely");

    assert!(app.confirm_modal.is_none());
    assert!(!app.action_in_flight);
    assert_eq!(app.playlist_tracks, before);
}

#[test]
fn cancel_playlist_occurrence_delete_sends_nothing_and_preserves_rows_and_marks() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![item("fake:track:one", "One")];
    let before = app.playlist_tracks.clone();
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('m')), &tx).expect("mark row");
    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");
    handle_key(&mut app, key(KeyCode::Esc), &tx).expect("Esc cancels confirmation");

    assert!(app.confirm_modal.is_none());
    assert!(!app.action_in_flight);
    assert_eq!(app.playlist_tracks, before);
    assert_eq!(app.playlist_marked_positions, HashSet::from([0]));
}

#[tokio::test]
async fn confirmed_playlist_occurrence_payload_is_frozen_when_selection_changes() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![
        item("fake:track:first", "First"),
        item("fake:track:second", "Second"),
    ];
    let before = app.playlist_tracks.clone();
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");
    app.selected = 1;
    app.list_filter_query = "Second".to_string();
    app.playlist_marked_positions = HashSet::from([1]);
    app.playlist_marks_playlist_id = app.selected_playlist_id.clone();

    assert_eq!(
        app.confirm_modal.as_ref().map(|modal| &modal.on_confirm),
        Some(&ConfirmAction::PlaylistRemoveOccurrences {
            playlist: "fake:playlist:mix".to_string(),
            items: vec![PlaylistItemOccurrenceRef::new(
                ResourceUri::parse("fake:track:first").unwrap(),
                vec![0],
            )
            .unwrap()],
            message: "Removed 1 track from Mix".to_string(),
        })
    );

    handle_key(&mut app, key(KeyCode::Char('y')), &tx).expect("y confirms frozen request");

    assert!(app.confirm_modal.is_none());
    assert!(app.action_in_flight);
    assert_eq!(app.playlist_tracks, before);
    assert!(app.playlist_marked_positions.is_empty());
    assert_eq!(app.playlist_marks_playlist_id, None);
}

#[tokio::test]
async fn failed_playlist_occurrence_delete_preserves_rows() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![item("fake:track:one", "One")];
    let before = app.playlist_tracks.clone();
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('m')), &tx).expect("mark row");
    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");
    handle_key(&mut app, key(KeyCode::Char('y')), &tx).expect("y dispatches request");
    app.apply_async_result(AsyncResult::Command(Box::new(Err(
        "provider rejected removal".to_string(),
    ))));

    assert_eq!(app.playlist_tracks, before);
    assert!(app.playlist_marked_positions.is_empty());
    assert_eq!(app.error.as_deref(), Some("provider rejected removal"));
}

#[test]
fn loading_another_playlist_clears_stale_occurrence_marks() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:first".to_string());
    app.selected_playlist_name = Some("First".to_string());
    app.playlist_tracks = vec![item("fake:track:first", "First")];
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('m')), &tx).expect("mark first playlist row");
    app.apply_async_result(AsyncResult::PlaylistTracks {
        playlist_id: "fake:playlist:second".to_string(),
        playlist_name: "Second".to_string(),
        expected_total: 1,
        result: Ok(vec![item("fake:track:second", "Second")]),
    });

    assert!(app.playlist_marked_positions.is_empty());
    assert_eq!(app.playlist_marks_playlist_id, None);
}

#[test]
fn delete_keeps_playlist_list_unfollow_and_liked_songs_unsave_semantics() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut list = test_app();
    list.screen = Screen::Playlists;
    list.playlists = vec![Playlist {
        id: "fake:playlist:mix".to_string(),
        name: "Mix".to_string(),
        owner: "someone else".to_string(),
        tracks_total: 1,
        image_url: None,
        version_token: None,
    }];
    list.playlist_selected = 1;

    handle_key(&mut list, key(KeyCode::Delete), &tx).expect("list Delete confirms unfollow");

    let list_modal = list
        .confirm_modal
        .as_ref()
        .expect("playlist unfollow must confirm");
    assert!(list_modal.body.contains("remove \"Mix\" from your library"));
    assert!(list_modal.body.contains("cannot be undone"));
    assert!(!list_modal.body.contains("spotuify ops undo"));
    assert_eq!(
        list.confirm_modal.map(|modal| modal.on_confirm),
        Some(ConfirmAction::Tui(TuiAction::DeleteSelectedPlaylist))
    );

    let mut liked = test_app();
    liked.screen = Screen::Playlists;
    liked.selected_playlist_id = Some(LIKED_SONGS_PLAYLIST_ID.to_string());
    liked.selected_playlist_name = Some("Liked Songs".to_string());
    liked.library_items = vec![item("fake:track:liked", "Liked")];

    handle_key(&mut liked, key(KeyCode::Delete), &tx).expect("Liked Songs Delete confirms unsave");

    assert_eq!(
        liked.confirm_modal.map(|modal| modal.on_confirm),
        Some(ConfirmAction::Tui(TuiAction::UnsaveSelection))
    );
}

#[test]
fn binary_changed_detects_replace_and_removal() {
    // Same fingerprint → no upgrade.
    assert!(!binary_changed(Some((10, 100)), Some((10, 100))));
    // Inode change (in-place replace / cargo install).
    assert!(binary_changed(Some((10, 100)), Some((11, 100))));
    // mtime change.
    assert!(binary_changed(Some((10, 100)), Some((10, 200))));
    // File removed (brew cleanup of the old Cellar).
    assert!(binary_changed(Some((10, 100)), None));
    // Couldn't fingerprint at launch → can't tell → never nags.
    assert!(!binary_changed(None, Some((10, 100))));
    assert!(!binary_changed(None, None));
}

#[test]
fn shift_r_restarts_daemon_only_when_update_available() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    // No update pending: Shift+R is not the restart key (falls through
    // to normal handling, banner flag untouched).
    app.update_available = false;
    let should_quit = handle_key(&mut app, key(KeyCode::Char('R')), &tx).unwrap();
    assert!(!app.update_available);
    assert!(!should_quit);
    assert!(!app.restart_daemon_on_exit);
    // Update pending: Shift+R consumes it and clears the banner flag.
    app.update_available = true;
    let should_quit = handle_key(&mut app, key(KeyCode::Char('R')), &tx).unwrap();
    assert!(!app.update_available, "Shift+R should dismiss the banner");
    assert!(should_quit, "root process must regain lifecycle control");
    assert!(app.restart_daemon_on_exit);
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

/// Render a full frame so renderers populate the hit map, and
/// return the buffer for locating drawn text.
fn render_frame(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .expect("render");
    terminal.backend().buffer().clone()
}

/// Top-left cell of the first occurrence of `needle` at or below
/// `min_y`. Compares cell-by-cell so wide glyphs can't shift the
/// column math.
fn find_text(buffer: &ratatui::buffer::Buffer, needle: &str, min_y: u16) -> (u16, u16) {
    let found = try_find_text(buffer, needle, min_y);
    assert!(
        found.is_some(),
        "text {needle:?} not found in rendered frame"
    );
    found.unwrap_or_default()
}

fn try_find_text(buffer: &ratatui::buffer::Buffer, needle: &str, min_y: u16) -> Option<(u16, u16)> {
    let area = *buffer.area();
    for y in min_y..area.height {
        'col: for x in 0..area.width {
            let mut cx = x;
            for ch in needle.chars() {
                if cx >= area.width || buffer[(cx, y)].symbol() != ch.to_string() {
                    continue 'col;
                }
                cx += 1;
            }
            return Some((x, y));
        }
    }
    None
}

fn left_click(app: &App, area: Rect, column: u16, row: u16) -> Option<MouseOutcome> {
    mouse_outcome(
        app,
        area,
        mouse(MouseEventKind::Down(MouseButton::Left), column, row),
    )
}

#[test]
fn transport_clicks_land_on_the_drawn_chips() {
    let mut app = test_app();
    let area = Rect::new(0, 0, 120, 32);
    let buffer = render_frame(&mut app, 120, 32);
    let player_top = 32 - 13;
    // Anchor on the drawn ⏮ glyph; chips sit 10 columns apart
    // (chip starts 1/11/21, glyph 3 cells into each chip).
    let (prev_x, row) = find_text(&buffer, "⏮", player_top);
    assert_eq!(
        left_click(&app, area, prev_x, row),
        Some(MouseOutcome::Action(TuiAction::Previous))
    );
    assert_eq!(
        left_click(&app, area, prev_x + 10, row),
        Some(MouseOutcome::Action(TuiAction::PlayPause))
    );
    // The ⏭ chip used to fire PlayPause under the equal-thirds
    // split — the marquee regression this suite guards against.
    assert_eq!(
        left_click(&app, area, prev_x + 20, row),
        Some(MouseOutcome::Action(TuiAction::Next))
    );
    // The gap between chips is dead, not a misfire.
    assert_eq!(left_click(&app, area, prev_x + 5, row), None);
}

#[test]
fn volume_bar_click_sets_absolute_volume() {
    let mut app = test_app();
    let area = Rect::new(0, 0, 120, 32);
    let buffer = render_frame(&mut app, 120, 32);
    let player_top = 32 - 13;
    let (prev_x, primary_row) = find_text(&buffer, "⏮", player_top);
    // prev glyph sits at transport local col 4 → transport.x = prev_x - 5.
    let transport_x = prev_x - 5;
    let bar = crate::ui::transport_volume_bar_range(false);
    let mid = transport_x + 1 + bar.start + (bar.end - bar.start) / 2;
    let outcome = left_click(&app, area, mid, primary_row + 4);
    assert!(
        matches!(outcome, Some(MouseOutcome::Volume(_))),
        "expected Volume, got {outcome:?}"
    );
    if let Some(MouseOutcome::Volume(percent)) = outcome {
        assert!((40..=60).contains(&percent), "got {percent}%");
    }
}

#[test]
fn absolute_mouse_transport_obeys_seek_and_volume_capabilities() {
    let mut app = test_app();
    app.playback.item = Some(item("fake:track:first", "First"));
    app.provider_catalog = Some(provider_catalog(ProviderCaps {
        transport: Some(TransportCaps::default()),
        ..ProviderCaps::default()
    }));
    let area = Rect::new(0, 0, 120, 32);
    let buffer = render_frame(&mut app, 120, 32);
    let player = bottom_player_area(area);
    let inner = rect_inner(
        player,
        Margin {
            horizontal: 1,
            vertical: 1,
        },
    );
    let track = crate::ui::now_playing_layout(inner)
        .track
        .expect("track panel visible");
    let gauge = crate::ui::track_gauge_rect(track);
    let seek = mouse(
        MouseEventKind::Down(MouseButton::Left),
        gauge.x + gauge.width / 2,
        gauge.y,
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    handle_mouse(&mut app, area, seek, &tx).unwrap();
    assert_eq!(
        app.toast.as_deref(),
        Some("Seek Forward 15s is not supported by fake")
    );

    let (prev_x, primary_row) = find_text(&buffer, "⏮", 32 - 13);
    let transport_x = prev_x - 5;
    let bar = crate::ui::transport_volume_bar_range(false);
    let volume = mouse(
        MouseEventKind::Down(MouseButton::Left),
        transport_x + 1 + bar.start + (bar.end - bar.start) / 2,
        primary_row + 4,
    );
    handle_mouse(&mut app, area, volume, &tx).unwrap();
    assert_eq!(
        app.toast.as_deref(),
        Some("Volume Up is not supported by fake")
    );

    let capabilities = ProviderCaps {
        transport: Some(TransportCaps {
            seek: true,
            volume: true,
            ..TransportCaps::default()
        }),
        ..ProviderCaps::default()
    };
    app.provider_catalog = Some(provider_catalog(capabilities));
    assert!(app.action_supported(TuiAction::SeekForward));
    assert!(app.action_supported(TuiAction::VolumeUp));
    assert!(matches!(
        mouse_outcome(&app, area, seek),
        Some(MouseOutcome::Seek(_))
    ));
    assert!(matches!(
        mouse_outcome(&app, area, volume),
        Some(MouseOutcome::Volume(_))
    ));
}

#[test]
fn mouse_left_click_on_shuffle_chip_toggles_shuffle() {
    let app = test_app();
    let area = Rect::new(0, 0, 120, 32);
    // Toggle row is y=24 (transport.y + 4). Shuffle chip occupies
    // local cols 1..10 → global 81..90.
    let event = mouse(MouseEventKind::Down(MouseButton::Left), 85, 24);

    assert_eq!(
        mouse_outcome(&app, area, event),
        Some(MouseOutcome::Action(TuiAction::ToggleShuffle))
    );
}

#[test]
fn mouse_left_click_on_repeat_chip_cycles_repeat() {
    let app = test_app();
    let area = Rect::new(0, 0, 120, 32);
    // Default `repeat=""` → chip is " repeat " (8 wide) at local
    // cols 12..20 → global 92..100.
    let event = mouse(MouseEventKind::Down(MouseButton::Left), 96, 24);

    assert_eq!(
        mouse_outcome(&app, area, event),
        Some(MouseOutcome::Action(TuiAction::CycleRepeat))
    );
}

#[test]
fn mouse_left_click_on_like_chip_likes_current_track() {
    let app = test_app();
    let area = Rect::new(0, 0, 120, 32);
    // With default repeat width, like chip is " like " at local
    // cols 22..28 → global 102..108.
    let event = mouse(MouseEventKind::Down(MouseButton::Left), 105, 24);

    assert_eq!(
        mouse_outcome(&app, area, event),
        Some(MouseOutcome::Action(TuiAction::LikeSelection))
    );
}

#[test]
fn mouse_scroll_on_bottom_player_maps_to_volume() {
    let app = test_app();
    let area = Rect::new(0, 0, 120, 32);

    assert_eq!(
        mouse_outcome(&app, area, mouse(MouseEventKind::ScrollUp, 20, 23)),
        Some(MouseOutcome::Action(TuiAction::VolumeUp))
    );
    assert_eq!(
        mouse_outcome(&app, area, mouse(MouseEventKind::ScrollDown, 20, 23)),
        Some(MouseOutcome::Action(TuiAction::VolumeDown))
    );
}

#[test]
fn mouse_click_outside_bottom_transport_is_ignored() {
    let app = test_app();
    let area = Rect::new(0, 0, 120, 32);

    assert_eq!(
        mouse_outcome(
            &app,
            area,
            mouse(MouseEventKind::Down(MouseButton::Left), 20, 12)
        ),
        None
    );
    assert_eq!(
        mouse_outcome(
            &app,
            area,
            mouse(MouseEventKind::Down(MouseButton::Left), 20, 23)
        ),
        None
    );
}

#[test]
fn mouse_click_on_tab_switches_screen() {
    let app = test_app();
    let area = Rect::new(0, 0, 120, 32);

    // Resolve Library's drawn cell through the same layout the
    // renderer and hit-test share, so the click targets the chip
    // wherever the responsive tab strip puts it.
    let tabs = body_tabs_area(area);
    let (_, ranges) = ui::tab_strip_layout(0, tabs.width);
    let library = Screen::ALL
        .iter()
        .position(|screen| *screen == Screen::Library)
        .expect("library screen exists");
    let range = ranges
        .iter()
        .find(|(index, _)| *index == library)
        .map(|(_, range)| range.clone())
        .expect("library tab visible at 120 cols");
    let column = tabs.x + range.start + (range.end - range.start) / 2;

    assert_eq!(
        mouse_outcome(
            &app,
            area,
            mouse(MouseEventKind::Down(MouseButton::Left), column, 1)
        ),
        Some(MouseOutcome::Action(TuiAction::OpenLibrary))
    );
}

#[test]
fn mouse_click_on_search_group_row_selects_that_item() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![
        item("spotify:track:first", "First Song"),
        item("spotify:track:second", "Second Song"),
        item("spotify:artist:artist-one", "Artist One"),
    ];
    app.search_results[2].kind = MediaKind::Artist;
    let area = Rect::new(0, 0, 140, 32);
    let buffer = render_frame(&mut app, 140, 32);

    // Rows and type tabs both use the full visible-list index.
    let (x, y) = find_text(&buffer, "Second Song", 0);
    assert_eq!(left_click(&app, area, x, y), Some(MouseOutcome::Select(1)));
    let (x, y) = find_text(&buffer, "Artists 1", 0);
    assert_eq!(left_click(&app, area, x, y), Some(MouseOutcome::Select(2)));
    app.selected = 2;
    let buffer = render_frame(&mut app, 140, 32);
    let (x, y) = find_text(&buffer, "Artist One", 0);
    assert_eq!(left_click(&app, area, x, y), Some(MouseOutcome::Select(2)));
}

#[test]
fn mouse_click_on_home_queue_selects_queue_item() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.queue.session_active = true;
    app.queue.items = vec![item("spotify:track:next", "Next Queue Track")];
    let area = Rect::new(0, 0, 140, 32);
    let buffer = render_frame(&mut app, 140, 32);

    let (x, y) = find_text(&buffer, "Next Queue Track", 0);
    assert_eq!(left_click(&app, area, x, y), Some(MouseOutcome::Select(0)));
}

#[test]
fn mouse_click_on_progress_maps_to_seek_position() {
    let mut app = test_app();
    app.playback.item = Some(item("spotify:track:first", "First"));
    let area = Rect::new(0, 0, 120, 32);
    let buffer = render_frame(&mut app, 120, 32);

    // The hit-test and the renderer share `track_gauge_rect`;
    // prove the gauge really is drawn there (its time label sits
    // on that row), then click it.
    let player = bottom_player_area(area);
    let inner = rect_inner(
        player,
        Margin {
            horizontal: 1,
            vertical: 1,
        },
    );
    let track = crate::ui::now_playing_layout(inner)
        .track
        .expect("track panel visible at 120 cols");
    let gauge = crate::ui::track_gauge_rect(track);
    let (_, label_row) = find_text(&buffer, "/ 3:00", 0);
    assert_eq!(label_row, gauge.y, "gauge drawn on the hit-test row");

    let outcome = left_click(&app, area, gauge.x + gauge.width / 2, gauge.y);
    assert!(
        matches!(outcome, Some(MouseOutcome::Seek(_))),
        "expected Seek, got {outcome:?}"
    );
    if let Some(MouseOutcome::Seek(ms)) = outcome {
        // 3-minute track, mid-gauge click ≈ halfway.
        assert!((60_000..=120_000).contains(&ms), "{ms}");
    }
    // The row above the gauge is NOT a seek target (the old
    // hit-test sat one row off and made the visible gauge dead).
    assert_eq!(
        left_click(&app, area, gauge.x + gauge.width / 2, gauge.y - 1),
        None
    );
}

#[test]
fn fullscreen_queue_blocks_mouse_input_above_the_underlying_screen() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    app.queue.session_active = true;
    app.queue.items = (0..30)
        .map(|i| {
            let uri = ResourceUri::spotify(MediaKind::Track, format!("q{i:02}"))
                .unwrap()
                .as_uri();
            item(&uri, &format!("Qrow {i:02}"))
        })
        .collect();
    app.selected = 20;
    let area = Rect::new(0, 0, 100, 40);
    let buffer = render_frame(&mut app, 100, 40);

    // The overlay scrolls to the keyboard selection, but owns the screen:
    // mouse clicks must not leak through to the underlying Search screen.
    let (x, y) = find_text(&buffer, "Qrow 20", 0);
    assert_eq!(left_click(&app, area, x, y), None);
    let (x, y) = find_text(&buffer, "Qrow 19", 0);
    assert_eq!(left_click(&app, area, x, y), None);
}

#[test]
fn playlist_list_clicks_select_the_clicked_playlist() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.playlists = (0..3)
        .map(|i| Playlist {
            id: format!("pl{i}"),
            name: format!("Playlist Number {i}"),
            owner: "me".to_string(),
            tracks_total: 5,
            image_url: None,
            version_token: None,
        })
        .collect();
    let area = Rect::new(0, 0, 120, 32);
    let buffer = render_frame(&mut app, 120, 32);

    let (x, y) = find_text(&buffer, "Playlist Number 1", 0);
    assert_eq!(left_click(&app, area, x, y), Some(MouseOutcome::Select(2)));
    let (x, y) = find_text(&buffer, "Liked Songs", 0);
    assert_eq!(left_click(&app, area, x, y), Some(MouseOutcome::Select(0)));
}

#[test]
fn modal_blocks_all_mouse_input() {
    let mut app = test_app();
    let area = Rect::new(0, 0, 120, 32);
    let buffer = render_frame(&mut app, 120, 32);
    let player_top = 32 - 13;
    let (prev_x, row) = find_text(&buffer, "⏮", player_top);
    app.confirm_modal = Some(ConfirmModal {
        title: "Delete playlist?".to_string(),
        body: "really?".to_string(),
        on_confirm: ConfirmAction::Tui(TuiAction::DeleteSelectedPlaylist),
    });

    // With a destructive confirm open, clicks (and scroll-wheel
    // volume) must not act on the screen underneath.
    assert_eq!(left_click(&app, area, prev_x + 10, row), None);
    assert_eq!(
        mouse_outcome(&app, area, mouse(MouseEventKind::ScrollUp, 60, row)),
        None
    );
}

#[test]
fn mouse_click_on_rail_header_expands_or_hides_rail() {
    let mut app = test_app();
    app.right_rail = RightRailMode::Queue;
    let area = Rect::new(0, 0, 140, 32);
    let buffer = render_frame(&mut app, 140, 32);

    // Clicking the DRAWN "Q hide" text hides the rail (the old
    // hotspot was the rightmost 10 columns while the text sat on
    // the left of the title). min_y=2 skips the tab strip.
    let (hide_x, hide_y) = find_text(&buffer, "Q hide", 2);
    assert_eq!(
        left_click(&app, area, hide_x, hide_y),
        Some(MouseOutcome::Action(TuiAction::ToggleQueueRail))
    );
    // Title text outside the chip expands to fullscreen.
    assert_eq!(
        left_click(&app, area, hide_x.saturating_sub(5), hide_y),
        Some(MouseOutcome::Action(TuiAction::ToggleRailFullscreen))
    );
}

#[test]
fn diagnostics_logs_are_filterable_and_keyboard_scrollable() {
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Diagnostics);
    app.diagnostics_logs = vec![
        "info startup complete".to_string(),
        "warn spotify retry".to_string(),
        "error device unavailable".to_string(),
    ];
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Down), &tx).expect("down should scroll logs");
    assert_eq!(app.selected, 1);

    app.list_filter_query = "error".to_string();
    app.clamp_selection();

    assert_eq!(
        app.filtered_diagnostics_logs(),
        vec!["error device unavailable"]
    );
    assert_eq!(app.selected, 0);
}

#[test]
fn player_queue_is_keyboard_navigable() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.queue.session_active = true;
    app.queue.items = vec![
        item("spotify:track:first", "First"),
        item("spotify:track:second", "Second"),
    ];
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('j')), &tx).expect("j should move down");
    assert_eq!(app.selected, 1);

    handle_key(&mut app, key(KeyCode::Char('k')), &tx).expect("k should move up");
    assert_eq!(app.selected, 0);
}

#[test]
fn player_space_on_idle_queue_prefers_selected_track() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.queue.session_active = true;
    app.queue.items = vec![item("spotify:track:first", "First")];

    assert!(player_space_should_play_selected(&app));

    app.playback.item = Some(item("spotify:track:current", "Current"));
    assert!(!player_space_should_play_selected(&app));

    if let Some(current) = app.playback.item.as_mut() {
        current.duration_ms = 180_000;
    }
    app.playback.progress_ms = 180_000;
    assert!(player_space_should_play_selected(&app));
}

#[test]
fn playlist_space_can_start_selected_playlist_when_idle() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.playlists = vec![Playlist {
        id: "quiet-storm".to_string(),
        name: "Quiet Storm".to_string(),
        owner: "me".to_string(),
        tracks_total: 12,
        image_url: None,
        version_token: None,
    }];
    app.playlist_selected = 1;

    assert!(player_space_should_play_selected(&app));
}

#[test]
fn player_home_does_not_expose_saved_music_or_podcasts() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.queue.session_active = false;
    app.queue.items = vec![item("spotify:track:stale", "Stale Queue Track")];
    app.library_items = vec![
        item("spotify:track:first", "First Saved Track"),
        item_kind("spotify:album:album", "Saved Album", MediaKind::Album),
        item_kind("spotify:show:show", "Saved Show", MediaKind::Show),
        item_kind(
            "spotify:episode:episode",
            "Saved Episode",
            MediaKind::Episode,
        ),
        item_kind(
            "spotify:artist:artist",
            "Followed Artist",
            MediaKind::Artist,
        ),
    ];

    assert!(app.visible_items().is_empty());
    assert!(!player_space_should_play_selected(&app));
}

#[test]
fn inactive_queue_overlay_is_not_visible_or_playable() {
    let mut app = test_app();
    app.queue.session_active = false;
    app.queue.items = vec![item("spotify:track:first", "First")];

    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    assert!(app.visible_items().is_empty());
}

#[test]
fn angle_brackets_seek_on_player() {
    let mut app = test_app();

    assert_eq!(
        action_from_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('<'), KeyModifiers::SHIFT)
        ),
        Some(TuiAction::SeekBack)
    );
    assert_eq!(
        action_from_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('>'), KeyModifiers::SHIFT)
        ),
        Some(TuiAction::SeekForward)
    );
}

#[test]
fn text_input_captures_space_before_global_play_pause() {
    let mut app = test_app();
    app.search_input_active = true;
    let (tx, mut rx) = mpsc::unbounded_channel();

    let should_quit = handle_key(&mut app, key(KeyCode::Char(' ')), &tx)
        .expect("space key should handle while typing");

    assert!(!should_quit);
    assert_eq!(app.search_query, " ");
    assert!(
        !app.action_in_flight,
        "space must not dispatch playback while typing"
    );
    assert!(
        rx.try_recv().is_err(),
        "typing must not enqueue async daemon work"
    );
}

#[test]
fn current_list_filter_changes_visible_items_without_global_search_query() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_query = "luther".to_string();
    app.search_results = vec![
        item("spotify:track:alpha", "Alpha Song"),
        item("spotify:track:beta", "Beta Song"),
    ];
    app.list_filter_query = "beta".to_string();

    let visible = app.visible_items();

    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].uri, "spotify:track:beta");
    assert_eq!(
        app.search_query, "luther",
        "list filter must not mutate global search"
    );
}

#[test]
fn multi_select_queue_requests_follow_visible_list_order() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![
        item("spotify:track:first", "First"),
        item("spotify:track:second", "Second"),
    ];
    app.marked_uris.insert("spotify:track:second".to_string());
    app.marked_uris.insert("spotify:track:first".to_string());

    let requests = app.requests_for_action(TuiAction::QueueSelection);

    assert_eq!(
        requests,
        vec![
            Request::QueueAdd {
                uri: "spotify:track:first".to_string(),
            },
            Request::QueueAdd {
                uri: "spotify:track:second".to_string(),
            },
        ]
    );
}

#[test]
fn playlist_list_queue_request_targets_whole_playlist() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.playlists = vec![Playlist {
        id: "quiet-storm".to_string(),
        name: "Quiet Storm".to_string(),
        owner: "me".to_string(),
        tracks_total: 12,
        image_url: None,
        version_token: None,
    }];
    app.playlist_selected = 1;

    let requests = app.requests_for_action(TuiAction::QueueSelection);

    assert_eq!(
        requests,
        vec![Request::QueueAdd {
            uri: "spotify:playlist:quiet-storm".to_string(),
        }]
    );
}

#[test]
fn multi_select_add_to_playlist_batches_marked_uris_into_one_request() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.playlists = vec![Playlist {
        id: "playlist-1".to_string(),
        name: "Road Trip".to_string(),
        owner: "me".to_string(),
        tracks_total: 0,
        image_url: None,
        version_token: None,
    }];
    app.playlist_selected = 1;
    app.marked_uris.insert("spotify:track:first".to_string());
    app.marked_uris.insert("spotify:track:second".to_string());

    let requests = app.requests_for_action(TuiAction::AddSelectionToPlaylist);

    assert_eq!(
        requests,
        vec![Request::PlaylistAddItems {
            playlist: "playlist-1".to_string(),
            uris: vec![
                "spotify:track:first".to_string(),
                "spotify:track:second".to_string(),
            ],
            provider: None,
        }]
    );
}

#[test]
fn system_default_audio_output_clears_config_override() {
    assert_eq!(audio_output_config_value(SYSTEM_AUDIO_OUTPUT_LABEL), "");
    assert_eq!(
        audio_output_toast_label(SYSTEM_AUDIO_OUTPUT_LABEL),
        "system default"
    );
    assert_eq!(
        audio_output_config_value("MacBook Pro Speakers"),
        "MacBook Pro Speakers"
    );
}

#[tokio::test]
async fn enter_on_a_track_toast_surfaces_both_play_and_queue_shortcuts() {
    // User asked for queue/replace discoverability. After Enter
    // plays a track, the toast should name `e` so they learn the
    // append shortcut without reading docs.
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![item("spotify:track:wonder", "Wonderwall")];
    let (tx, _rx) = mpsc::unbounded_channel();

    let _ =
        handle_key(&mut app, key(KeyCode::Enter), &tx).expect("enter on a track should dispatch");

    let toast = app.toast.as_deref().unwrap_or_default();
    assert!(
        toast.contains("Wonderwall"),
        "toast should name the track that's now playing, got: {toast:?}"
    );
    assert!(
        toast.contains("queue replaced"),
        "toast should tell the user the queue was replaced, got: {toast:?}"
    );
    assert!(
        toast.contains('e'),
        "toast should hint at `e` as the alternative (append), got: {toast:?}"
    );
}

#[test]
fn device_order_is_stable_across_two_refreshes_with_different_active_flags() {
    // User reported: "The device list keeps changing and re-sorting
    // itself." Root cause: sort key included `is_active` which
    // flips between polls. The list must order on device identity
    // alone so the cursor doesn't chase rows.
    let mut app = test_app();
    app.devices = vec![
        device("dev-a", "Phone", true, false),
        device("dev-b", "Laptop", false, false),
        device("dev-c", "Speaker", false, false),
    ];
    let first = app
        .filtered_devices()
        .into_iter()
        .map(|d| d.id.unwrap_or_default())
        .collect::<Vec<_>>();

    // Second poll: active flag flipped to a different device, also
    // shuffled in the source list.
    app.devices = vec![
        device("dev-c", "Speaker", true, false),
        device("dev-a", "Phone", false, false),
        device("dev-b", "Laptop", false, false),
    ];
    let second = app
        .filtered_devices()
        .into_iter()
        .map(|d| d.id.unwrap_or_default())
        .collect::<Vec<_>>();

    assert_eq!(
        first, second,
        "device ordering must stay identity-stable across refreshes (no jumping rows)"
    );
}

#[test]
fn error_modal_persists_when_an_unrelated_background_command_succeeds() {
    // User reported that error modals "flash and close with barely
    // enough time to read." Root cause: any later successful
    // AsyncResult (a background refresh, an unrelated command)
    // silently wiped `app.error`. The contract is: errors stay
    // until the user dismisses them with Esc/Enter.
    let mut app = test_app();
    app.error = Some(
        "Spotify API 403 on POST /playlists/abc/tracks: scope playlist-modify-public required"
            .to_string(),
    );

    let success_result: CommandResult = CommandResult {
        message: Some("Pause confirmed".to_string()),
        request_refresh: false,
        ..CommandResult::default()
    };
    app.apply_async_result(AsyncResult::Command(Box::new(Ok(success_result))));

    assert!(
        app.error.is_some(),
        "Background success must NOT erase a still-unacknowledged error modal"
    );
    let surviving_error = app.error.as_ref().expect("error should still be set");
    assert!(
        surviving_error.contains("403"),
        "The original error text must remain readable: was {surviving_error:?}"
    );
    assert_eq!(
        app.toast.as_deref(),
        Some("Pause confirmed"),
        "The unrelated success should still apply its own toast/UI updates"
    );
}

#[test]
fn error_modal_persists_when_a_later_search_succeeds() {
    let mut app = test_app();
    app.error = Some("Spotify API 411 on PUT /me/tracks".to_string());
    app.search_query = "wonderwall".to_string();
    app.search_version = 7;
    app.is_searching = true;

    // Under streaming search, results land via DaemonEvent::SearchPage,
    // not the synchronous AsyncResult::Search arm. The event handler
    // must not clear a pending error modal.
    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::SearchPage {
        query: "wonderwall".to_string(),
        kind: MediaKind::Track,
        offset: 0,
        version: 7,
        items: vec![item("spotify:track:wonder", "Wonderwall")],
        provider: None,
    }));

    assert!(
        app.error.is_some(),
        "A successful search should not silently clear a pending error"
    );
    assert_eq!(
        app.search_results.len(),
        1,
        "The search results must still land"
    );
}

#[test]
fn error_modal_clears_when_user_presses_esc() {
    let mut app = test_app();
    app.error = Some("Spotify API 411".to_string());
    let (tx, _rx) = mpsc::unbounded_channel();

    let should_quit = handle_key(
        &mut app,
        crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &tx,
    )
    .expect("Esc should handle");

    assert!(!should_quit);
    assert!(
        app.error.is_none(),
        "Esc must dismiss the error so the user can move on"
    );
}

fn search_item(uri: &str, name: &str, kind: MediaKind) -> MediaItem {
    let mut m = item(uri, name);
    m.kind = kind;
    m
}

/// Library and Podcasts filter the same cache into separate screens.
/// Stable grouping preserves the SQL order within both surfaces.
#[test]
fn library_grouping_keeps_surface_order_stable() {
    let interleaved = vec![
        search_item("spotify:track:a", "A", MediaKind::Track),
        search_item("spotify:show:1", "Show 1", MediaKind::Show),
        search_item("spotify:album:b", "B", MediaKind::Album),
        search_item("spotify:episode:1", "Ep 1", MediaKind::Episode),
        search_item("spotify:artist:c", "C", MediaKind::Artist),
        search_item("spotify:show:2", "Show 2", MediaKind::Show),
        search_item("spotify:track:d", "D", MediaKind::Track),
    ];
    let partitioned = group_library_items_by_surface(interleaved);
    let uris: Vec<&str> = partitioned.iter().map(|i| i.uri.as_str()).collect();
    assert_eq!(
        uris,
        vec![
            // Music block keeps fetched_at_ms / name ordering from SQL.
            "spotify:track:a",
            "spotify:album:b",
            "spotify:artist:c",
            "spotify:track:d",
            // Podcasts block likewise.
            "spotify:show:1",
            "spotify:episode:1",
            "spotify:show:2",
        ],
        "music kinds must come before podcasts, and relative order inside each \
         panel must match the input — otherwise the SQL `ORDER BY` is silently \
         undone, which would surprise anyone debugging via the daemon CLI"
    );
}

#[test]
fn g_prefix_jumps_search_cursor_to_first_item_of_chosen_kind() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![
        search_item("spotify:track:1", "Song A", MediaKind::Track),
        search_item("spotify:track:2", "Song B", MediaKind::Track),
        search_item("spotify:artist:1", "Artist A", MediaKind::Artist),
        search_item("spotify:album:1", "Album A", MediaKind::Album),
        search_item("spotify:playlist:1", "Playlist A", MediaKind::Playlist),
    ];
    app.selected = 0; // start on Song A
    let (tx, _rx) = mpsc::unbounded_channel();

    // g, then r → jump to first Artist row.
    let _ = handle_key(&mut app, key(KeyCode::Char('g')), &tx).expect("g");
    let _ = handle_key(&mut app, key(KeyCode::Char('r')), &tx).expect("r");
    assert_eq!(app.selected, 2, "cursor should be on Artist A");

    // g, then b → jump to first Album.
    let _ = handle_key(&mut app, key(KeyCode::Char('g')), &tx).expect("g");
    let _ = handle_key(&mut app, key(KeyCode::Char('b')), &tx).expect("b");
    assert_eq!(app.selected, 3, "cursor should be on Album A");

    // g, then p → jump to first Playlist.
    let _ = handle_key(&mut app, key(KeyCode::Char('g')), &tx).expect("g");
    let _ = handle_key(&mut app, key(KeyCode::Char('p')), &tx).expect("p");
    assert_eq!(app.selected, 4, "cursor should be on Playlist A");

    // g, then t → back to first Track.
    let _ = handle_key(&mut app, key(KeyCode::Char('g')), &tx).expect("g");
    let _ = handle_key(&mut app, key(KeyCode::Char('t')), &tx).expect("t");
    assert_eq!(app.selected, 0, "cursor should land on Song A");
}

#[test]
fn g_prefix_uses_sorted_and_filtered_search_indices() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![
        search_item("spotify:track:one", "Zulu Track", MediaKind::Track),
        search_item("spotify:artist:one", "Alpha Artist", MediaKind::Artist),
        search_item(
            "spotify:playlist:one",
            "Middle Playlist",
            MediaKind::Playlist,
        ),
    ];
    app.search_sort = SearchSortData::Name;
    app.list_filter_query = "Alpha".to_string();
    let (tx, _rx) = mpsc::unbounded_channel();
    handle_key(&mut app, key(KeyCode::Char('g')), &tx).unwrap();
    handle_key(&mut app, key(KeyCode::Char('r')), &tx).unwrap();
    assert_eq!(
        app.selected_visible_item().unwrap().uri,
        "spotify:artist:one"
    );
    app.list_filter_query.clear();
    handle_key(&mut app, key(KeyCode::Char('g')), &tx).unwrap();
    handle_key(&mut app, key(KeyCode::Char('p')), &tx).unwrap();
    assert_eq!(
        app.selected_visible_item().unwrap().uri,
        "spotify:playlist:one"
    );
}

#[test]
fn search_list_navigation_stays_in_the_drawn_kind_after_sorting_and_filtering() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_sort = SearchSortData::Name;
    app.list_filter_query = "keep".to_string();
    for index in (0..14).rev() {
        app.search_results.push(search_item(
            &ResourceUri::spotify(MediaKind::Track, index.to_string())
                .unwrap()
                .as_uri(),
            &format!("{index:02} keep track"),
            MediaKind::Track,
        ));
        app.search_results.push(search_item(
            &ResourceUri::spotify(MediaKind::Artist, index.to_string())
                .unwrap()
                .as_uri(),
            &format!("{index:02} keep artist"),
            MediaKind::Artist,
        ));
    }
    app.search_results.push(search_item(
        "spotify:track:hidden",
        "00 filtered-out track",
        MediaKind::Track,
    ));
    app.selected = app
        .visible_items()
        .iter()
        .position(|item| item.uri == "spotify:track:0")
        .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let cases = [
        (KeyCode::Char('j'), 1),
        (KeyCode::Char('k'), 0),
        (KeyCode::Char('k'), 0),
        (KeyCode::PageDown, 10),
        (KeyCode::PageDown, 13),
        (KeyCode::Char('j'), 13),
        (KeyCode::PageUp, 3),
        (KeyCode::PageUp, 0),
        (KeyCode::End, 13),
        (KeyCode::Home, 0),
    ];
    for (code, expected) in cases {
        handle_key(&mut app, key(code), &tx).unwrap();
        assert_eq!(
            app.selected_play_target_uris(),
            vec![ResourceUri::spotify(MediaKind::Track, expected.to_string())
                .unwrap()
                .as_uri()],
            "{code:?} must select a displayed track"
        );
        assert_eq!(
            action_from_key(&mut app, key(KeyCode::Enter)),
            Some(TuiAction::PlaySelected)
        );
    }
    handle_key(&mut app, key(KeyCode::Tab), &tx).unwrap();
    assert_eq!(app.selected_item().unwrap().kind, MediaKind::Artist);
    handle_key(&mut app, key(KeyCode::Char('j')), &tx).unwrap();
    assert_eq!(app.selected_item().unwrap().uri, "spotify:artist:1");
    handle_key(&mut app, key(KeyCode::Char('g')), &tx).unwrap();
    handle_key(&mut app, key(KeyCode::Char('t')), &tx).unwrap();
    assert_eq!(app.selected_item().unwrap().uri, "spotify:track:0");

    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    app.queue.session_active = true;
    app.queue.items = vec![
        search_item("spotify:track:queue", "Queue track", MediaKind::Track),
        search_item("spotify:episode:queue", "Queue episode", MediaKind::Episode),
    ];
    app.selected = 0;
    app.list_filter_query.clear();
    app.move_down();
    assert_eq!(
        app.selected_item().unwrap().uri,
        "spotify:episode:queue",
        "fullscreen queue navigation must keep its own list"
    );
}

#[test]
fn playlist_play_uses_the_selected_filtered_track_with_playlist_context() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![
        item("spotify:track:first", "First"),
        item("spotify:track:second", "Second"),
    ];
    app.list_filter_query = "Second".to_string();
    assert_eq!(
        app.requests_for_action(TuiAction::PlaySelected),
        vec![Request::PlaybackCommand {
            command: PlaybackCommand::PlayUri {
                uri: "spotify:track:second".to_string(),
                context_uri: Some("spotify:playlist:mix".to_string()),
            },
        }]
    );
    app.list_filter_query = "missing".to_string();
    assert!(app.requests_for_action(TuiAction::PlaySelected).is_empty());
}

/// The initial search fanout fires offsets [0, 10, 20] in
/// parallel; the responses can land in any order. The flat list
/// must show pages in offset order regardless of arrival order,
/// so the user never sees items reshuffle mid-stream.
#[test]
fn search_pages_arriving_out_of_order_render_in_offset_order() {
    let mut app = test_app();
    app.search_query = "anything".to_string();
    app.search_version = 1;
    app.screen = Screen::Search;
    // Seed the pane the way start_search would.
    app.search_panes.insert(
        MediaKind::Track,
        SearchPaneState {
            loading: true,
            exhausted: false,
            error: None,
            next_offset: 0,
            pages: std::collections::BTreeMap::new(),
        },
    );

    // Offset 20 arrives FIRST (slow CDN, weird Spotify behaviour,
    // whatever — the fanout was parallel).
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Track,
            offset: 20,
            version: 1,
            items: vec![
                search_item("spotify:track:20", "Song 20", MediaKind::Track),
                search_item("spotify:track:21", "Song 21", MediaKind::Track),
            ],
            provider: None,
        },
    ));
    // Then offset 0.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Track,
            offset: 0,
            version: 1,
            items: vec![
                search_item("spotify:track:0", "Song 0", MediaKind::Track),
                search_item("spotify:track:1", "Song 1", MediaKind::Track),
            ],
            provider: None,
        },
    ));
    // Then offset 10.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Track,
            offset: 10,
            version: 1,
            items: vec![
                search_item("spotify:track:10", "Song 10", MediaKind::Track),
                search_item("spotify:track:11", "Song 11", MediaKind::Track),
            ],
            provider: None,
        },
    ));

    let uris: Vec<&str> = app.search_results.iter().map(|i| i.uri.as_str()).collect();
    assert_eq!(
        uris,
        vec![
            "spotify:track:0",
            "spotify:track:1",
            "spotify:track:10",
            "spotify:track:11",
            "spotify:track:20",
            "spotify:track:21",
        ],
        "items must be rendered in offset order regardless of which page arrived first \
         — otherwise the list reshuffles every time a slow page lands"
    );
}

/// Search results stream in from six parallel Spotify endpoints
/// (tracks/artists/albums/playlists/shows/episodes). Whichever
/// response arrived first used to land at index 0 — i.e. the
/// focused pane was a coin flip. Fix: the cursor snaps to the
/// first item of the highest-priority non-empty kind on every
/// streamed page, until the user steers.
#[test]
fn streaming_search_pages_snap_cursor_to_tracks_regardless_of_arrival_order() {
    let mut app = test_app();
    app.search_query = "anything".to_string();
    app.search_version = 1;
    app.screen = Screen::Search;
    // First page arrives: Podcasts. Spotify's podcast endpoint was
    // fastest this run. Pre-fix cursor would point at the show.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Show,
            offset: 0,
            version: 1,
            items: vec![search_item("spotify:show:1", "Pod A", MediaKind::Show)],
            provider: None,
        },
    ));
    // Second page: an Album. Cursor would jump to Album under the
    // pre-fix arrival-order behaviour (depending on insert order).
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Album,
            offset: 0,
            version: 1,
            items: vec![search_item("spotify:album:1", "Album A", MediaKind::Album)],
            provider: None,
        },
    ));
    // Third page: Tracks. Now Tracks exist, so the cursor MUST
    // snap to the first track regardless of when it arrived.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Track,
            offset: 0,
            version: 1,
            items: vec![
                search_item("spotify:track:1", "Song A", MediaKind::Track),
                search_item("spotify:track:2", "Song B", MediaKind::Track),
            ],
            provider: None,
        },
    ));

    let selected_kind = app
        .search_results
        .get(app.selected)
        .map(|i| i.kind.clone())
        .expect("selection should index into results");
    assert_eq!(
        selected_kind,
        MediaKind::Track,
        "cursor must snap to the first Track once any track lands, no matter what kind \
         arrived first — that was the random-pane bug"
    );
}

/// After the user steers, a late-arriving earlier-offset page
/// shifts everyone's index — but the cursor must keep tracking
/// the same URI, not the same numeric index. `#[tokio::test]`
/// because cursor-move actions can spawn pagination triggers on
/// the current runtime.
#[tokio::test]
async fn user_steered_cursor_follows_uri_when_earlier_page_arrives_later() {
    let mut app = test_app();
    app.search_query = "anything".to_string();
    app.search_version = 1;
    app.screen = Screen::Search;
    app.search_panes.insert(
        MediaKind::Track,
        SearchPaneState {
            loading: true,
            exhausted: false,
            error: None,
            next_offset: 0,
            pages: std::collections::BTreeMap::new(),
        },
    );

    // Offset 10 lands first.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Track,
            offset: 10,
            version: 1,
            items: vec![
                search_item("spotify:track:10", "Song 10", MediaKind::Track),
                search_item("spotify:track:11", "Song 11", MediaKind::Track),
            ],
            provider: None,
        },
    ));
    // User explicitly moves down to song 11.
    let (tx, _rx) = mpsc::unbounded_channel();
    let _ = handle_key(&mut app, key(KeyCode::Down), &tx).expect("down");
    assert_eq!(
        app.search_results[app.selected].uri, "spotify:track:11",
        "user moved cursor to song 11; precondition"
    );

    // Offset 0 lands AFTER. Rebuild shifts song 11 from index 1
    // to index 3 (now [song:0, song:1, song:10, song:11]).
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Track,
            offset: 0,
            version: 1,
            items: vec![
                search_item("spotify:track:0", "Song 0", MediaKind::Track),
                search_item("spotify:track:1", "Song 1", MediaKind::Track),
            ],
            provider: None,
        },
    ));
    assert_eq!(
        app.search_results[app.selected].uri, "spotify:track:11",
        "cursor must follow the URI the user picked, not the numeric index — \
         otherwise late-arriving earlier pages would silently jerk the cursor \
         to whatever happens to share the old index"
    );
}

#[test]
fn search_failed_clears_pane_loading_without_exhausting_it() {
    let mut app = test_app();
    app.search_query = "anything".to_string();
    app.search_version = 1;
    app.screen = Screen::Search;
    app.search_panes.insert(
        MediaKind::Track,
        SearchPaneState {
            loading: true,
            exhausted: false,
            error: None,
            next_offset: 10,
            pages: std::collections::BTreeMap::new(),
        },
    );

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::SearchFailed {
        query: "anything".to_string(),
        version: 1,
        kind: Some(MediaKind::Track),
        offset: Some(10),
        message: "search timed out".to_string(),
        provider: None,
    }));

    let pane = app
        .search_panes
        .get(&MediaKind::Track)
        .expect("track search pane should exist");
    assert!(!pane.loading);
    assert!(!pane.exhausted);
    assert_eq!(pane.error.as_deref(), Some("search timed out"));

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::SearchComplete {
        query: "anything".to_string(),
        version: 1,
        provider: None,
    }));
    let pane = &app.search_panes[&MediaKind::Track];
    assert!(
        !pane.exhausted,
        "remote completion must not turn a failed, retryable pane terminal"
    );
}

/// After the user has steered (arrow keys, `g <letter>`, or panel
/// cycle), subsequent streamed pages must NOT yank the cursor back
/// to Tracks. The user's last explicit choice wins.
#[test]
fn user_steered_cursor_survives_subsequent_streamed_pages() {
    let mut app = test_app();
    app.search_query = "anything".to_string();
    app.search_version = 1;
    app.screen = Screen::Search;

    // First page: tracks land.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Track,
            offset: 0,
            version: 1,
            items: vec![search_item("spotify:track:1", "Song A", MediaKind::Track)],
            provider: None,
        },
    ));
    // Artists too.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Artist,
            offset: 0,
            version: 1,
            items: vec![search_item(
                "spotify:artist:1",
                "Artist A",
                MediaKind::Artist,
            )],
            provider: None,
        },
    ));
    // User picks Artists pane via `g r`.
    let (tx, _rx) = mpsc::unbounded_channel();
    let _ = handle_key(&mut app, key(KeyCode::Char('g')), &tx).expect("g");
    let _ = handle_key(&mut app, key(KeyCode::Char('r')), &tx).expect("r");
    assert_eq!(
        app.search_results[app.selected].kind,
        MediaKind::Artist,
        "user just steered to Artists; precondition"
    );

    // Now a slow Albums page lands. Snap-to-preferred would pull
    // the cursor back to Tracks. It must not.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "anything".to_string(),
            kind: MediaKind::Album,
            offset: 0,
            version: 1,
            items: vec![search_item("spotify:album:1", "Album A", MediaKind::Album)],
            provider: None,
        },
    ));
    assert_eq!(
        app.search_results[app.selected].kind,
        MediaKind::Artist,
        "after the user has steered, new streaming pages must not yank the cursor — \
         auto-snap is a startup hint, not a recurring override"
    );
}

/// A brand-new search resets the steered flag — the next query
/// gets the auto-snap behaviour back. `#[tokio::test]` because
/// `start_search` spawns the request future on the current Tokio
/// runtime; the spawned task itself isn't what we're checking
/// (its first `await` never completes in tests) — we only need
/// the in-process state mutation that happens before the spawn.
#[tokio::test]
async fn fresh_search_query_re_enables_auto_snap() {
    let mut app = test_app();
    app.search_query = "first".to_string();
    app.search_version = 1;
    app.screen = Screen::Search;
    // Initial page + user steers away.
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "first".to_string(),
            kind: MediaKind::Track,
            offset: 0,
            version: 1,
            items: vec![search_item("spotify:track:1", "Song A", MediaKind::Track)],
            provider: None,
        },
    ));
    let (tx, _rx) = mpsc::unbounded_channel();
    // Steer to Artist (will toast 'no Artist results' but flip the flag).
    // Easier: simulate by calling set_active_selection (mouse-click path).
    app.apply_async_result(AsyncResult::DaemonEvent(
        spotuify_protocol::DaemonEvent::SearchPage {
            query: "first".to_string(),
            kind: MediaKind::Artist,
            offset: 0,
            version: 1,
            items: vec![search_item(
                "spotify:artist:1",
                "Artist A",
                MediaKind::Artist,
            )],
            provider: None,
        },
    ));
    let _ = handle_key(&mut app, key(KeyCode::Char('g')), &tx).expect("g");
    let _ = handle_key(&mut app, key(KeyCode::Char('r')), &tx).expect("r");
    assert!(
        app.search_user_steered,
        "g+r should mark the search as steered (precondition)"
    );

    // Start a new search → flag resets. Use start_search internal.
    app.search_query = "second".to_string();
    start_search(&mut app, &tx);
    assert!(
        !app.search_user_steered,
        "new search must clear the steered flag so the next results land on Tracks"
    );
}

#[test]
fn g_prefix_jump_to_missing_kind_shows_toast_and_keeps_cursor() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![search_item("spotify:track:1", "Song A", MediaKind::Track)];
    app.selected = 0;
    let (tx, _rx) = mpsc::unbounded_channel();

    let _ = handle_key(&mut app, key(KeyCode::Char('g')), &tx).expect("g");
    let _ = handle_key(&mut app, key(KeyCode::Char('s')), &tx).expect("s");

    assert_eq!(
        app.selected, 0,
        "cursor should not move when target kind is absent"
    );
    assert!(
        app.toast.as_deref().is_some_and(|t| t.contains("No")),
        "should toast \"no <kind> results\""
    );
}

#[test]
fn add_to_playlist_opens_picker_without_leaving_current_screen() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![item("spotify:track:first", "First")];
    app.playlists = vec![Playlist {
        id: "playlist-1".to_string(),
        name: "Road Trip".to_string(),
        owner: "me".to_string(),
        tracks_total: 0,
        image_url: None,
        version_token: None,
    }];
    let (tx, mut rx) = mpsc::unbounded_channel();

    let should_quit = handle_key(&mut app, key(KeyCode::Char('A')), &tx)
        .expect("add-to-playlist key should handle");

    assert!(!should_quit);
    assert_eq!(app.screen, Screen::Search);
    assert!(app.playlist_picker.is_some());
    let picker = app
        .playlist_picker
        .as_ref()
        .expect("add-to-playlist should open picker");
    assert_eq!(picker.uris, vec!["spotify:track:first"]);
    assert!(rx.try_recv().is_err(), "opening picker is local UI state");
}

#[test]
fn playlist_picker_builds_one_add_request_per_selected_playlist() {
    let mut app = test_app();
    app.playlists = vec![
        Playlist {
            id: "playlist-1".to_string(),
            name: "Road Trip".to_string(),
            owner: "me".to_string(),
            tracks_total: 0,
            image_url: None,
            version_token: None,
        },
        Playlist {
            id: "playlist-2".to_string(),
            name: "Gym".to_string(),
            owner: "me".to_string(),
            tracks_total: 0,
            image_url: None,
            version_token: None,
        },
    ];
    app.playlist_picker = Some(PlaylistPickerModal {
        uris: vec!["spotify:track:first".to_string()],
        selected: 0,
        selected_playlist_ids: HashSet::from(["playlist-2".to_string(), "playlist-1".to_string()]),
    });

    let requests = playlist_picker_requests(&app);

    assert_eq!(
        requests,
        vec![
            Request::PlaylistAddItems {
                playlist: "playlist-1".to_string(),
                uris: vec!["spotify:track:first".to_string()],
                provider: None,
            },
            Request::PlaylistAddItems {
                playlist: "playlist-2".to_string(),
                uris: vec!["spotify:track:first".to_string()],
                provider: None,
            },
        ]
    );
}

#[test]
fn command_palette_exposes_diagnostics_from_any_screen() {
    let mut app = test_app();
    app.screen = Screen::Podcasts;
    let (tx, _) = mpsc::unbounded_channel();

    let should_quit = apply_tui_action(&mut app, TuiAction::OpenCommandPalette, &tx)
        .expect("command palette action should handle");

    assert!(!should_quit);
    assert!(app.command_palette.visible);
    let labels = app
        .command_palette
        .visible_commands()
        .into_iter()
        .map(|command| command.label)
        .collect::<Vec<_>>();
    assert!(labels.contains(&"Diagnostics"));
}

#[test]
fn palette_diagnostics_command_opens_overlay_without_changing_tab() {
    let mut app = test_app();
    app.screen = Screen::Podcasts;
    let (tx, _) = mpsc::unbounded_channel();

    apply_tui_action(&mut app, TuiAction::OpenDiagnostics, &tx)
        .expect("diagnostics command should handle");

    assert_eq!(app.screen, Screen::Podcasts);
    assert_eq!(app.fullscreen_panel, Some(FullscreenPanel::Diagnostics));
}

#[test]
fn queue_shortcut_opens_overlay_without_changing_tab() {
    let mut app = test_app();
    app.screen = Screen::Library;
    let (tx, _) = mpsc::unbounded_channel();

    assert_eq!(
        action_from_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT)
        ),
        Some(TuiAction::OpenQueue)
    );
    apply_tui_action(&mut app, TuiAction::OpenQueue, &tx).expect("queue command should handle");

    assert_eq!(app.screen, Screen::Library);
    assert_eq!(app.fullscreen_panel, Some(FullscreenPanel::Queue));
}

#[test]
fn library_and_podcasts_filter_the_same_cached_state() {
    let mut app = test_app();
    app.library_items = vec![
        item("spotify:track:liked", "Liked Track"),
        item_kind("spotify:album:saved", "Saved Album", MediaKind::Album),
        item_kind("spotify:show:followed", "Followed Show", MediaKind::Show),
        item_kind(
            "spotify:episode:cached",
            "Cached Episode",
            MediaKind::Episode,
        ),
    ];

    app.screen = Screen::Library;
    let music = app.visible_items();
    assert_eq!(
        music
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Liked Track", "Saved Album"]
    );

    app.screen = Screen::Podcasts;
    let shows = app.visible_items();
    assert_eq!(
        shows
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Followed Show"]
    );
}

#[test]
fn opening_pinned_liked_songs_reuses_cached_saved_tracks() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.playlist_selected = 0;
    app.library_items = vec![
        item("spotify:track:liked", "Liked Track"),
        item_kind("spotify:show:followed", "Followed Show", MediaKind::Show),
    ];
    let (tx, _) = mpsc::unbounded_channel();

    open_playlist(&mut app, &tx);

    assert!(app.is_liked_songs_open());
    assert_eq!(app.selected_playlist_name.as_deref(), Some("Liked Songs"));
    assert_eq!(
        app.visible_items()
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Liked Track"]
    );
}

#[test]
fn number_row_maps_only_to_the_seven_tabs() {
    let mut app = test_app();
    let expected = [
        ('1', TuiAction::OpenPlayer),
        ('2', TuiAction::OpenSearch),
        ('3', TuiAction::OpenLibrary),
        ('4', TuiAction::OpenPlaylists),
        ('5', TuiAction::OpenPodcasts),
        ('6', TuiAction::OpenHistory),
        ('7', TuiAction::OpenNotifications),
        ('8', TuiAction::OpenBookmarks),
    ];
    for (key_code, action) in expected {
        assert_eq!(
            action_from_key(&mut app, key(KeyCode::Char(key_code))),
            Some(action)
        );
    }
    for key_code in ['9', '0'] {
        assert_eq!(
            action_from_key(&mut app, key(KeyCode::Char(key_code))),
            None
        );
    }
}

#[test]
fn capital_d_opens_device_picker_preselecting_active_device() {
    let mut app = test_app();
    app.screen = Screen::Player;
    // filtered_devices() sorts by id; ensure preselect tracks
    // `is_active` after sorting, not the raw input order.
    app.devices = vec![
        device("dev-a", "Phone", false, false),
        device("dev-b", "Laptop", true, false),
        device("dev-c", "Speaker", false, false),
    ];
    let (tx, _rx) = mpsc::unbounded_channel();

    let should_quit =
        handle_key(&mut app, key(KeyCode::Char('D')), &tx).expect("D opens device picker");

    assert!(!should_quit);
    assert_eq!(
        app.screen,
        Screen::Player,
        "picker is an overlay, not a screen switch"
    );
    let picker = app
        .device_picker
        .as_ref()
        .expect("D should open the device picker");
    let sorted = app.filtered_devices();
    assert_eq!(
        sorted[picker.selected].id.as_deref(),
        Some("dev-b"),
        "active device should be preselected"
    );
}

#[test]
fn device_picker_key_wins_on_destructive_screens_and_delete_remains_available() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.playlists = vec![Playlist {
        id: "playlist-1".to_string(),
        name: "Road Trip".to_string(),
        owner: "me".to_string(),
        tracks_total: 12,
        image_url: None,
        version_token: None,
    }];
    app.playlist_selected = 1;
    app.devices = vec![device("dev-a", "Phone", false, false)];
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('D')), &tx).expect("D opens device picker");
    assert!(app.device_picker.is_some());
    assert!(app.confirm_modal.is_none());

    app.device_picker = None;
    handle_key(&mut app, key(KeyCode::Delete), &tx).expect("Delete opens confirmation");
    assert!(app.confirm_modal.is_some());
}

#[test]
fn device_picker_retains_device_filtering() {
    let mut app = test_app();
    app.devices = vec![
        device("dev-a", "Phone", false, false),
        device("dev-b", "Laptop", true, false),
    ];
    app.device_picker = Some(DevicePickerModal { selected: 1 });
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("Ctrl-f starts filtering");
    for character in "Lap".chars() {
        handle_key(&mut app, key(KeyCode::Char(character)), &tx).expect("typing filters devices");
    }

    assert!(app.list_filter_active);
    assert_eq!(app.filtered_devices().len(), 1);
    assert_eq!(app.filtered_devices()[0].name, "Laptop");
    assert_eq!(
        app.device_picker.as_ref().map(|picker| picker.selected),
        Some(0)
    );
}

#[tokio::test]
async fn enter_on_device_picker_transfers_to_selected_device() {
    let mut app = test_app();
    app.devices = vec![
        device("dev-a", "Phone", false, false),
        device("dev-b", "Laptop", true, false),
    ];
    // Pretend the cursor moved to the second sorted entry.
    let sorted = app.filtered_devices();
    let target_idx = sorted
        .iter()
        .position(|d| d.id.as_deref() == Some("dev-b"))
        .expect("dev-b should be present in filtered devices");
    app.device_picker = Some(DevicePickerModal {
        selected: target_idx,
    });
    let (tx, _rx) = mpsc::unbounded_channel();

    let should_quit = handle_key(&mut app, key(KeyCode::Enter), &tx).expect("Enter transfers");

    assert!(!should_quit);
    assert!(
        app.device_picker.is_none(),
        "picker should close after transfer"
    );
    // `begin_action` is the synchronous gate inside `command_then_refresh`;
    // its flag flipping to true is proof that the transfer dispatched
    // (the async tokio::spawn races the test, so we can't observe the
    // channel send directly without a runtime tick).
    assert!(
        app.action_in_flight,
        "Enter on a picked device should dispatch a transfer command"
    );
}

#[tokio::test]
async fn device_picker_volume_controls_the_selected_device() {
    let mut app = test_app();
    app.devices = vec![device("dev-a", "Phone", false, false)];
    app.device_picker = Some(DevicePickerModal { selected: 0 });
    let (tx, _rx) = mpsc::unbounded_channel();

    let should_quit = handle_key(&mut app, key(KeyCode::Char('+')), &tx)
        .expect("plus adjusts selected device volume");

    assert!(!should_quit);
    assert!(app.device_picker.is_some(), "volume keeps the picker open");
    assert!(
        app.action_in_flight,
        "inactive selected device should dispatch transfer then volume"
    );
}

#[tokio::test]
async fn transportless_existing_device_picker_is_close_only() {
    let mut app = test_app();
    app.devices = vec![device("dev-a", "Stale Speaker", true, false)];
    app.device_picker = Some(DevicePickerModal { selected: 0 });
    app.list_filter_active = true;
    app.list_filter_query = "Stale".to_string();
    app.provider_catalog = Some(provider_catalog(ProviderCaps::default()));
    let (tx, _rx) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('x')), &tx)
        .expect("unsupported picker should ignore filter input");
    assert_eq!(app.list_filter_query, "Stale");
    assert_eq!(
        app.device_picker.as_ref().map(|picker| picker.selected),
        Some(0)
    );

    app.list_filter_active = false;
    handle_key(&mut app, key(KeyCode::Enter), &tx)
        .expect("unsupported picker should ignore transfer");
    handle_key(&mut app, key(KeyCode::Char('+')), &tx)
        .expect("unsupported picker should ignore volume");
    handle_key(&mut app, key(KeyCode::Char('O')), &tx)
        .expect("unsupported picker should ignore output switching");
    assert!(app.device_picker.is_some());
    assert!(app.audio_output_picker.is_none());
    assert!(!app.action_in_flight);

    handle_key(&mut app, key(KeyCode::Esc), &tx).expect("unsupported picker should still close");
    assert!(app.device_picker.is_none());
    assert!(!app.list_filter_active);
    assert!(app.list_filter_query.is_empty());
}

#[test]
fn esc_on_device_picker_cancels_without_transferring() {
    let mut app = test_app();
    app.devices = vec![device("dev-a", "Phone", false, false)];
    app.device_picker = Some(DevicePickerModal { selected: 0 });
    let (tx, mut rx) = mpsc::unbounded_channel();

    let _ = handle_key(&mut app, key(KeyCode::Esc), &tx).expect("Esc cancels");

    assert!(app.device_picker.is_none());
    assert!(rx.try_recv().is_err(), "cancel must not dispatch anything");
}

#[test]
fn filtered_devices_order_by_identity_so_active_flag_changes_dont_jump_rows() {
    // Identity-first ordering (rather than `is_active` first) is
    // what the user requested. The active/restricted state still
    // appears in the row data; it just doesn't drive the sort key.
    let mut app = test_app();
    app.devices = vec![
        device("z", "Bedroom", false, false),
        device("r", "AirPlay", false, true),
        device("a", "Desk", true, false),
        device("b", "Basement", false, false),
    ];

    let ids = app
        .filtered_devices()
        .into_iter()
        .map(|device| device.id.unwrap_or_default())
        .collect::<Vec<_>>();

    assert_eq!(
        ids,
        vec![
            "a".to_string(),
            "b".to_string(),
            "r".to_string(),
            "z".to_string()
        ],
        "devices should appear in id order, regardless of which one is active"
    );
}

#[test]
fn app_starts_with_right_rail_hidden() {
    let app = test_app();

    assert_eq!(app.right_rail, RightRailMode::Hidden);
}

#[test]
fn uppercase_l_toggles_lyrics_rail_without_leaving_current_screen() {
    let mut app = test_app();
    app.screen = Screen::Library;
    app.last_library_sync = Some(Instant::now());
    app.playback.item = Some(item("spotify:track:lyrics", "Lyrics Track"));
    let (tx, mut rx) = mpsc::unbounded_channel();

    let should_quit =
        handle_key(&mut app, key(KeyCode::Char('L')), &tx).expect("lyrics key should handle");

    assert!(!should_quit);
    assert_eq!(app.screen, Screen::Library);
    assert_eq!(app.right_rail, RightRailMode::Lyrics);
    assert!(!app.lyrics_loading);
    assert!(app.refresh_requested);
    assert!(
        refresh_plan(&app).lyrics,
        "opening lyrics rail should schedule the fetch instead of blocking it"
    );
    assert!(
        rx.try_recv().is_err(),
        "opening lyrics rail should reuse refresh path"
    );

    let should_quit =
        handle_key(&mut app, key(KeyCode::Char('L')), &tx).expect("lyrics key should handle");

    assert!(!should_quit);
    assert_eq!(app.screen, Screen::Library);
    assert_eq!(app.right_rail, RightRailMode::Hidden);
}

#[test]
fn uppercase_q_toggles_queue_rail_without_leaving_current_screen() {
    let mut app = test_app();
    app.screen = Screen::Search;
    let (tx, mut rx) = mpsc::unbounded_channel();

    let should_quit =
        handle_key(&mut app, key(KeyCode::Char('Q')), &tx).expect("queue key should handle");

    assert!(!should_quit);
    assert_eq!(app.screen, Screen::Search);
    assert_eq!(app.right_rail, RightRailMode::Queue);
    assert!(app.refresh_requested);
    assert!(
        rx.try_recv().is_err(),
        "opening queue rail should reuse refresh path"
    );

    let should_quit =
        handle_key(&mut app, key(KeyCode::Char('Q')), &tx).expect("queue key should handle");

    assert!(!should_quit);
    assert_eq!(app.screen, Screen::Search);
    assert_eq!(app.right_rail, RightRailMode::Hidden);
}

#[test]
fn uppercase_h_toggles_hints_rail_without_requesting_refresh() {
    let mut app = test_app();
    app.screen = Screen::Library;
    let (tx, mut rx) = mpsc::unbounded_channel();

    let should_quit =
        handle_key(&mut app, key(KeyCode::Char('H')), &tx).expect("hints key should handle");

    assert!(!should_quit);
    assert_eq!(app.screen, Screen::Library);
    assert_eq!(app.right_rail, RightRailMode::Hints);
    assert!(!app.refresh_requested);
    assert!(
        rx.try_recv().is_err(),
        "opening hints rail is local TUI state only"
    );
}

#[test]
fn uppercase_f_expands_and_closes_active_queue_rail() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.right_rail = RightRailMode::Queue;
    let (tx, _) = mpsc::unbounded_channel();

    handle_key(&mut app, key(KeyCode::Char('F')), &tx).expect("fullscreen key should handle");

    assert_eq!(app.screen, Screen::Search);
    assert_eq!(app.fullscreen_panel, Some(FullscreenPanel::Queue));

    handle_key(&mut app, key(KeyCode::Esc), &tx).expect("esc should close fullscreen panel");

    assert_eq!(app.fullscreen_panel, None);
    assert_eq!(app.right_rail, RightRailMode::Queue);
}

#[test]
fn daemon_queue_event_writes_queue_directly_without_refresh() {
    let mut app = test_app();
    let queue = Queue {
        currently_playing: Some(track_with_image("spotify:track:first", None)),
        items: Vec::new(),
        ..Default::default()
    };

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::QueueChanged {
        action: "queue".to_string(),
        uris: vec!["spotify:track:first".to_string()],
        queue: Some(queue),
    }));

    // Push-only contract: event is the sole writer for self.queue.
    // No refresh round-trip needed — that's the whole point.
    assert!(
        !app.refresh_requested,
        "queue event must not trigger a refresh (single-writer contract)"
    );
    assert_eq!(
        app.queue
            .currently_playing
            .as_ref()
            .map(|item| item.uri.as_str()),
        Some("spotify:track:first")
    );
    assert!(app.queue_updated_at.is_some());
    assert_eq!(app.toast.as_deref(), Some("Queue updated: 1 item(s)"));
}

#[test]
fn transient_inactive_queue_event_preserves_active_queue() {
    let mut app = test_app();
    app.queue = Queue {
        currently_playing: Some(track_with_image("spotify:track:current", None)),
        items: vec![track_with_image("spotify:track:next", None)],
        session_active: true,
        as_of_ms: 1,
    };
    app.queue_updated_at = Some(Instant::now());

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::QueueChanged {
        action: "refreshed".to_string(),
        uris: Vec::new(),
        queue: Some(Queue {
            session_active: false,
            as_of_ms: 2,
            ..Default::default()
        }),
    }));

    assert!(app.queue.session_active);
    assert_eq!(
        app.queue
            .items
            .iter()
            .map(|item| item.uri.as_str())
            .collect::<Vec<_>>(),
        ["spotify:track:next"]
    );
}

#[test]
fn durable_inactive_queue_replaces_after_grace() {
    let mut app = test_app();
    app.queue = Queue {
        items: vec![track_with_image("spotify:track:stale", None)],
        session_active: true,
        ..Default::default()
    };
    app.queue_updated_at = Some(
        Instant::now()
            .checked_sub(TRANSIENT_QUEUE_INACTIVE_GRACE + Duration::from_secs(1))
            .expect("valid prior instant"),
    );

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::QueueChanged {
        action: "inactive".to_string(),
        uris: Vec::new(),
        queue: Some(Queue::default()),
    }));

    assert!(!app.queue.session_active);
    assert!(app.queue.items.is_empty());
}

#[test]
fn successful_background_refresh_does_not_dismiss_command_error() {
    let mut app = test_app();
    app.error = Some("Spotify API 411 on PUT /me/player/seek".to_string());

    let mut snapshot = empty_refresh_snapshot();
    snapshot.elapsed_ms = 12;
    app.apply_refresh(snapshot);

    assert_eq!(
        app.error.as_deref(),
        Some("Spotify API 411 on PUT /me/player/seek")
    );
}

#[test]
fn refresh_plan_loads_stale_library_when_library_visible() {
    let mut app = test_app();
    app.screen = Screen::Library;

    let plan = refresh_plan(&app);

    assert_eq!(
        plan,
        RefreshPlan {
            library: true,
            diagnostics: false,
            lyrics: false,
        }
    );
}

#[test]
fn refresh_plan_skips_library_on_player_startup() {
    let app = test_app();

    let plan = refresh_plan(&app);

    assert_eq!(
        plan,
        RefreshPlan {
            library: false,
            diagnostics: false,
            lyrics: false,
        }
    );
}

#[test]
fn refresh_plan_loads_lyrics_when_lyrics_rail_is_open_on_any_screen() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.right_rail = RightRailMode::Lyrics;
    app.last_library_sync = Some(Instant::now());
    app.playback.item = Some(item("spotify:track:lyrics", "Lyrics Track"));

    let plan = refresh_plan(&app);

    assert_eq!(
        plan,
        RefreshPlan {
            library: false,
            diagnostics: false,
            lyrics: true,
        }
    );
}

#[test]
fn requesting_visible_lyrics_does_not_pre_mark_loading_and_block_fetch() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.right_rail = RightRailMode::Lyrics;
    app.last_library_sync = Some(Instant::now());
    app.playback.item = Some(item("spotify:track:lyrics", "Lyrics Track"));

    app.request_lyrics_if_visible();

    assert!(!app.lyrics_loading);
    assert!(app.refresh_requested);
    assert!(
        refresh_plan(&app).lyrics,
        "refresh plan must still enqueue the lyrics request"
    );
}

#[test]
fn force_media_refresh_requests_cover_and_lyrics_for_current_track() {
    let mut app = test_app();
    let mut current = item("spotify:track:lyrics", "Lyrics Track");
    current.image_url = Some("https://i.scdn.co/image/current".to_string());
    app.playback.item = Some(current);
    let (tx, _rx) = mpsc::unbounded_channel();

    request_force_media(&mut app, &tx);

    assert_eq!(
        app.current_art_url.as_deref(),
        Some("https://i.scdn.co/image/current")
    );
    assert!(app.lyrics_loading);
    assert!(app.lyrics_error.is_none());
}

#[test]
fn refresh_plan_does_not_retry_failed_lyrics_for_same_track() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.right_rail = RightRailMode::Lyrics;
    app.last_library_sync = Some(Instant::now());
    app.playback.item = Some(item("spotify:track:lyrics", "Lyrics Track"));
    app.lyrics_failed_track_uri = Some("spotify:track:lyrics".to_string());
    app.lyrics_error = Some("operation timed out after 10s".to_string());

    assert_eq!(
        refresh_plan(&app),
        RefreshPlan {
            library: false,
            diagnostics: false,
            lyrics: false,
        }
    );

    app.lyrics_failed_track_uri = None;
    assert!(refresh_plan(&app).lyrics);
}

#[test]
fn apply_refresh_marks_lyrics_failure_for_active_track() {
    let mut app = test_app();
    app.playback.item = Some(item("spotify:track:lyrics", "Lyrics Track"));

    let mut snapshot = empty_refresh_snapshot();
    snapshot.lyrics_error = Some("operation timed out after 10s".to_string());
    snapshot.lyrics_error_track_uri = Some("spotify:track:lyrics".to_string());
    app.apply_refresh(snapshot);

    assert_eq!(
        app.lyrics_failed_track_uri.as_deref(),
        Some("spotify:track:lyrics")
    );
    assert!(!app.lyrics_loading);
}

#[test]
fn format_mutation_toast_strips_spotify_client_prefix_and_uses_outcome_label() {
    use spotuify_protocol::ReceiptStatus;

    assert_eq!(
        format_mutation_toast(ReceiptStatus::Confirmed, "Saved Wonderwall"),
        Toast::success("Confirmed: Saved Wonderwall")
    );
    assert_eq!(
        format_mutation_toast(
            ReceiptStatus::Failed,
            "Spotify client error: Office Echo isn't available right now (Spotify 404); pick another device with [D]"
        ),
        Toast::error("Failed: Office Echo isn't available right now (Spotify 404); pick another device with [D]")
    );
}

#[test]
fn mutation_events_drive_pending_receipt_state() {
    let mut app = test_app();
    let receipt_id = spotuify_protocol::ReceiptId::new_v7();

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::MutationAccepted {
        receipt_id,
        action: "playlist-add".to_string(),
    }));

    assert_eq!(app.pending_receipts.len(), 1);
    assert_eq!(app.pending_receipts[0].action, "playlist-add");

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::MutationFinalized {
        receipt_id,
        status: spotuify_protocol::ReceiptStatus::Confirmed,
        message: "done".to_string(),
    }));

    assert!(app.pending_receipts.is_empty());
    assert!(app.refresh_requested);
}

#[test]
fn client_preferences_event_applies_in_place_without_a_toast_or_refresh() {
    let mut app = test_app();
    app.set_viz_style("bars");
    app.viz_color_scheme = "spotify-green".to_string();
    app.toast = None;
    app.refresh_requested = false;

    app.apply_async_result(AsyncResult::DaemonEvent(
        DaemonEvent::ClientPreferencesChanged {
            preferences: spotuify_core::ClientPreferences {
                viz_color_scheme: Some("rainbow".to_string()),
                viz_style: Some("flame".to_string()),
                theme: None,
            },
        },
    ));

    assert_eq!(app.viz_style, "flame");
    assert_eq!(app.viz_color_scheme, "rainbow");
    // Nothing was reloaded and nothing needs refetching: the user sees the
    // change itself, so announcing it would just clobber the acting
    // surface's own toast.
    assert!(app.toast.is_none(), "preference changes must not toast");
    assert!(
        !app.refresh_requested,
        "the event carries the new preferences, so there is nothing to refetch"
    );
}

#[test]
fn client_preferences_event_ignores_a_style_a_newer_daemon_knows_about() {
    let mut app = test_app();
    app.set_viz_style("matrix");

    app.apply_async_result(AsyncResult::DaemonEvent(
        DaemonEvent::ClientPreferencesChanged {
            preferences: spotuify_core::ClientPreferences {
                viz_color_scheme: None,
                viz_style: Some("kaleidoscope".to_string()),
                theme: None,
            },
        },
    ));

    assert_eq!(
        app.viz_style, "bars",
        "an unknown style normalizes rather than blanking the panel"
    );
}

#[test]
fn rate_limit_and_auth_events_drive_banner_state() {
    let mut app = test_app();

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::RateLimited {
        retry_after_secs: 7,
        scope: "GET /me/tracks".to_string(),
        provider: None,
    }));

    assert!(matches!(
        app.banner,
        Some(BannerState::RateLimited {
            retry_after_secs: 7,
            ..
        })
    ));

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::AuthError {
        kind: spotuify_protocol::AuthErrorKind::InvalidGrant,
        provider: None,
    }));

    assert!(matches!(
        app.banner,
        Some(BannerState::Auth {
            kind: spotuify_protocol::AuthErrorKind::InvalidGrant
        })
    ));
}

#[test]
fn provider_policy_event_names_provider_without_spotify_assumptions() {
    let mut app = test_app();

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::ProviderPolicy {
        provider: ProviderId::new("nebula").unwrap(),
        reason: "region restricted".to_string(),
    }));

    let error = app.error.expect("provider policy error");
    assert!(error.contains("nebula"), "{error}");
    assert!(error.contains("region restricted"), "{error}");
    assert!(!error.contains("Spotify"), "{error}");
    assert!(!error.contains("Premium"), "{error}");
}

#[test]
fn provider_policy_clear_and_seed_use_exact_identity() {
    let mut app = test_app();
    let provider = ProviderId::new("nebula").unwrap();

    app.show_provider_policy(provider.clone(), "old restriction".to_string());
    app.show_provider_policy(provider.clone(), "new restriction".to_string());
    app.clear_provider_policy(provider.clone(), "old restriction".to_string());
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("new restriction")));

    app.dismiss_provider_policy_error();
    app.error = None;
    app.reconcile_provider_policies(vec![ProviderPolicyNotice {
        provider: provider.clone(),
        reason: "new restriction".to_string(),
    }]);
    assert!(
        app.error.is_none(),
        "identical seed must preserve dismissal"
    );

    app.clear_provider_policy(provider.clone(), "new restriction".to_string());
    app.show_provider_policy(provider, "new restriction".to_string());
    assert!(app.error.is_some(), "recovery resets the exact dismissal");
}

fn apply_provider_policy_seed(app: &mut App, generation: u64, policies: Vec<ProviderPolicyNotice>) {
    app.apply_async_result(AsyncResult::Seed {
        generation,
        playback: None,
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: None,
        preferences: None,
        provider_policies: Some(policies),
        recent: None,
        fetched_at: Instant::now(),
    });
}

#[test]
fn overlapping_seed_newer_empty_wins_in_both_completion_orders() {
    let provider = ProviderId::new("nebula").unwrap();
    let old_active = vec![ProviderPolicyNotice {
        provider: provider.clone(),
        reason: "old restriction".to_string(),
    }];
    for newer_completes_first in [false, true] {
        let mut app = test_app();
        app.apply_async_result(AsyncResult::SeedStarted { generation: 1 });
        app.apply_async_result(AsyncResult::SeedStarted { generation: 2 });
        if newer_completes_first {
            apply_provider_policy_seed(&mut app, 2, Vec::new());
            apply_provider_policy_seed(&mut app, 1, old_active.clone());
        } else {
            apply_provider_policy_seed(&mut app, 1, old_active.clone());
            apply_provider_policy_seed(&mut app, 2, Vec::new());
        }
        assert!(!app.active_provider_policies.contains_key(&provider));
    }
}

#[test]
fn overlapping_seed_newer_active_wins_in_both_completion_orders() {
    let provider = ProviderId::new("nebula").unwrap();
    let new_active = vec![ProviderPolicyNotice {
        provider: provider.clone(),
        reason: "new restriction".to_string(),
    }];
    for newer_completes_first in [false, true] {
        let mut app = test_app();
        app.apply_async_result(AsyncResult::SeedStarted { generation: 1 });
        app.apply_async_result(AsyncResult::SeedStarted { generation: 2 });
        if newer_completes_first {
            apply_provider_policy_seed(&mut app, 2, new_active.clone());
            apply_provider_policy_seed(&mut app, 1, Vec::new());
        } else {
            apply_provider_policy_seed(&mut app, 1, Vec::new());
            apply_provider_policy_seed(&mut app, 2, new_active.clone());
        }
        assert_eq!(
            app.active_provider_policies
                .get(&provider)
                .map(String::as_str),
            Some("new restriction")
        );
    }
}

#[test]
fn provider_policy_add_newer_than_seed_start_is_not_overwritten() {
    let mut app = test_app();
    let provider = ProviderId::new("nebula").unwrap();
    let fetched_at = Instant::now();

    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::ProviderPolicy {
        provider: provider.clone(),
        reason: "new restriction".to_string(),
    }));
    app.apply_async_result(AsyncResult::Seed {
        generation: 1,
        playback: None,
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: None,
        preferences: None,
        provider_policies: Some(Vec::new()),
        recent: None,
        fetched_at,
    });

    assert_eq!(
        app.active_provider_policies
            .get(&provider)
            .map(String::as_str),
        Some("new restriction")
    );
}

#[test]
fn provider_policy_clear_newer_than_seed_start_is_not_resurrected() {
    let mut app = test_app();
    let provider = ProviderId::new("nebula").unwrap();
    app.apply_async_result(AsyncResult::DaemonEvent(DaemonEvent::ProviderPolicy {
        provider: provider.clone(),
        reason: "resolved restriction".to_string(),
    }));
    let fetched_at = Instant::now();

    app.apply_async_result(AsyncResult::DaemonEvent(
        DaemonEvent::ProviderPolicyCleared {
            provider: provider.clone(),
            reason: "resolved restriction".to_string(),
        },
    ));
    app.apply_async_result(AsyncResult::Seed {
        generation: 1,
        playback: None,
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: None,
        preferences: None,
        provider_policies: Some(vec![ProviderPolicyNotice {
            provider: provider.clone(),
            reason: "resolved restriction".to_string(),
        }]),
        recent: None,
        fetched_at,
    });

    assert!(!app.active_provider_policies.contains_key(&provider));
}

// -----------------------------------------------------------------
// Phase 6 — merge_playback / apply_refresh / optimistic-apply tests
// -----------------------------------------------------------------
//
// These tests guard the contracts called out in the plan doc:
// - Stale local progress is preserved across no-op refreshes
// - Drift > 1500ms re-anchors
// - PlayerEvent / CommandResult sources always re-anchor
// - Cover art clears the instant the active art URL changes
// - Lyrics fetched for a different URI are dropped
// - Optimistic pause/play applies locally before daemon ack

fn track_with_image(uri: &str, image_url: Option<&str>) -> MediaItem {
    MediaItem {
        id: Some(
            ResourceUri::parse(uri)
                .map(|resource| resource.bare_id().to_string())
                .unwrap_or_else(|_| uri.to_string()),
        ),
        uri: uri.to_string(),
        name: "Test".to_string(),
        subtitle: "Artist".to_string(),
        context: "Album".to_string(),
        duration_ms: 300_000,
        image_url: image_url.map(|s| s.to_string()),
        kind: MediaKind::Track,
        source: None,
        freshness: None,
        explicit: None,
        is_playable: None,
        ..Default::default()
    }
}

fn playback_with(item: MediaItem, progress_ms: u64) -> spotuify_core::Playback {
    spotuify_core::Playback {
        item: Some(item),
        is_playing: true,
        progress_ms,
        ..Default::default()
    }
}

#[test]
fn merge_playback_preserves_local_progress_on_minor_drift() {
    let mut app = test_app();
    // Bootstrap with track at 10s.
    let original = playback_with(track_with_image("spotify:track:a", None), 10_000);
    app.merge_playback(original.clone());
    // Local clock ticked forward to 10.5s.
    app.playback.progress_ms = 10_500;
    // Incoming refresh reports 10.2s — small drift, should preserve.
    let mut incoming = original;
    incoming.progress_ms = 10_200;
    app.merge_playback(incoming);
    assert_eq!(
        app.playback.progress_ms, 10_500,
        "minor Web API drift must not clobber local extrapolation"
    );
}

#[test]
fn merge_playback_reanchors_on_large_drift() {
    let mut app = test_app();
    let original = playback_with(track_with_image("spotify:track:a", None), 10_000);
    app.merge_playback(original.clone());
    app.playback.progress_ms = 10_500;
    // Big drift: remote seek to 60s on same track.
    let mut incoming = original;
    incoming.progress_ms = 60_000;
    app.merge_playback(incoming);
    assert_eq!(
        app.playback.progress_ms, 60_000,
        "drift > 1500ms must re-anchor (catches remote seeks)"
    );
}

#[test]
fn merge_playback_keeps_optimistic_track_during_activation_gap() {
    let mut app = test_app();
    app.playback = playback_with(track_with_image("spotify:track:new", None), 1_000);
    app.awaiting_track_change_until = Some(Instant::now() + Duration::from_secs(1));

    app.merge_playback(spotuify_core::Playback::default());

    assert_eq!(
        app.playback.item.as_ref().map(|item| item.uri.as_str()),
        Some("spotify:track:new")
    );
    assert_eq!(app.playback.progress_ms, 1_000);
    assert!(
        !app.playback.is_playing,
        "empty activation-gap poll may stop ticking, but must not clear the selected track"
    );
}

#[test]
fn merge_playback_reanchors_on_player_event_source() {
    let mut app = test_app();
    let original = playback_with(track_with_image("spotify:track:a", None), 10_000);
    app.merge_playback(original.clone());
    app.playback.progress_ms = 10_500;
    // Tiny "drift" but marked PlayerEvent — authoritative.
    let mut incoming = original;
    incoming.progress_ms = 10_200;
    incoming.source = Some(spotuify_core::PlaybackStateSource::PlayerEvent);
    app.merge_playback(incoming);
    assert_eq!(
        app.playback.progress_ms, 10_200,
        "PlayerEvent-sourced snapshot must always re-anchor regardless of drift size"
    );
}

#[test]
fn apply_async_event_clears_cover_when_art_url_changes() {
    let mut app = test_app();
    app.current_art_url = Some("https://example.com/old.jpg".to_string());
    // Apply a PlaybackChanged event embedding a new image URL.
    // Push-only flow: the event arm itself derives the URL change
    // and clears cover (no refresh round-trip involved).
    let new_item = track_with_image("spotify:track:b", Some("https://example.com/new.jpg"));
    let event = DaemonEvent::PlaybackChanged {
        action: "track-change".to_string(),
        playback: Some(playback_with(new_item, 0)),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(event, &tx);
    assert_eq!(
        app.current_art_url.as_deref(),
        Some("https://example.com/new.jpg"),
        "current_art_url must track the active playback's image URL"
    );
    assert!(
        app.cover.is_none(),
        "cover must be cleared when art URL changes"
    );
}

#[test]
fn selected_artwork_tracks_playlist_selection_url() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.screen = Screen::Playlists;
    app.playlists = vec![
        Playlist {
            id: "plain".to_string(),
            name: "Plain".to_string(),
            owner: "Me".to_string(),
            tracks_total: 3,
            image_url: None,
            version_token: None,
        },
        Playlist {
            id: "art".to_string(),
            name: "Art".to_string(),
            owner: "Me".to_string(),
            tracks_total: 9,
            image_url: Some("https://example.com/art.jpg".to_string()),
            version_token: None,
        },
    ];

    app.playlist_selected = 2;
    app.sync_selected_artwork(&tx);
    assert_eq!(
        app.selected_art_url.as_deref(),
        Some("https://example.com/art.jpg")
    );

    app.playlist_selected = 1;
    app.selected_art_cover = Some(
        app.picker
            .new_resize_protocol(image::DynamicImage::new_rgb8(1, 1)),
    );
    app.sync_selected_artwork(&tx);
    assert!(app.selected_art_url.is_none());
    assert!(
        app.selected_art_cover.is_none(),
        "cover protocol must clear when selected item has no image"
    );
}

#[test]
fn selected_artwork_drops_stale_fetch_results() {
    let mut app = test_app();
    app.selected_art_url = Some("https://example.com/current.jpg".to_string());
    let image = image::DynamicImage::new_rgb8(1, 1);

    app.apply_async_result(AsyncResult::SelectedArtFetched {
        url: "https://example.com/old.jpg".to_string(),
        image: image.clone(),
    });
    assert!(
        app.selected_art_cover.is_none(),
        "stale selected-art fetch must not install"
    );

    app.apply_async_result(AsyncResult::SelectedArtFetched {
        url: "https://example.com/current.jpg".to_string(),
        image,
    });
    assert!(
        app.selected_art_cover.is_some(),
        "matching selected-art fetch should install"
    );
}

#[test]
fn selected_artwork_subject_includes_albums_playlists_and_podcasts() {
    let mut app = test_app();
    app.screen = Screen::Library;
    app.library_items = vec![
        item_kind("spotify:track:t", "Track", MediaKind::Track),
        {
            let mut album = item_kind("spotify:album:a", "Album", MediaKind::Album);
            album.image_url = Some("https://example.com/album.jpg".to_string());
            album
        },
        {
            let mut show = item_kind("spotify:show:s", "Show", MediaKind::Show);
            show.image_url = Some("https://example.com/show.jpg".to_string());
            show
        },
        {
            let mut episode = item_kind("spotify:episode:e", "Episode", MediaKind::Episode);
            episode.image_url = Some("https://example.com/episode.jpg".to_string());
            episode
        },
    ];

    app.selected = 0;
    assert!(app.selected_artwork_subject().is_none());

    app.selected = 1;
    let subject = app
        .selected_artwork_subject()
        .expect("album selection should expose artwork subject");
    assert_eq!(subject.title, "Album");
    assert_eq!(
        subject.image_url.as_deref(),
        Some("https://example.com/album.jpg")
    );

    app.screen = Screen::Podcasts;
    app.selected = 0;
    let subject = app
        .selected_artwork_subject()
        .expect("show selection should expose artwork subject");
    assert_eq!(subject.title, "Show");
    assert_eq!(
        subject.image_url.as_deref(),
        Some("https://example.com/show.jpg")
    );

    app.selected_podcast_show_uri = Some("spotify:show:s".to_string());
    app.selected_podcast_show_name = Some("Show".to_string());
    app.podcast_episodes = vec![app.library_items[3].clone()];
    app.selected = 0;
    let subject = app
        .selected_artwork_subject()
        .expect("episode selection should expose artwork subject");
    assert_eq!(subject.title, "Episode");
    assert_eq!(
        subject.image_url.as_deref(),
        Some("https://example.com/episode.jpg")
    );
}

#[test]
fn apply_refresh_drops_lyrics_for_stale_uri() {
    let mut app = test_app();
    // Active playback is track:a.
    app.merge_playback(playback_with(track_with_image("spotify:track:a", None), 0));
    // A lyrics fetch for track:b (the user already moved on) arrives.
    let stale_lyrics = SyncedLyrics {
        track_uri: "spotify:track:b".to_string(),
        provider: spotuify_core::LyricsProvider::Native,
        lines: vec![spotuify_core::LyricLine {
            start_ms: 0,
            text: "stale".to_string(),
            is_rtl: false,
        }],
        fetched_at_ms: 0,
        synced: true,
        language: None,
        source_url: None,
    };
    let mut snapshot = empty_refresh_snapshot();
    snapshot.lyrics = Some(LyricsSnapshot {
        lyrics: Some(stale_lyrics),
        track_uri: "spotify:track:b".to_string(),
        offset_ms: 0,
    });
    app.apply_refresh(snapshot);
    assert!(
        app.lyrics.is_none(),
        "Phase 6: lyrics fetched for a non-active URI must be dropped"
    );
    assert!(
        app.lyrics_track_uri.is_none(),
        "Phase 6: stale lyrics URI must not be recorded"
    );
}

/// Three rapid `PlaybackChanged` events advance `current_art_url`
/// past each prior URL. The two earlier `CoverFetched` results
/// arrive after the fact (the "stale cover ladder" the user
/// reported) and must self-discard on URL mismatch. Only the most
/// recent URL's cover should ever install.
#[test]
fn rapid_track_changes_drop_stale_cover_results() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    // Track A → B → C in quick succession.
    for (index, url) in [
        "https://e.com/a.jpg",
        "https://e.com/b.jpg",
        "https://e.com/c.jpg",
    ]
    .into_iter()
    .enumerate()
    {
        let uri = ResourceUri::spotify(MediaKind::Track, format!("cover-{index}"))
            .unwrap()
            .as_uri();
        let item = track_with_image(&uri, Some(url));
        app.apply_daemon_event(
            DaemonEvent::PlaybackChanged {
                action: "track-change".to_string(),
                playback: Some(playback_with(item, 0)),
            },
            &tx,
        );
    }
    assert_eq!(
        app.current_art_url.as_deref(),
        Some("https://e.com/c.jpg"),
        "current_art_url tracks the most recent event"
    );
    // Two stale cover fetches resolve out of order. Both must drop.
    let blank = image::DynamicImage::new_rgb8(1, 1);
    app.apply_async_result(AsyncResult::CoverFetched {
        url: "https://e.com/a.jpg".to_string(),
        image: blank.clone(),
    });
    app.apply_async_result(AsyncResult::CoverFetched {
        url: "https://e.com/b.jpg".to_string(),
        image: blank.clone(),
    });
    assert!(
        app.cover.is_none(),
        "stale cover results must not install (URL drop-on-stale)"
    );
    // The matching result lands → cover installs.
    app.apply_async_result(AsyncResult::CoverFetched {
        url: "https://e.com/c.jpg".to_string(),
        image: blank,
    });
    assert!(app.cover.is_some(), "matching cover result must install");
}

#[test]
fn palette_updates_only_for_matching_active_cover_url() {
    let mut app = test_app();
    app.current_art_url = Some("https://e.com/current.jpg".to_string());
    let stale = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        2,
        2,
        image::Rgb([240, 20, 20]),
    ));
    app.apply_async_result(AsyncResult::CoverFetched {
        url: "https://e.com/old.jpg".to_string(),
        image: stale,
    });
    assert_eq!(app.palette, UiPalette::default());

    let current = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        2,
        2,
        image::Rgb([20, 80, 240]),
    ));
    app.apply_async_result(AsyncResult::CoverFetched {
        url: "https://e.com/current.jpg".to_string(),
        image: current,
    });
    if terminal_color_enabled() {
        assert_ne!(app.palette, UiPalette::default());
    } else {
        assert_eq!(app.palette, UiPalette::default());
    }
}

#[test]
fn art_url_change_resets_palette_until_new_cover_decodes() {
    let mut app = test_app();
    app.palette = UiPalette {
        dominant: Some((240, 20, 20)),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    app.handle_art_url_change(Some("https://e.com/new.jpg".to_string()), &tx);
    assert_eq!(app.palette, UiPalette::default());
}

#[test]
fn command_result_playback_updates_active_cover_url() {
    let mut app = test_app();
    let result = CommandResult {
        playback: Some(playback_with(
            track_with_image("spotify:track:command", Some("https://e.com/command.jpg")),
            0,
        )),
        ..CommandResult::default()
    };

    app.apply_async_result(AsyncResult::Command(Box::new(Ok(result))));

    assert_eq!(
        app.current_art_url.as_deref(),
        Some("https://e.com/command.jpg"),
        "command result playback must use the same cover path as daemon events"
    );
    assert!(
        app.playback_updated_at.is_some(),
        "command result playback must stamp event freshness"
    );
}

/// `apply_refresh` is no longer authoritative for playback. Even
/// if some legacy caller constructs a refresh, it must not clobber
/// event-driven `self.playback`.
#[test]
fn refresh_does_not_overwrite_event_driven_playback() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    let event_item = track_with_image("spotify:track:event", None);
    app.apply_daemon_event(
        DaemonEvent::PlaybackChanged {
            action: "play".to_string(),
            playback: Some(playback_with(event_item, 5_000)),
        },
        &tx,
    );
    let before = app.playback.item.as_ref().map(|i| i.uri.clone());

    // A refresh lands later (poll-only ancillary state).
    app.apply_refresh(empty_refresh_snapshot());

    let after = app.playback.item.as_ref().map(|i| i.uri.clone());
    assert_eq!(
        before, after,
        "refresh must not touch self.playback under the push-only contract"
    );
}

/// Seed is the bootstrap/recovery path. If an event has already
/// updated state since the seed was issued, the seed must skip
/// that field (tie-breaker by `fetched_at`).
#[test]
fn seed_skipped_when_newer_event_already_arrived() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    // Event arrives first.
    let fresh_item = track_with_image("spotify:track:fresh", None);
    app.apply_daemon_event(
        DaemonEvent::PlaybackChanged {
            action: "play".to_string(),
            playback: Some(playback_with(fresh_item, 0)),
        },
        &tx,
    );

    // Seed result with an earlier `fetched_at` than the event.
    let stale_fetched_at = Instant::now() - Duration::from_millis(50);
    // The event's playback_updated_at was set to Instant::now() at
    // dispatch; sleep a tick to guarantee stale_fetched_at < it.
    std::thread::sleep(Duration::from_millis(2));
    let stale_item = track_with_image("spotify:track:stale", None);
    app.apply_async_result(AsyncResult::Seed {
        generation: 1,
        playback: Some(playback_with(stale_item, 0)),
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: None,
        preferences: None,
        provider_policies: None,
        recent: None,
        fetched_at: stale_fetched_at,
    });
    assert_eq!(
        app.playback.item.as_ref().map(|i| i.uri.as_str()),
        Some("spotify:track:fresh"),
        "seed older than event must be dropped"
    );
}

/// Seed applies when no prior event has touched the field — the
/// startup / first-connect path.
#[test]
fn seed_applies_when_no_prior_event() {
    let mut app = test_app();
    let item = track_with_image("spotify:track:seeded", None);
    app.apply_async_result(AsyncResult::Seed {
        generation: 1,
        playback: Some(playback_with(item, 0)),
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: None,
        preferences: None,
        provider_policies: None,
        recent: None,
        fetched_at: Instant::now(),
    });
    assert_eq!(
        app.playback.item.as_ref().map(|i| i.uri.as_str()),
        Some("spotify:track:seeded"),
        "seed must apply when no event has written playback yet"
    );
    assert!(
        app.playback_updated_at.is_some(),
        "seed apply must stamp the updated_at timestamp"
    );
}

#[test]
fn successful_legacy_seed_clears_stale_catalog_but_failed_seed_preserves_it() {
    let mut app = test_app();
    let catalog = provider_catalog(ProviderCaps::default());
    app.provider_catalog = Some(catalog.clone());

    app.apply_async_result(AsyncResult::Seed {
        generation: 1,
        playback: None,
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: Some(None),
        preferences: None,
        provider_policies: None,
        recent: None,
        fetched_at: Instant::now(),
    });
    assert!(app.provider_catalog.is_none());

    app.provider_catalog = Some(catalog.clone());
    app.apply_async_result(AsyncResult::Seed {
        generation: 2,
        playback: None,
        queue: None,
        devices: None,
        viz: None,
        provider_catalog: None,
        preferences: None,
        provider_policies: None,
        recent: None,
        fetched_at: Instant::now(),
    });
    assert_eq!(app.provider_catalog, Some(catalog));
}

/// A tag this build predates is not our problem: drop it, touch nothing.
#[test]
fn an_event_kind_from_a_newer_daemon_is_ignored() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.refresh_requested = false;

    app.apply_daemon_event(
        DaemonEvent::Unknown {
            event: "from-the-future".to_string(),
            reason: UnknownReason::UnknownTag,
            raw: serde_json::json!({"event": "from-the-future"}),
        },
        &tx,
    );

    assert!(
        !app.refresh_requested,
        "a kind we were never meant to understand must not trigger a refresh"
    );
    assert!(app.undecodable_event_warned_at.is_empty());
}

/// A kind we DO handle, arriving unreadable, means we just lost an update —
/// possibly the `event-stream-lagged` whose entire job is to trigger a
/// reseed. Refresh, and warn once per kind rather than per frame.
#[test]
fn an_undecodable_known_event_refreshes_and_warns_once_per_kind() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.refresh_requested = false;

    let broken = |kind: &str| DaemonEvent::Unknown {
        event: kind.to_string(),
        reason: UnknownReason::UndecodableKnownTag,
        raw: serde_json::json!({ "event": kind }),
    };

    app.apply_daemon_event(broken("event-stream-lagged"), &tx);
    assert!(
        app.refresh_requested,
        "losing a known event must re-seed the view we can no longer trust"
    );
    let first_warn = app.undecodable_event_warned_at["event-stream-lagged"];

    // A broken 30 Hz kind repeating must cost exactly one more of nothing:
    // not a second warn, and not 29 more re-seeds.
    let mut extra_refreshes = 0;
    for _ in 0..30 {
        app.refresh_requested = false;
        app.apply_daemon_event(broken("event-stream-lagged"), &tx);
        if app.refresh_requested {
            extra_refreshes += 1;
        }
    }
    assert_eq!(
        extra_refreshes, 0,
        "the re-seed shares the warn's window; 30 frames must not mean 30 re-seeds"
    );
    assert_eq!(
        app.undecodable_event_warned_at["event-stream-lagged"], first_warn,
        "the warn is rate-limited per kind, so the timestamp must not move"
    );

    // A different kind is a different problem: its own warn, its own re-seed.
    app.refresh_requested = false;
    app.apply_daemon_event(broken("playback-changed"), &tx);
    assert!(app.refresh_requested, "a new broken kind still re-seeds");
    assert!(app
        .undecodable_event_warned_at
        .contains_key("playback-changed"));
}

/// `EventStreamLagged` is the daemon's signal that we missed some
/// events. The TUI must treat its push state as stale; the
/// observable behavior is the toast / warn log + downstream
/// `spawn_seed` (which we can't unit-test without a runtime, but
/// can assert isn't a panic).
#[test]
fn event_stream_lagged_is_handled_without_panic() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(DaemonEvent::EventStreamLagged { skipped: 42 }, &tx);
    // No state assertions: spawn_seed runs in production but is
    // gated on a tokio runtime, which the unit-test harness lacks.
    // The contract under test is "handler accepts the variant
    // exhaustively without panic", which compiles + runs.
}

/// AuthError with the InvalidGrant kind must auto-open the
/// LoginModal so the user doesn't have to remember `spotuify
/// login`. Banner stays as a backstop.
#[test]
fn auth_error_invalid_grant_opens_login_modal() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(
        DaemonEvent::AuthError {
            kind: spotuify_protocol::AuthErrorKind::InvalidGrant,
            provider: None,
        },
        &tx,
    );
    let modal = app
        .login_modal
        .as_ref()
        .expect("modal must open on InvalidGrant");
    assert!(matches!(modal.phase, LoginPhase::AwaitingConfirm));
    // Banner kept as a backstop (in case user dismisses the modal).
    assert!(matches!(app.banner, Some(BannerState::Auth { .. })));
}

/// Softer auth issues (token works but is missing newer scopes)
/// keep the banner-only treatment — the user can navigate
/// read-only without an upfront modal.
#[test]
fn auth_error_scope_reauth_does_not_open_login_modal() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(
        DaemonEvent::AuthError {
            kind: spotuify_protocol::AuthErrorKind::ScopeReauthRequired,
            provider: None,
        },
        &tx,
    );
    assert!(
        app.login_modal.is_none(),
        "ScopeReauthRequired stays banner-only"
    );
    assert!(matches!(app.banner, Some(BannerState::Auth { .. })));
}

#[test]
fn playlist_tracks_not_logged_in_error_opens_login_modal() {
    let mut app = test_app();
    app.apply_async_result(AsyncResult::PlaylistTracks {
        playlist_id: "playlist".to_string(),
        playlist_name: "Playlist".to_string(),
        expected_total: 1,
        result: Err("not logged in; run `spotuify login`".to_string()),
    });

    assert!(
        app.login_modal.is_some(),
        "not-logged-in playlist loads should prompt reauth"
    );
    assert!(app.error.is_none());
}

#[test]
fn forbidden_playlist_tracks_hide_only_that_playlist_after_failure() {
    let mut app = test_app();
    app.playlists = vec![
        Playlist {
            id: "p1".to_string(),
            name: "Hidden Playlist".to_string(),
            owner: "owner".to_string(),
            tracks_total: 12,
            image_url: None,
            version_token: None,
        },
        Playlist {
            id: "followed".to_string(),
            name: "Followed Playlist".to_string(),
            owner: "third-party".to_string(),
            tracks_total: 5,
            image_url: None,
            version_token: None,
        },
    ];

    app.apply_async_result(AsyncResult::PlaylistTracks {
        playlist_id: "p1".to_string(),
        playlist_name: "Hidden Playlist".to_string(),
        expected_total: 12,
        result: Err("Spotify API 403 on GET /playlists/p1/items: Forbidden".to_string()),
    });

    let visible = app.filtered_playlists();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, "followed");
    assert!(app.error.is_none());
    assert_eq!(
        app.toast.as_deref(),
        Some("Tracks for Hidden Playlist are restricted by the provider for third-party apps")
    );
}

/// Cold-start grace: when an AuthError fires inside the 5s
/// window, the modal is deferred and the auth_revoked_observed
/// flag is set. The deferred OpenLoginModalIfStillNeeded handler
/// then opens the modal (the flag is still set).
#[tokio::test]
async fn auth_error_in_cold_start_defers_then_opens_modal() {
    let mut app = test_app();
    app.started_at = Instant::now();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(
        DaemonEvent::AuthError {
            kind: spotuify_protocol::AuthErrorKind::InvalidGrant,
            provider: None,
        },
        &tx,
    );
    assert!(
        app.login_modal.is_none(),
        "modal must not open immediately during cold-start grace window"
    );
    assert!(app.auth_revoked_observed);
    assert!(app.pending_auth_modal_until.is_some());
    // Simulate the deferred timer firing.
    app.apply_async_result(AsyncResult::OpenLoginModalIfStillNeeded);
    assert!(
        app.login_modal.is_some(),
        "deferred handler opens modal when auth_revoked still observed"
    );
}

#[tokio::test]
async fn holding_an_eq_key_accumulates_instead_of_resending_the_same_edit() {
    // `app.eq` only advances when the daemon answers, and that answer is
    // behind a SQLite write. Without tracking what we sent, the second
    // and third `k` inside that window all recompute +1 dB from the same
    // stale curve and the band moves once instead of three times.
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();
    assert!(app.eq.is_flat());

    app.step_eq_band(&tx, 0, 1.0);
    app.step_eq_band(&tx, 0, 1.0);
    app.step_eq_band(&tx, 0, 1.0);
    let pending = app.eq_pending.clone().expect("an edit is in flight");
    assert_eq!(pending.bands_db()[0], 3.0, "three presses must be +3 dB");
    // Untouched bands stay put, and the curve is no longer a preset.
    assert_eq!(pending.bands_db()[1], 0.0);
    assert_eq!(pending.preset(), None);
    // Nothing user-visible moved: the daemon still owns what renders.
    assert!(app.eq.is_flat());

    // Stepping is clamped, not rejected — the rail is the intent here.
    for _ in 0..20 {
        app.step_eq_band(&tx, 0, 1.0);
    }
    assert_eq!(app.eq_pending.clone().unwrap().bands_db()[0], 12.0);

    // The daemon's answer retires the pending edit; later keys build on
    // whatever it actually stored.
    app.apply_async_result(AsyncResult::EqLoaded {
        settings: EqSettings::from_preset("Rock").expect("Rock"),
        applied: true,
        limiting: EqLimiting::from_reduction_db(2.4),
    });
    assert_eq!(app.eq_limiting.as_db(), -2.4);
    assert!(app.eq_pending.is_none());
    app.step_eq_band(&tx, 0, -1.0);
    assert_eq!(app.eq_pending.clone().unwrap().bands_db()[0], 4.0);
}

#[tokio::test]
async fn eq_preset_cycling_also_walks_forward_while_a_set_is_in_flight() {
    let mut app = test_app();
    let (tx, _rx) = mpsc::unbounded_channel();

    let first = app.eq_edit_base().next_preset();
    app.send_eq(&tx, first);
    assert_eq!(app.eq_pending.as_ref().unwrap().preset(), Some("Rock"));

    let second = app.eq_edit_base().next_preset();
    app.send_eq(&tx, second);
    assert_eq!(
        app.eq_pending.as_ref().unwrap().preset(),
        Some("Pop"),
        "a second press must advance, not resend Rock"
    );
}

#[tokio::test]
async fn not_logged_in_auth_error_auto_opens_login_modal() {
    let mut app = test_app();
    app.started_at = Instant::now() - Duration::from_secs(10);
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(
        DaemonEvent::AuthError {
            kind: spotuify_protocol::AuthErrorKind::NotLoggedIn,
            provider: None,
        },
        &tx,
    );

    assert!(app.login_modal.is_some());
    assert!(matches!(app.banner, Some(BannerState::Auth { .. })));
}

/// Cold-start grace + success self-heal: a successful
/// PlaybackChanged between the AuthError and the deferred
/// timer fires clears the `auth_revoked_observed` flag, so the
/// deferred handler skips opening the modal.
#[tokio::test]
async fn auth_success_during_grace_cancels_deferred_modal() {
    let mut app = test_app();
    app.started_at = Instant::now();
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(
        DaemonEvent::AuthError {
            kind: spotuify_protocol::AuthErrorKind::InvalidGrant,
            provider: None,
        },
        &tx,
    );
    assert!(app.auth_revoked_observed);
    app.apply_daemon_event(
        DaemonEvent::PlaybackChanged {
            action: "synced".to_string(),
            playback: Some(spotuify_core::Playback::default()),
        },
        &tx,
    );
    assert!(
        !app.auth_revoked_observed,
        "playback success clears the flag"
    );
    // Now the deferred wake-up fires; modal stays closed.
    app.apply_async_result(AsyncResult::OpenLoginModalIfStillNeeded);
    assert!(
        app.login_modal.is_none(),
        "auth self-heal during grace must cancel the deferred modal"
    );
}

/// AuthError outside the cold-start window opens the modal
/// immediately. (Tested without a tokio runtime — the
/// `can_defer` guard falls through to the immediate path.)
#[test]
fn auth_error_after_cold_start_opens_modal_immediately() {
    let mut app = test_app();
    // Pretend the TUI has been running for 10s — past the 5s
    // cold-start window.
    app.started_at = Instant::now() - Duration::from_secs(10);
    let (tx, _rx) = mpsc::unbounded_channel();
    app.apply_daemon_event(
        DaemonEvent::AuthError {
            kind: spotuify_protocol::AuthErrorKind::InvalidGrant,
            provider: None,
        },
        &tx,
    );
    assert!(
        app.login_modal.is_some(),
        "post-grace AuthError opens modal immediately"
    );
}

/// Session snapshots update the modal so the renderer can paint the
/// daemon-owned URL/status inside the frame.
#[test]
fn login_session_updates_modal_snapshot() {
    let mut app = test_app();
    let attempt_id = LoginAttemptId(42);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::InProgress,
        session: None,
        attempt_id: Some(attempt_id),
        cancel: None,
    });
    app.apply_async_result(AsyncResult::LoginSession {
        attempt_id,
        session: auth_session(AuthSessionState::Waiting {
            authorization_url: "https://example/auth".to_string(),
            redirect_uri: "http://127.0.0.1:8888/callback".to_string(),
            browser_error: Some("no DISPLAY".to_string()),
        }),
    });
    let modal = app.login_modal.as_ref().expect("modal");
    assert!(matches!(
        modal.session.as_ref().map(|session| &session.state),
        Some(AuthSessionState::Waiting { .. })
    ));
}

/// Successful re-login: modal closes, banner clears, toast confirms.
#[test]
fn login_completed_ok_closes_modal_and_clears_banner() {
    let mut app = test_app();
    let attempt_id = LoginAttemptId(43);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::InProgress,
        session: None,
        attempt_id: Some(attempt_id),
        cancel: None,
    });
    app.banner = Some(BannerState::Auth {
        kind: spotuify_protocol::AuthErrorKind::InvalidGrant,
    });
    app.apply_async_result(AsyncResult::LoginCompleted {
        attempt_id,
        result: Ok(()),
    });
    assert!(app.login_modal.is_none());
    assert!(app.banner.is_none());
    assert_eq!(app.toast.as_deref(), Some("Logged in to provider"));
}

/// Failed re-login: modal transitions to `Failed(msg)` so the user
/// can see the error and retry without losing the prompt.
#[test]
fn login_completed_err_transitions_modal_to_failed() {
    let mut app = test_app();
    let attempt_id = LoginAttemptId(44);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::InProgress,
        session: None,
        attempt_id: Some(attempt_id),
        cancel: None,
    });
    app.apply_async_result(AsyncResult::LoginCompleted {
        attempt_id,
        result: Err("user closed the browser".to_string()),
    });
    let modal = app
        .login_modal
        .as_ref()
        .expect("modal must persist on failure");
    assert!(
        matches!(&modal.phase, LoginPhase::Failed(msg) if msg.contains("closed the browser")),
        "expected Failed phase, got {:?}",
        modal.phase
    );
}

/// Results from a dismissed attempt are stale and must not affect a
/// later modal or surface a misleading toast.
#[test]
fn login_completed_err_with_no_modal_is_ignored() {
    let mut app = test_app();
    app.login_modal = None;
    app.apply_async_result(AsyncResult::LoginCompleted {
        attempt_id: LoginAttemptId(45),
        result: Err("network down".to_string()),
    });
    assert!(app.toast.is_none());
}

#[test]
fn stale_login_completion_cannot_close_newer_attempt() {
    let mut app = test_app();
    let current = LoginAttemptId(47);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::InProgress,
        session: None,
        attempt_id: Some(current),
        cancel: None,
    });

    app.apply_async_result(AsyncResult::LoginCompleted {
        attempt_id: LoginAttemptId(46),
        result: Ok(()),
    });

    assert_eq!(
        app.login_modal.as_ref().and_then(|modal| modal.attempt_id),
        Some(current)
    );
}

#[test]
fn stale_login_session_cannot_replace_newer_attempt_snapshot() {
    let mut app = test_app();
    let current = LoginAttemptId(50);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::InProgress,
        session: None,
        attempt_id: Some(current),
        cancel: None,
    });

    app.apply_async_result(AsyncResult::LoginSession {
        attempt_id: LoginAttemptId(49),
        session: auth_session(AuthSessionState::Waiting {
            authorization_url: "https://stale.example/auth".to_string(),
            redirect_uri: "http://127.0.0.1:8888/callback".to_string(),
            browser_error: None,
        }),
    });

    assert!(
        app.login_modal
            .as_ref()
            .is_some_and(|modal| modal.attempt_id == Some(current) && modal.session.is_none()),
        "stale session snapshot must not mutate the current attempt"
    );
}

#[test]
fn dismissing_in_progress_login_signals_daemon_session_cancel() {
    let mut app = test_app();
    let (cancel, mut cancelled) = watch::channel(false);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::InProgress,
        session: Some(auth_session(AuthSessionState::Starting)),
        attempt_id: Some(LoginAttemptId(48)),
        cancel: Some(cancel),
    });
    let (async_tx, _async_rx) = mpsc::unbounded_channel();

    handle_login_modal_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &async_tx,
    );

    assert!(*cancelled.borrow_and_update());
    assert!(matches!(
        app.login_modal.as_ref().map(|modal| &modal.phase),
        Some(LoginPhase::Cancelling)
    ));
}

#[test]
fn cancel_request_that_loses_to_commit_reports_login_success() {
    let mut app = test_app();
    let attempt_id = LoginAttemptId(51);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::Cancelling,
        session: None,
        attempt_id: Some(attempt_id),
        cancel: None,
    });

    app.apply_async_result(AsyncResult::LoginCompleted {
        attempt_id,
        result: Ok(()),
    });

    assert!(app.login_modal.is_none());
    assert_eq!(app.toast.as_deref(), Some("Logged in to provider"));
}

#[test]
fn confirmed_cancel_closes_cancelling_modal() {
    let mut app = test_app();
    let attempt_id = LoginAttemptId(52);
    app.login_modal = Some(LoginModal {
        phase: LoginPhase::Cancelling,
        session: None,
        attempt_id: Some(attempt_id),
        cancel: None,
    });

    app.apply_async_result(AsyncResult::LoginCompleted {
        attempt_id,
        result: Err("authentication cancelled".to_string()),
    });

    assert!(app.login_modal.is_none());
    assert_eq!(app.toast.as_deref(), Some("Re-authentication cancelled"));
}

#[tokio::test]
async fn tui_does_not_mutate_playback_before_daemon_event() {
    let mut app = test_app();
    app.merge_playback(playback_with(
        track_with_image("spotify:track:a", None),
        5_000,
    ));
    assert!(app.playback.is_playing, "fixture should start playing");
    let before = app.playback.clone();
    let (tx, _rx) = mpsc::unbounded_channel();
    command_then_refresh_transport(&mut app, &tx, CommandKind::Pause);
    assert_eq!(app.playback.is_playing, before.is_playing);
    assert_eq!(app.playback.progress_ms, before.progress_ms);
}

#[test]
fn daemon_playback_event_updates_volume() {
    let mut app = test_app();
    app.merge_playback(playback_with(track_with_image("spotify:track:a", None), 0));
    app.playback.device = Some(Device {
        id: Some("dev-1".to_string()),
        name: "Speakers".to_string(),
        kind: "computer".to_string(),
        is_active: true,
        is_restricted: false,
        volume_percent: Some(50),
        supports_volume: true,
    });
    app.devices = vec![Device {
        id: Some("dev-1".to_string()),
        name: "Speakers".to_string(),
        kind: "computer".to_string(),
        is_active: true,
        is_restricted: false,
        volume_percent: Some(50),
        supports_volume: true,
    }];
    let mut incoming = app.playback.clone();
    incoming
        .device
        .as_mut()
        .expect("incoming playback should have a device")
        .volume_percent = Some(80);
    app.merge_playback(incoming);
    assert_eq!(
        app.playback.device.as_ref().and_then(|d| d.volume_percent),
        Some(80),
        "daemon PlaybackChanged should update playback.device"
    );
}

#[test]
fn parse_offset_ms_handles_units_and_rejects_garbage() {
    assert_eq!(parse_offset_ms("+2h"), Some(7_200_000));
    assert_eq!(parse_offset_ms("3d"), Some(259_200_000));
    assert_eq!(parse_offset_ms("1w"), Some(604_800_000));
    assert_eq!(parse_offset_ms("+90m"), Some(5_400_000));
    assert_eq!(parse_offset_ms("nonsense"), None);
    assert_eq!(parse_offset_ms("+5y"), None);
    assert_eq!(parse_offset_ms("+"), None);
}

#[test]
fn cycle_recurrence_wraps_through_all_modes() {
    assert_eq!(cycle_recurrence(Recurrence::None), Recurrence::Daily);
    assert_eq!(cycle_recurrence(Recurrence::Daily), Recurrence::Weekly);
    assert_eq!(cycle_recurrence(Recurrence::Weekly), Recurrence::Monthly);
    assert_eq!(cycle_recurrence(Recurrence::Monthly), Recurrence::None);
}

#[test]
fn resolve_custom_preset_applies_offset_and_rejects_bad_input() {
    let custom = REMINDER_PRESETS.len() - 1;
    let now = chrono::Local::now().timestamp_millis();
    let at = resolve_reminder_preset(custom, "+1h").expect("custom offset resolves");
    assert!((at - now - 3_600_000).abs() < 5_000, "≈ now + 1h");
    assert!(resolve_reminder_preset(custom, "garbage").is_none());
    // A non-custom preset always yields a concrete future time.
    assert!(resolve_reminder_preset(2, "").is_some());
}
