use super::*;
use crate::tui_actions::TuiAction;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use spotuify_core::{
    Device, Playback, ProviderCaps, ProviderCatalog, ProviderDescriptor, ProviderId, Queue,
    TransportCaps, UriScheme,
};
use std::collections::HashSet;

#[test]
fn tab_strip_shows_all_tabs_full_labels_when_wide() {
    let (_, ranges) = tab_strip_layout(0, 200);
    assert_eq!(ranges.len(), Screen::ALL.len());
    let strip_end = ranges.last().expect("ranges").1.end;
    assert!(strip_end <= 200);
}

#[test]
fn tab_strip_degrades_but_keeps_all_tabs_at_medium_width() {
    // 116 usable cols (120-col terminal minus chrome) can't fit full
    // labels, but the short-label mode keeps every tab reachable.
    let (_, ranges) = tab_strip_layout(0, 116);
    assert_eq!(ranges.len(), Screen::ALL.len());
    assert!(ranges.last().expect("ranges").1.end <= 116);
}

#[test]
fn tab_strip_windows_around_selected_when_very_narrow() {
    // 40 cols can't show ten tabs even short-labelled; the window
    // must still contain the selected tab and stay inside width.
    for selected in [0, 5, Screen::ALL.len() - 1] {
        let (_, ranges) = tab_strip_layout(selected, 40);
        assert!(
            ranges.iter().any(|(index, _)| *index == selected),
            "selected tab {selected} must stay visible"
        );
        assert!(ranges.last().expect("ranges").1.end <= 40);
    }
}

#[test]
fn tab_strip_ranges_are_disjoint_and_ordered() {
    let (_, ranges) = tab_strip_layout(3, 90);
    for pair in ranges.windows(2) {
        assert!(pair[0].1.end <= pair[1].1.start);
    }
}

#[test]
fn now_playing_layout_collapse_order() {
    let inner = |w| Rect::new(0, 0, w, 8);
    // Wide: all three regions.
    let full = now_playing_layout(inner(120));
    assert!(full.cover.is_some() && full.track.is_some());
    assert_eq!(full.transport.width, TRANSPORT_FULL_WIDTH);
    // Cover drops first; transport keeps full width.
    let mid = now_playing_layout(inner(80));
    assert!(mid.cover.is_none() && mid.track.is_some());
    assert_eq!(mid.transport.width, TRANSPORT_FULL_WIDTH);
    // Then transport compacts.
    let narrow = now_playing_layout(inner(50));
    assert!(narrow.track.is_some());
    assert!(narrow.compact_transport);
    assert_eq!(narrow.transport.width, TRANSPORT_COMPACT_WIDTH);
    // Finally the track panel goes; controls own the row.
    let tiny = now_playing_layout(inner(30));
    assert!(tiny.track.is_none());
    assert_eq!(tiny.transport.width, 30);
}

#[test]
fn compact_transport_toggle_ranges_fit_compact_width() {
    let ranges = transport_toggle_ranges("context", true, true, true);
    assert!(ranges[2].end < TRANSPORT_COMPACT_WIDTH);
}

/// Columns the toggles row consumes before the EQ chip, for the widest
/// combination of shuffle/repeat/like labels. Mirrors `render_transport`:
/// a leading space, then each chip as ` {label} ` with a two-column gap.
fn widest_toggles_used(compact: bool) -> u16 {
    let mut widest = 0;
    for repeat in ["off", "context", "track"] {
        for shuffle in [false, true] {
            for liked in [false, true] {
                let (a, b, c) = transport_toggle_labels(repeat, shuffle, liked, compact);
                let used = 1
                    + [a, b, c]
                        .iter()
                        .map(|label| label.chars().count() as u16 + 2)
                        .sum::<u16>()
                    + 4; // two 2-column gaps
                widest = widest.max(used);
            }
        }
    }
    widest
}

#[test]
fn eq_chip_never_overflows_the_transport_row() {
    // `EQ Small Speakers` is 17 columns; the compact transport is 26 wide
    // in total and the three toggles already own most of it. An
    // unconditional chip pushed `like` off the row.
    for (compact, width) in [
        (false, TRANSPORT_FULL_WIDTH),
        (true, TRANSPORT_COMPACT_WIDTH),
    ] {
        let used = widest_toggles_used(compact);
        assert!(used <= width, "toggles alone overflow at compact={compact}");
        for (preset, _) in spotuify_core::EQ_PRESETS {
            let label = eq_chip_label(preset, false, used, width);
            let cost = label
                .as_ref()
                .map_or(0, |label| label.chars().count() as u16 + 4);
            assert!(
                used + cost <= width,
                "{preset} chip {label:?} overflows a compact={compact} transport \
                 ({used} + {cost} > {width})"
            );
        }
    }
}

#[test]
fn eq_chip_shows_the_preset_when_it_fits_and_degrades_when_it_does_not() {
    // Wide row: the name is worth the columns.
    assert_eq!(
        eq_chip_label("Rock", false, 10, 40).as_deref(),
        Some("EQ Rock")
    );
    // Tight row: keep the marker, drop the name.
    assert_eq!(
        eq_chip_label("Small Speakers", false, 33, 40).as_deref(),
        Some("EQ")
    );
    // No room at all: draw nothing rather than wrap the row.
    assert_eq!(eq_chip_label("Rock", false, 25, 26), None);
    // Flat is the default and stays invisible at any width.
    assert_eq!(eq_chip_label("Flat", true, 0, 200), None);
}

#[test]
fn transport_renders_the_eq_chip_without_crowding_out_the_toggles() {
    let render = |app: &App, width: u16, compact: bool| {
        let mut terminal = Terminal::new(TestBackend::new(width, 6)).expect("terminal");
        terminal
            .draw(|frame| render_transport(frame, app, frame.area(), compact))
            .expect("draw");
        terminal_text(&terminal)
    };
    // Every toggle chip must survive whatever the EQ chip does; losing
    // `like` off the right edge is the failure this guards.
    let intact = |rendered: &str, width: u16| {
        for label in ["shuf", "rep", "like"] {
            assert!(
                rendered.contains(label),
                "{label} chip pushed off the row:\n{rendered}"
            );
        }
        for line in rendered.lines() {
            assert!(
                line.chars().count() <= width as usize,
                "row overflows {width}: {line:?}"
            );
        }
    };

    let mut app = test_app();
    app.playback.item = Some(item("fake:track:1", "Something"));

    // Flat is the default; a chip saying so on every screen is noise.
    let flat = render(&app, TRANSPORT_FULL_WIDTH, false);
    assert!(
        !flat.contains("EQ"),
        "flat curve must not show a chip:\n{flat}"
    );
    intact(&flat, TRANSPORT_FULL_WIDTH);

    // Wide transport, short preset: the name fits and is worth showing.
    app.eq = spotuify_core::EqSettings::from_preset("Rock").expect("Rock");
    let named = render(&app, TRANSPORT_FULL_WIDTH, false);
    assert!(named.contains("EQ Rock"), "expected EQ Rock in:\n{named}");
    intact(&named, TRANSPORT_FULL_WIDTH);

    // Same width, longest preset: `EQ Small Speakers` would overflow, so
    // the marker stays and the name goes.
    app.eq = spotuify_core::EqSettings::from_preset("Small Speakers").expect("preset");
    let degraded = render(&app, TRANSPORT_FULL_WIDTH, false);
    assert!(
        degraded.contains("EQ"),
        "expected an EQ marker in:\n{degraded}"
    );
    assert!(
        !degraded.contains("Small Speakers"),
        "the preset name does not fit and must be dropped:\n{degraded}"
    );
    intact(&degraded, TRANSPORT_FULL_WIDTH);

    // Compact transport (narrow panes and small terminals): the three
    // toggles already own the row, so the EQ chip yields entirely rather
    // than wrap. The `E` overlay and `spotuify eq` still show the curve.
    for preset in ["Rock", "Small Speakers"] {
        app.eq = spotuify_core::EqSettings::from_preset(preset).expect("preset");
        let compact = render(&app, TRANSPORT_COMPACT_WIDTH, true);
        assert!(
            !compact.contains("EQ"),
            "{preset}: no room for a chip on a compact transport:\n{compact}"
        );
        intact(&compact, TRANSPORT_COMPACT_WIDTH);
    }
}

#[test]
fn a_modal_that_steals_input_from_the_eq_overlay_also_paints_over_it() {
    // `handle_key` routes to the error modal BEFORE the EQ overlay, so
    // drawing the overlay on top of it left the user typing at something
    // they could not see. Error / login / confirm all arrive
    // asynchronously, so they can land while the overlay is open.
    let mut app = test_app();
    app.eq = spotuify_core::EqSettings::from_preset("Rock").expect("Rock");
    app.eq_overlay = Some(crate::app::EqOverlay::default());

    let draw = |app: &mut App| {
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).expect("terminal");
        terminal.draw(|frame| render(frame, app)).expect("draw");
        normalized_terminal_text(&terminal)
    };

    let alone = draw(&mut app);
    assert!(
        alone.contains("Equalizer"),
        "the overlay should draw when nothing outranks it:\n{alone}"
    );

    app.error = Some("Daemon is shutting down".to_string());
    let with_error = draw(&mut app);
    assert!(
        with_error.contains("Daemon is shutting down"),
        "the error modal must stay readable:\n{with_error}"
    );
    assert!(
        !with_error.contains("h/l band"),
        "the overlay must not paint over the modal that owns input:\n{with_error}"
    );
}

#[test]
fn wrapped_row_count_estimates_wrapping() {
    assert_eq!(wrapped_row_count("", 10), 1); // empty line still takes a row
    assert_eq!(wrapped_row_count("hello", 10), 1); // fits
    assert_eq!(wrapped_row_count("0123456789", 10), 1); // exact width
    assert_eq!(wrapped_row_count("01234567890", 10), 2); // one over → 2 rows
    assert_eq!(wrapped_row_count("anything", 0), 1); // zero width guard
}

#[test]
fn scope_reauth_banner_message_names_the_logout_login_recovery_path() {
    // User shouldn't have to guess what to do. The banner names the
    // exact CLI invocation they need to run.
    let msg = auth_banner_message(spotuify_protocol::AuthErrorKind::ScopeReauthRequired);
    assert!(
        msg.contains("logout"),
        "ScopeReauthRequired banner should tell the user to logout"
    );
    assert!(
        msg.contains("login"),
        "ScopeReauthRequired banner should tell the user to login"
    );
    assert!(
        msg.contains("permissions") || msg.contains("scopes"),
        "ScopeReauthRequired banner should explain it's a permissions issue, not a generic error"
    );
}

#[test]
fn expired_refresh_banner_message_directs_user_to_login_command() {
    let msg = auth_banner_message(spotuify_protocol::AuthErrorKind::ExpiredRefresh);
    assert!(msg.contains("login"), "ExpiredRefresh should mention login");
}

#[test]
fn forbidden_banner_message_directs_user_to_login_command() {
    let msg = auth_banner_message(spotuify_protocol::AuthErrorKind::Forbidden);
    assert!(msg.contains("login"), "Forbidden should mention login");
}

#[test]
fn invalid_grant_banner_message_directs_user_to_logout_then_login() {
    let msg = auth_banner_message(spotuify_protocol::AuthErrorKind::InvalidGrant);
    assert!(
        msg.contains("logout") && msg.contains("login"),
        "InvalidGrant should walk the user through logout + login"
    );
}

#[test]
fn not_logged_in_banner_message_directs_user_to_modal_login() {
    let msg = auth_banner_message(spotuify_protocol::AuthErrorKind::NotLoggedIn);
    assert!(
        msg.contains("Press Enter") && msg.contains("log in"),
        "NotLoggedIn should match the auto-open login modal path"
    );
}

#[test]
fn singalong_active_line_skips_blank_provider_rows() {
    let lines = vec![
        spotuify_core::LyricLine {
            start_ms: 0,
            text: "Alors on danse".to_string(),
            is_rtl: false,
        },
        spotuify_core::LyricLine {
            start_ms: 1_000,
            text: String::new(),
            is_rtl: false,
        },
        spotuify_core::LyricLine {
            start_ms: 2_000,
            text: "Qui dit etude dit travail".to_string(),
            is_rtl: false,
        },
    ];

    assert_eq!(active_singalong_lyric_line_index(&lines, 1_500, 0), Some(0));
    assert_eq!(active_singalong_lyric_line_index(&lines, 2_500, 0), Some(2));
}

fn test_app() -> App {
    App::test_fixture(Screen::Search)
}

fn transportless_provider_catalog() -> ProviderCatalog {
    let id = ProviderId::new("fake").expect("valid fake provider id");
    ProviderCatalog {
        default_provider: Some(id.clone()),
        providers: vec![ProviderDescriptor {
            id,
            uri_scheme: UriScheme::Fake,
            display_name: "Fake".to_string(),
            capabilities: ProviderCaps::default(),
            is_default: true,
        }],
    }
}

fn terminal_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let area = buffer.area();
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalized_terminal_text(terminal: &Terminal<TestBackend>) -> String {
    terminal_text(terminal)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn stale_device() -> Device {
    Device {
        id: Some("stale-device".to_string()),
        name: "Stale Speaker".to_string(),
        kind: "Speaker".to_string(),
        is_active: true,
        is_restricted: false,
        supports_volume: true,
        volume_percent: Some(42),
    }
}

fn install_stale_active_queue(app: &mut App) {
    let current = item("fake:track:stale-current", "Stale Current Track");
    app.playback.item = Some(current.clone());
    app.playback.is_playing = true;
    app.queue = Queue {
        currently_playing: Some(current),
        items: vec![item("fake:track:stale-next", "Stale Next Track")],
        session_active: true,
        ..Queue::default()
    };
}

#[test]
fn transportless_device_picker_ignores_stale_devices_and_filter_and_wraps_reason() {
    let mut app = test_app();
    app.provider_catalog = Some(transportless_provider_catalog());
    app.devices = vec![stale_device()];
    app.list_filter_query = "Stale".to_string();
    app.device_picker = Some(crate::app::DevicePickerModal { selected: 0 });
    let mut terminal = Terminal::new(TestBackend::new(64, 24)).expect("terminal");

    terminal
        .draw(|frame| render_device_picker(frame, frame.area(), &app))
        .expect("draw");
    let rendered = normalized_terminal_text(&terminal);

    assert!(rendered.contains("Fake does not support playback devices."));
    assert!(!rendered.contains("Loading devices"));
    assert!(!rendered.contains("No matching devices"));
    assert!(!rendered.contains("Stale Speaker"));
    assert!(rendered.contains("Esc close"));
}

#[test]
fn device_picker_keeps_loading_state_for_legacy_and_supported_catalogs() {
    for provider_catalog in [None, {
        let mut catalog = transportless_provider_catalog();
        catalog.providers[0].capabilities.transport = Some(TransportCaps {
            devices: true,
            ..TransportCaps::default()
        });
        Some(catalog)
    }] {
        let mut app = test_app();
        app.provider_catalog = provider_catalog;
        app.device_picker = Some(crate::app::DevicePickerModal { selected: 0 });
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).expect("terminal");

        terminal
            .draw(|frame| render_device_picker(frame, frame.area(), &app))
            .expect("draw");
        let rendered = normalized_terminal_text(&terminal);

        assert!(rendered.contains("Loading devices"));
        assert!(!rendered.contains("does not support playback devices"));
    }
}

#[test]
fn transportless_queue_fullscreen_ignores_stale_active_queue_and_wraps_reason() {
    let mut app = test_app();
    let mut catalog = transportless_provider_catalog();
    catalog.providers[0].display_name = "A Very Long Fake Provider".to_string();
    app.provider_catalog = Some(catalog);
    install_stale_active_queue(&mut app);
    let mut terminal = Terminal::new(TestBackend::new(72, 28)).expect("terminal");

    terminal
        .draw(|frame| render_queue_fullscreen(frame, &mut app, frame.area()))
        .expect("draw");
    let rendered = normalized_terminal_text(&terminal);

    assert!(rendered.contains("A Very Long Fake Provider does not support playback queues."));
    assert!(!rendered.contains("Queue is unavailable until playback is active."));
    assert!(!rendered.contains("Stale Current Track"));
    assert!(!rendered.contains("Stale Next Track"));
}

#[test]
fn transportless_queue_rail_ignores_stale_active_queue() {
    let mut app = test_app();
    app.provider_catalog = Some(transportless_provider_catalog());
    install_stale_active_queue(&mut app);
    let mut terminal = Terminal::new(TestBackend::new(38, 12)).expect("terminal");

    terminal
        .draw(|frame| render_queue_rail(frame, &app, frame.area()))
        .expect("draw");
    let rendered = normalized_terminal_text(&terminal);

    assert!(rendered.contains("Fake does not support playback"));
    assert!(rendered.contains("queues."));
    assert!(!rendered.contains("Stale Current Track"));
    assert!(!rendered.contains("Stale Next Track"));
}

#[test]
fn player_home_reaches_transportless_reason_while_actions_stay_gated() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.provider_catalog = Some(transportless_provider_catalog());
    install_stale_active_queue(&mut app);
    app.playback = Playback::default();

    assert!(!app.action_supported(TuiAction::OpenQueue));
    assert!(!app.action_supported(TuiAction::ToggleQueueRail));
    assert!(!app.action_supported(TuiAction::OpenDevicePicker));

    let rendered = render_lines(&mut app, 80, 28)
        .join("\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    assert!(rendered.contains("Fake does not support playback queues."));
    assert!(!rendered.contains("Stale Current Track"));
    assert!(!rendered.contains("Stale Next Track"));
    assert!(!rendered.contains("Start playback from Search or Library"));
}

#[test]
fn now_playing_chrome_uses_dynamic_palette_roles() {
    let mut app = test_app();
    // A deep-blue cover: dark enough that the accent keeps light text.
    app.palette = crate::widgets::style::UiPalette {
        dominant: Some((0, 0, 80)),
    };
    // `render` publishes the palette for the frame; this test draws one
    // panel on its own, so it has to do the same.
    crate::widgets::style::set_active_palette(app.palette);
    crate::widgets::style::set_active_theme(&app.theme);
    let (want_accent, want_ink, want_rail) = (accent(), accent_foreground(), now_playing_rail());
    assert_ne!(want_accent, crate::widgets::style::tokens::accent());

    let mut terminal = Terminal::new(TestBackend::new(90, PLAYER_HEIGHT)).expect("terminal");
    terminal
        .draw(|frame| render_now_playing(frame, &mut app, frame.area()))
        .expect("draw");
    let buf = terminal.backend().buffer();
    let area = buf.area();
    let mut saw_title_chip = false;
    for y in 0..area.height {
        for x in 0..area.width {
            let cell = &buf[(x, y)];
            saw_title_chip |= cell.bg == want_accent && cell.fg == want_ink;
        }
    }
    assert!(saw_title_chip, "the title chip should use the cover accent");
    assert_eq!(buf[(0, 0)].fg, want_rail);
    crate::widgets::style::set_active_palette(crate::widgets::style::UiPalette::DEFAULT);
}

fn item(uri: &str, name: &str) -> MediaItem {
    item_kind(uri, name, MediaKind::Track)
}

fn item_kind(uri: &str, name: &str, kind: MediaKind) -> MediaItem {
    MediaItem {
        id: Some(
            spotuify_core::ResourceUri::parse(uri)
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

fn render_lines(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal should build");
    terminal
        .draw(|frame| render(frame, app))
        .expect("render should complete");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

#[test]
fn full_frame_renders_without_panic_at_narrow_widths() {
    // Regression net for the responsive collapse: every tier of the
    // tab strip + now-playing layout must render a full frame, all
    // the way down to absurdly small terminals.
    for (width, height) in [(160u16, 40u16), (110, 32), (80, 28), (50, 24), (34, 18)] {
        let mut app = test_app();
        let lines = render_lines(&mut app, width, height);
        assert_eq!(lines.len(), height as usize, "{width}x{height} frame");
    }
}

/// Set up the Player page with the spectrum panel showing and the style
/// picker open on top: the one frame that draws the visualizer twice, at
/// two different sizes.
fn app_with_panel_and_picker(style: &str) -> App {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.player_large = true;
    app.viz_enabled = true;
    app.spectrum_bands = [0.7; 12];
    app.set_viz_style(style);
    app.viz_style_picker = Some(crate::app::VizStylePicker {
        selected: 0,
        previous_style: style.to_string(),
        filter: String::new(),
        filter_active: false,
    });
    app
}

#[test]
fn panel_and_preview_keep_independent_motion_state() {
    use crate::widgets::viz::VizViewport;

    let mut app = app_with_panel_and_picker("classic-peak");

    for _ in 0..4 {
        for state in &app.viz_states {
            state.borrow_mut().on_spectrum_frame();
        }
        render_lines(&mut app, 160, 40);
    }

    let panel = app.viz_state(VizViewport::Panel).borrow();
    let preview = app.viz_state(VizViewport::Preview).borrow();
    assert!(
        panel.has_motion_state() && preview.has_motion_state(),
        "both viewports should have primed physics buffers"
    );
    // One build each. More than that means a viewport is being resized
    // every frame by the other one's geometry, which resets the peak caps
    // and stops the animation dead.
    assert_eq!(panel.rebuilds(), 1, "panel state rebuilt more than once");
    assert_eq!(
        preview.rebuilds(),
        1,
        "preview state rebuilt more than once"
    );
}

/// The waveform arrives on `SpectrumFrame` and has to reach the renderer
/// through `App` and `render_viz`. Nothing else in the TUI reads it, so
/// without this the whole plumbing could be dropped and every other test
/// would still pass — the panel would just quietly draw a flat line.
#[test]
fn the_oscilloscope_panel_traces_the_waveform_the_app_holds() {
    let mut app = app_with_panel_and_picker("wave");
    let resting = render_lines(&mut app, 160, 40);

    app.spectrum_waveform = (0..spotuify_protocol::VIZ_WAVEFORM_POINTS)
        .map(|i| {
            (i as f32 / spotuify_protocol::VIZ_WAVEFORM_POINTS as f32 * std::f32::consts::TAU).sin()
        })
        .collect();
    let traced = render_lines(&mut app, 160, 40);

    assert_ne!(
        resting, traced,
        "the wave panel ignored App::spectrum_waveform"
    );
}

/// Every foreground colour the visualizer painted, drawn on its own so
/// the surrounding chrome's colours stay out of the count.
///
/// Colour is forced on rather than inherited: `VizWidget::new` reads
/// `NO_COLOR` from the environment, and under it the spectrum draws
/// unstyled glyphs with no tiers to count at all.
fn viz_colors(app: &mut App, width: u16, height: u16) -> std::collections::HashSet<Color> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            let area = frame.area();
            frame.render_stateful_widget(
                viz_widget(app).color_enabled(true),
                area,
                &mut app
                    .viz_state(crate::widgets::viz::VizViewport::Panel)
                    .borrow_mut(),
            );
        })
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .filter(|(x, y)| !buffer[(*x, *y)].symbol().trim().is_empty())
        .map(|(x, y)| buffer[(x, y)].fg)
        .collect()
}

/// The spectrum's low/mid/high tiers are the only thing that makes the
/// panel readable at a glance. `render_viz` used to hand the widget
/// `accent()` unconditionally, and `accent()` falls back to the theme's
/// accent — so with no cover art loaded every bar came out one flat
/// colour and the tiers vanished.
#[test]
fn spectrum_tiers_show_without_cover_art_and_yield_to_it_when_loaded() {
    use crate::widgets::style::{set_active_palette, tokens, UiPalette};

    crate::widgets::style::set_active_theme(&spotuify_core::ThemeSpec::terminal_default());
    let mut app = app_with_panel_and_picker("bars");
    app.viz_style_picker = None;
    app.spectrum_bands = [1.0; 12];

    set_active_palette(UiPalette::DEFAULT);
    let bare = viz_colors(&mut app, 60, 12);
    assert_eq!(
        bare,
        [tokens::success(), tokens::warn(), tokens::danger()]
            .into_iter()
            .collect(),
        "with no cover the bars must keep their three intensity tiers"
    );

    let cover =
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(8, 8, image::Rgb([0, 0, 80])));
    set_active_palette(UiPalette::from_cover(&cover).expect("palette from solid art"));
    let tinted = viz_colors(&mut app, 60, 12);
    assert_eq!(
        tinted.len(),
        1,
        "a loaded cover tints the whole spectrum with its accent, got {tinted:?}"
    );
    assert_eq!(
        tinted.iter().next().copied(),
        crate::widgets::style::cover_accent(),
        "the tint must be the cover's accent"
    );

    set_active_palette(UiPalette::DEFAULT);
}

/// The fullscreen panels inset by 2 columns and 1 row, and used to clear
/// only the inset area — so the player screen's borders stayed visible in
/// the margin and framed the panel. Nothing underneath may survive.
#[test]
fn the_fullscreen_visualizer_leaves_nothing_of_the_screen_underneath() {
    const WIDTH: u16 = 80;
    const HEIGHT: u16 = 30;

    let mut app = app_with_panel_and_picker("bars");
    app.viz_style_picker = None;

    let beneath = render_lines(&mut app, WIDTH, HEIGHT);
    assert!(
        beneath.iter().any(|line| line.contains('│')),
        "the player screen should be drawing borders for this test to mean anything"
    );

    app.fullscreen_panel = Some(crate::app::FullscreenPanel::Visualizer);
    let over = render_lines(&mut app, WIDTH, HEIGHT);

    // The inset: whole top and bottom rows, and the outer two columns of
    // every row between them.
    let last_row = over.len() - 1;
    let leaked: String = over
        .iter()
        .enumerate()
        .flat_map(|(row, line)| {
            let chars: Vec<char> = line.chars().collect();
            if row == 0 || row == last_row {
                chars
            } else {
                [&chars[..2], &chars[chars.len() - 2..]].concat()
            }
        })
        .filter(|ch| !ch.is_whitespace())
        .collect();
    assert!(
        leaked.is_empty(),
        "the fullscreen visualizer's margin still shows the screen beneath: {leaked:?}"
    );
}

/// Same guarantee as `panel_and_preview_keep_independent_motion_state`,
/// for a batch-2 driver. `sand` is the strictest case: its automaton is a
/// dot-resolution grid, so a rebuild wipes the whole bed.
#[test]
fn a_particle_driver_keeps_per_viewport_state_across_frames() {
    use crate::widgets::viz::VizViewport;

    let mut app = app_with_panel_and_picker("sand");

    for _ in 0..4 {
        for state in &app.viz_states {
            state.borrow_mut().on_spectrum_frame();
        }
        render_lines(&mut app, 160, 40);
    }

    for viewport in [VizViewport::Panel, VizViewport::Preview] {
        let state = app.viz_state(viewport).borrow();
        assert!(
            state.has_motion_state(),
            "{viewport:?} never primed its grid"
        );
        assert_eq!(
            state.rebuilds(),
            1,
            "{viewport:?} grid rebuilt more than once"
        );
    }
}

#[test]
fn pulse_coordinate_cache_is_built_once_per_viewport() {
    use crate::widgets::viz::VizViewport;

    let mut app = app_with_panel_and_picker("pulse");

    for _ in 0..4 {
        for state in &app.viz_states {
            state.borrow_mut().on_spectrum_frame();
        }
        render_lines(&mut app, 160, 40);
    }

    // Rebuilding this cache is a hypot + atan2 per dot; at 30 Hz across
    // two viewports that is the whole CPU budget.
    assert_eq!(
        app.viz_state(VizViewport::Panel).borrow().pulse_rebuilds(),
        1,
        "panel pulse coords rebuilt more than once"
    );
    assert_eq!(
        app.viz_state(VizViewport::Preview)
            .borrow()
            .pulse_rebuilds(),
        1,
        "preview pulse coords rebuilt more than once"
    );
}

#[test]
fn a_picker_opened_over_the_fullscreen_visualizer_stays_visible() {
    let mut app = app_with_panel_and_picker("bars");
    app.fullscreen_panel = Some(FullscreenPanel::Visualizer);

    let lines = render_lines(&mut app, 160, 40);

    // The fullscreen panel is a screen, not a modal: the picker opened on
    // top of it owns the keyboard, so it must own the pixels too.
    assert!(
        lines.iter().any(|line| line.contains("up/down preview")),
        "the picker's footer should be visible over the fullscreen panel"
    );
}

/// `winamp`, the loudest built-in: black background, pure-green accent,
/// white text. Anything that follows the theme must move.
fn winamp_theme() -> spotuify_core::ThemeSpec {
    spotuify_core::ThemeSpec {
        name: "winamp".to_string(),
        source: spotuify_core::ThemeSource::Builtin,
        bg: Some("#000000".to_string()),
        accent: Some("#00FF00".to_string()),
        bright_fg: Some("#FFFFFF".to_string()),
        fg: Some("#969696".to_string()),
        green: Some("#29CE10".to_string()),
        yellow: Some("#D6B521".to_string()),
        red: Some("#EF3110".to_string()),
    }
}

fn render_colours(app: &mut App, width: u16, height: u16) -> Vec<(Color, Color)> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| render(frame, app)).expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .map(|(x, y)| {
            let cell = &buffer[(x, y)];
            (cell.fg, cell.bg)
        })
        .collect()
}

#[test]
fn a_theme_repaints_the_chrome_but_never_the_media_kind_legend() {
    let mut app = test_app();
    app.screen = Screen::Player;
    let default_frame = render_colours(&mut app, 120, 32);

    app.theme = winamp_theme();
    let themed_frame = render_colours(&mut app, 120, 32);

    assert_eq!(default_frame.len(), themed_frame.len());
    assert!(
        default_frame != themed_frame,
        "a theme that changes every role must change the frame"
    );

    // The theme's own colours must actually appear…
    let accent = Color::Rgb(0, 255, 0);
    let bright_fg = Color::Rgb(255, 255, 255);
    assert!(
        themed_frame
            .iter()
            .any(|(fg, bg)| *fg == accent || *bg == accent),
        "the theme accent should be painted somewhere"
    );
    assert!(
        themed_frame.iter().any(|(fg, _)| *fg == bright_fg),
        "the theme's bright_fg should be painted somewhere"
    );
    // …and the built-in ones must be gone.
    let builtin_accent = Color::Rgb(120, 210, 240);
    assert!(
        !themed_frame
            .iter()
            .any(|(fg, bg)| *fg == builtin_accent || *bg == builtin_accent),
        "no cell should keep the built-in accent under a theme"
    );

    // The media-kind hues are a legend, not decoration: they identify a
    // category, so a theme must not repaint them.
    for kind in [kind_podcast(), kind_album(), kind_artist()] {
        assert_eq!(
            default_frame.iter().filter(|(fg, _)| *fg == kind).count(),
            themed_frame.iter().filter(|(fg, _)| *fg == kind).count(),
            "media-kind legend colour {kind:?} must survive a theme"
        );
    }
}

#[test]
fn a_theme_without_a_background_leaves_the_terminals_own_showing() {
    let mut app = test_app();
    app.screen = Screen::Player;
    let mut theme = winamp_theme();
    theme.bg = None;
    app.theme = theme;

    let frame = render_colours(&mut app, 120, 32);
    assert!(
        frame.iter().any(|(_, bg)| *bg == Color::Reset),
        "a theme with no `bg` must leave painted surfaces transparent"
    );
    assert!(
        frame.iter().any(|(fg, _)| *fg == Color::Rgb(0, 255, 0)),
        "the rest of the theme still applies"
    );
    // Transparent is right for a *surface* and wrong for *ink*. An
    // unpainted cell keeps both at Reset, which is fine — but once we
    // paint a background we have chosen a colour, so we owe that cell a
    // foreground too. Leaving it Reset means the terminal's own text
    // colour, which on a dark terminal is light: light-on-yellow.
    let bad: Vec<_> = frame
        .iter()
        .filter(|(fg, bg)| *fg == Color::Reset && *bg != Color::Reset)
        .collect();
    assert!(
        bad.is_empty(),
        "{} painted cells fall back to the terminal foreground: {:?}",
        bad.len(),
        &bad[..bad.len().min(3)]
    );
}

#[test]
fn the_picker_flags_an_applied_theme_whose_file_is_gone() {
    let mut app = test_app();
    let mut gone = winamp_theme();
    gone.name = "mine".to_string();
    app.theme = gone.clone();
    app.theme_picker = Some(crate::app::ThemePicker {
        themes: vec![gone, spotuify_core::ThemeSpec::terminal_default()],
        selected: 0,
        previous: spotuify_core::ThemeSpec::terminal_default(),
        filter: String::new(),
        filter_active: false,
        orphaned: Some("mine".to_string()),
    });

    let frame = render_lines(&mut app, 120, 32).join("\n");
    assert!(frame.contains("mine"), "the applied theme should be listed");
    assert!(
        frame.contains("file removed"),
        "and marked as no longer pickable: {frame}"
    );
}

#[test]
fn the_theme_picker_lists_names_sources_and_swatches() {
    let mut app = test_app();
    app.theme_picker = Some(crate::app::ThemePicker {
        themes: vec![spotuify_core::ThemeSpec::terminal_default(), winamp_theme()],
        selected: 1,
        previous: spotuify_core::ThemeSpec::terminal_default(),
        filter: String::new(),
        filter_active: false,
        orphaned: None,
    });
    app.theme = winamp_theme();

    let lines = render_lines(&mut app, 120, 32);
    let frame = lines.join("\n");
    assert!(frame.contains("Theme"), "the picker should be titled");
    assert!(frame.contains("winamp"), "themes should be listed by name");
    assert!(frame.contains("builtin"), "each row should show its source");
    assert!(
        frame.contains("up/down preview"),
        "the picker should explain its keys"
    );
}

#[test]
fn viz_style_picker_renders_its_live_preview_over_the_player_panel() {
    // The picker draws the spectrum a second time in the same frame, on
    // top of the player panel's own copy. Both must render, and the
    // animation must not double-step (see `StepClock`).
    let mut app = test_app();
    app.viz_enabled = true;
    app.spectrum_bands = [0.6; 12];
    app.set_viz_style("classic-peak");
    app.viz_style_picker = Some(crate::app::VizStylePicker {
        selected: 0,
        previous_style: "bars".to_string(),
        filter: String::new(),
        filter_active: false,
    });

    for (width, height) in [(160u16, 40u16), (80, 28), (34, 18)] {
        let lines = render_lines(&mut app, width, height);
        assert_eq!(lines.len(), height as usize, "{width}x{height} frame");
    }

    let lines = render_lines(&mut app, 160, 40);
    assert!(
        lines.iter().any(|line| line.contains("Visualizer")),
        "the picker should be titled"
    );
    assert!(
        lines.iter().any(|line| line.contains("classic-peak")),
        "every style should be listed by name"
    );
}

#[test]
fn fullscreen_visualizer_reports_the_style_and_hints_when_disabled() {
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Visualizer);
    app.set_viz_style("retro");

    app.viz_enabled = false;
    let lines = render_lines(&mut app, 120, 32);
    assert!(
        lines.iter().any(|line| line.contains("style=retro")),
        "the panel title should name the style"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("Press v to enable it")),
        "a disabled visualizer should say how to turn it on"
    );

    app.viz_enabled = true;
    app.spectrum_bands = [0.9; 12];
    let lines = render_lines(&mut app, 120, 32);
    assert!(
        !lines.iter().any(|line| line.contains("Press v to enable")),
        "an enabled visualizer should render the spectrum instead of the hint"
    );
}

#[test]
fn playlists_hint_bar_advertises_queue_whole_playlist() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    let lines = render_lines(&mut app, 170, 32);
    assert!(
        lines.iter().any(|line| line.contains("Queue playlist")),
        "hint bar should advertise queueing the whole playlist"
    );
    assert!(
        lines.iter().any(|line| line.contains("Help")),
        "hint bar should always end with the Help escape hatch"
    );
    // Narrow terminals keep the head of the list + Help.
    let narrow = render_lines(&mut app, 60, 24);
    assert!(
        narrow.iter().any(|line| line.contains("Help")),
        "Help must survive narrow widths"
    );
}

#[test]
fn queue_rail_renders_beside_the_current_screen() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.right_rail = RightRailMode::Queue;
    app.queue.session_active = true;
    app.queue.items = vec![item("spotify:track:first", "First Up")];

    let lines = render_lines(&mut app, 120, 32);

    assert!(
        lines.iter().any(|line| line.contains("Search")),
        "main screen should still render"
    );
    // Title chip now reads "Queue  ·  Q hide  ·  N" — match the
    // hide hint substring so we're tolerant to the exact chip
    // formatting.
    let rail_line = lines
        .iter()
        .find(|line| line.contains("Q hide"))
        .expect("queue rail title should be visible");
    let rail_x = rail_line
        .find("Q hide")
        .expect("queue rail should have an x position");
    assert!(
        rail_x > 78,
        "queue rail should render on the right, got x={rail_x}"
    );
    assert!(
        lines.iter().any(|line| line.contains("First Up")),
        "queue items should render in the rail"
    );
}

#[test]
fn queue_rail_hides_cached_items_without_active_session() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.right_rail = RightRailMode::Queue;
    app.queue.session_active = false;
    app.queue.items = vec![item("spotify:track:first", "First Up")];

    let output = render_lines(&mut app, 120, 32).join("\n");

    assert!(output.contains("Q hide"));
    assert!(!output.contains("First Up"));
}

#[test]
fn player_controls_render_below_main_content() {
    let mut app = test_app();
    app.screen = Screen::Library;
    app.playback.item = Some(item("spotify:track:now", "Now Playing"));
    // Use a unique artist string we can grep for. The title now
    // renders as big-text block glyphs (no longer plain "Now
    // Playing" in the symbol dump), so we look for the artist
    // subtitle to confirm the active-track info is visible.
    if let Some(ref mut t) = app.playback.item {
        t.subtitle = "Test Artist Confirmed".to_string();
    }

    let lines = render_lines(&mut app, 120, 32);
    let glyphs = ["▶", "⏸", "⏭", "⏮"];
    let controls_y = lines
        .iter()
        .position(|line| glyphs.iter().any(|g| line.contains(g)))
        .expect("transport chips should be visible");

    assert!(
        controls_y >= 22,
        "transport chips should be in the bottom player area, got row {controls_y}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("Test Artist Confirmed")),
        "bottom player should show the active track's artist subtitle"
    );
}

#[test]
fn search_results_render_as_one_list_with_type_tabs() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![
        item_kind("spotify:track:first", "First Song", MediaKind::Track),
        item_kind("spotify:artist:artist-one", "Artist One", MediaKind::Artist),
        item_kind("spotify:playlist:mix", "Road Mix", MediaKind::Playlist),
        item_kind("spotify:show:podcast", "Signal Podcast", MediaKind::Show),
    ];

    let lines = render_lines(&mut app, 140, 32);

    for label in ["Tracks 1", "Artists 1", "Playlists 1", "Podcasts 1"] {
        assert!(lines.iter().any(|line| line.contains(label)));
    }
    assert!(lines.iter().any(|line| line.contains("First Song")));
    for (index, name) in [(1, "Artist One"), (2, "Road Mix"), (3, "Signal Podcast")] {
        assert!(!lines.iter().any(|line| line.contains(name)));
        app.selected = index;
        let focused = render_lines(&mut app, 140, 32);
        assert!(focused.iter().any(|line| line.contains(name)));
    }
}

#[test]
fn snapshot_23_tabs() {
    let mut app = test_app();
    app.screen = Screen::Library;
    let lines = render_lines(&mut app, 140, 32);
    // Tabs live in the first 3-4 rows of the body.
    let tabs_band = &lines[0..6];
    println!(
        "\n--- 23-tabs — chip-styled numeric prefixes, active tab inverted ---\n{}\n--- end ---\n",
        tabs_band.join("\n")
    );
    assert!(
        tabs_band.iter().any(|l| l.contains("Library")),
        "Library tab should render"
    );
}

#[test]
fn snapshot_16_modals() {
    // 16a: playlist picker
    let mut app = test_app();
    app.playlists = vec![
        Playlist {
            id: "p1".to_string(),
            name: "Quiet Storm".to_string(),
            owner: "me".to_string(),
            tracks_total: 41,
            image_url: Some("x".to_string()),
            version_token: None,
        },
        Playlist {
            id: "p2".to_string(),
            name: "Coding".to_string(),
            owner: "me".to_string(),
            tracks_total: 12,
            image_url: None,
            version_token: None,
        },
    ];
    app.playlist_picker = Some(crate::app::PlaylistPickerModal {
        uris: vec!["spotify:track:wonder".to_string()],
        selected: 0,
        selected_playlist_ids: HashSet::from(["p1".to_string()]),
    });
    let lines = render_lines(&mut app, 100, 28);
    println!(
        "\n--- 16a-playlist-picker ---\n{}\n--- end ---\n",
        lines.join("\n")
    );

    // 16b: confirm modal
    let mut app2 = test_app();
    app2.confirm_modal = Some(crate::app::ConfirmModal {
        title: "Reset cache".to_string(),
        body: "This will delete all cached playlists and library items.".to_string(),
        on_confirm: crate::app::ConfirmAction::Tui(crate::tui_actions::TuiAction::Refresh),
    });
    let lines2 = render_lines(&mut app2, 100, 28);
    println!(
        "\n--- 16b-confirm-modal ---\n{}\n--- end ---\n",
        lines2.join("\n")
    );

    // 16c: error modal — 403 / scope flavour.
    let mut app3 = test_app();
    app3.error = Some(
        "Spotify API 403 on POST /playlists/abc/tracks: scope playlist-modify-public required"
            .to_string(),
    );
    let lines3 = render_lines(&mut app3, 100, 28);
    println!(
        "\n--- 16c-error-modal (403/scope) ---\n{}\n--- end ---\n",
        lines3.join("\n")
    );
}

#[test]
fn snapshot_13_lyrics() {
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Lyrics);
    app.playback.item = Some(item("spotify:track:doves", "Doves in the Wind"));
    if let Some(ref mut t) = app.playback.item {
        t.subtitle = "SZA · Kendrick Lamar".to_string();
    }
    app.lyrics = Some(spotuify_core::SyncedLyrics {
        provider: spotuify_core::LyricsProvider::Lrclib,
        track_uri: "spotify:track:doves".to_string(),
        lines: vec![
            spotuify_core::LyricLine {
                start_ms: 0,
                text: "Real lovers don't change".to_string(),
                is_rtl: false,
            },
            spotuify_core::LyricLine {
                start_ms: 4000,
                text: "They only put up with us a little longer".to_string(),
                is_rtl: false,
            },
            spotuify_core::LyricLine {
                start_ms: 8000,
                text: "Real lovers don't lie".to_string(),
                is_rtl: false,
            },
            spotuify_core::LyricLine {
                start_ms: 12000,
                text: "Lookin' in your eyes I can taste the truth".to_string(),
                is_rtl: false,
            },
            spotuify_core::LyricLine {
                start_ms: 16000,
                text: "Doves in the wind".to_string(),
                is_rtl: false,
            },
            spotuify_core::LyricLine {
                start_ms: 20000,
                text: "I'm callin' for you".to_string(),
                is_rtl: false,
            },
        ],
        fetched_at_ms: 0,
        synced: true,
        language: None,
        source_url: None,
    });
    app.playback.progress_ms = 16500;
    app.lyrics_offset_ms = 0;
    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    println!(
        "\n--- 13-lyrics — active-line emphasis + thumb header + provider footer ---\n{}\n--- end ---\n",
        body.join("\n")
    );
}

#[test]
fn snapshot_12_diagnostics() {
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Diagnostics);
    app.diagnostics_logs = vec![
        "2026-05-15T12:00:00Z INFO  daemon: started".to_string(),
        "2026-05-15T12:00:01Z DEBUG spotify: token refreshed".to_string(),
        "2026-05-15T12:00:02Z WARN  spotify: rate-limit hit, backing off 30s".to_string(),
        "2026-05-15T12:00:03Z ERROR spotify: 411 on PUT /me/tracks (legacy build?)".to_string(),
        "2026-05-15T12:00:04Z INFO  player: ready spotuify-hume".to_string(),
    ];
    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    println!(
        "\n--- 12-diagnostics — section chips + log severity chips ---\n{}\n--- end ---\n",
        body.join("\n")
    );
}

#[test]
fn snapshot_11_devices() {
    let mut app = test_app();
    app.devices = vec![
        Device {
            id: Some("a".into()),
            name: "iPhone — Bhekani".to_string(),
            kind: "Smartphone".to_string(),
            is_active: false,
            is_restricted: false,
            supports_volume: true,
            volume_percent: Some(45),
        },
        Device {
            id: Some("b".into()),
            name: "Living Room".to_string(),
            kind: "Speaker".to_string(),
            is_active: true,
            is_restricted: false,
            supports_volume: true,
            volume_percent: Some(72),
        },
        Device {
            id: Some("c".into()),
            name: "Studio Mac".to_string(),
            kind: "Computer".to_string(),
            is_active: false,
            is_restricted: false,
            supports_volume: false,
            volume_percent: None,
        },
        Device {
            id: Some("d".into()),
            name: "Old AirPlay".to_string(),
            kind: "CastAudio".to_string(),
            is_active: false,
            is_restricted: true,
            supports_volume: false,
            volume_percent: None,
        },
    ];
    app.device_picker = Some(crate::app::DevicePickerModal { selected: 1 });
    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    let full_output = lines.join("\n");
    let output = body.join("\n");
    assert!(full_output.contains("● active"), "{full_output}");
    assert!(full_output.contains("vol 72%"), "{full_output}");
    assert!(full_output.contains("Ctrl-f filter"), "{full_output}");
    assert!(full_output.contains("O audio output"), "{full_output}");
    println!(
        "\n--- 11-devices — picker state + volume/actions parity ---\n{output}\n--- end ---\n"
    );
}

#[test]
fn snapshot_10_queue() {
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    app.playback.item = Some(item("spotify:track:now", "Have You Ever Loved Somebody"));
    app.playback.is_playing = true;
    if let Some(ref mut t) = app.playback.item {
        t.subtitle = "Luther Vandross".to_string();
    }
    app.queue.session_active = true;
    app.queue.currently_playing = app.playback.item.clone();
    app.queue.items = vec![
        item_kind_full(
            "spotify:track:next1",
            "Sweet Thing",
            "Mary J. Blige",
            247_000,
            MediaKind::Track,
        ),
        item_kind_full(
            "spotify:track:next2",
            "Never Too Much",
            "Luther Vandross",
            248_000,
            MediaKind::Track,
        ),
        item_kind_full(
            "spotify:track:next3",
            "A House Is Not a Home",
            "Luther Vandross",
            281_000,
            MediaKind::Track,
        ),
    ];
    // Queue overlay reads visible_items(), which only exposes live
    // queue rows when Spotify reports an active session.
    app.selected = 1;
    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    println!(
        "\n--- 10-queue — now-playing card + Up Next with counts ---\n{}\n--- end ---\n",
        body.join("\n")
    );
}

#[test]
fn snapshot_09_playlists() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.playlists = vec![
        Playlist {
            id: "p1".to_string(),
            name: "Quiet Storm".to_string(),
            owner: "me".to_string(),
            tracks_total: 41,
            image_url: Some("x".to_string()),
            version_token: None,
        },
        Playlist {
            id: "p2".to_string(),
            name: "Coding".to_string(),
            owner: "anita".to_string(),
            tracks_total: 12,
            image_url: None,
            version_token: None,
        },
        Playlist {
            id: "p3".to_string(),
            name: "Sunday Roast".to_string(),
            owner: "me".to_string(),
            tracks_total: 27,
            image_url: Some("x".to_string()),
            version_token: None,
        },
    ];
    app.playlist_selected = 2;
    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    println!(
        "\n--- 09-playlists — list with art/no-art markers and owner ---\n{}\n--- end ---\n",
        body.join("\n")
    );
    let rendered = body.join("\n");
    assert!(rendered.contains("Artwork"));
    assert!(rendered.contains("Liked Songs"));
    assert!(rendered.contains("Coding"));
    assert!(rendered.contains("generated fallback"));
}

#[test]
fn playlist_detail_renders_duplicate_occurrence_marks_independently() {
    let mut app = test_app();
    app.screen = Screen::Playlists;
    app.selected_playlist_id = Some("fake:playlist:mix".to_string());
    app.selected_playlist_name = Some("Mix".to_string());
    app.playlist_tracks = vec![
        item("fake:track:duplicate", "Duplicate"),
        item("fake:track:duplicate", "Duplicate"),
    ];
    app.playlist_marks_playlist_id = app.selected_playlist_id.clone();
    app.playlist_marked_positions.insert(0);

    let rows = render_lines(&mut app, 100, 32)
        .into_iter()
        .filter(|line| line.contains("Duplicate"))
        .collect::<Vec<_>>();

    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains('●'), "{}", rows[0]);
    assert!(!rows[1].contains('●'), "{}", rows[1]);
}

#[test]
fn snapshot_08_library_rows() {
    let mut app = test_app();
    app.screen = Screen::Library;
    app.library_items = vec![
        item_kind_full(
            "spotify:track:t1",
            "Never Too Much",
            "Luther Vandross",
            248_000,
            MediaKind::Track,
        ),
        item_kind_full(
            "spotify:track:t2",
            "If This World Were Mine",
            "Luther Vandross",
            281_000,
            MediaKind::Track,
        ),
        item_kind_full(
            "spotify:album:a1",
            "Forever, for Always, for Love",
            "Luther Vandross",
            0,
            MediaKind::Album,
        ),
        item_kind_full(
            "spotify:artist:lv",
            "Luther Vandross",
            "Artist",
            0,
            MediaKind::Artist,
        ),
    ];
    app.marked_uris.insert("spotify:track:t1".to_string());
    app.selected = 1;
    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    println!(
        "\n--- 08-library — library rows with marker + duration + 2-line layout ---\n{}\n--- end ---\n",
        body.join("\n")
    );
}

#[test]
fn library_album_selection_renders_artwork_preview() {
    let mut app = test_app();
    app.screen = Screen::Library;
    let mut album = item_kind_full(
        "spotify:album:a1",
        "Forever, for Always, for Love",
        "Luther Vandross",
        0,
        MediaKind::Album,
    );
    album.image_url = Some("https://example.test/album.jpg".to_string());
    app.library_items = vec![
        item_kind_full(
            "spotify:track:t1",
            "Never Too Much",
            "Luther Vandross",
            248_000,
            MediaKind::Track,
        ),
        album,
    ];
    app.selected = 1;

    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let rendered = lines[body_start..body_end].join("\n");

    assert!(rendered.contains("Artwork"));
    assert!(rendered.contains("Forever, for Always"));
    assert!(rendered.contains("cover from provider"));
}

fn item_kind_full(
    uri: &str,
    name: &str,
    artist: &str,
    duration_ms: u64,
    kind: MediaKind,
) -> MediaItem {
    let mut m = item_kind(uri, name, kind);
    m.subtitle = artist.to_string();
    m.duration_ms = duration_ms;
    m
}

#[test]
fn snapshot_07_search_groups() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_query = "luther".to_string();
    app.search_results = vec![
        item_kind("spotify:track:nev", "Never Too Much", MediaKind::Track),
        item_kind(
            "spotify:track:hav",
            "Have You Ever Loved Somebody",
            MediaKind::Track,
        ),
        item_kind(
            "spotify:track:hou",
            "A House Is Not a Home",
            MediaKind::Track,
        ),
        item_kind("spotify:artist:lv", "Luther Vandross", MediaKind::Artist),
        item_kind(
            "spotify:album:nev-album",
            "Never Too Much",
            MediaKind::Album,
        ),
        item_kind(
            "spotify:album:gif",
            "The Night I Fell in Love",
            MediaKind::Album,
        ),
        item_kind(
            "spotify:playlist:smooth",
            "Smooth Soul",
            MediaKind::Playlist,
        ),
        item_kind("spotify:show:soul-pod", "Soul Stories", MediaKind::Show),
        item_kind(
            "spotify:episode:soul-ep",
            "Episode 7: Luther",
            MediaKind::Episode,
        ),
    ];
    app.selected = 3; // points to the artist

    let lines = render_lines(&mut app, 140, 32);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    println!(
        "\n--- 07-search-groups — focused on Artists card ---\n{}\n--- end ---\n",
        body.join("\n")
    );
    let joined = body.join(" ");
    assert!(joined.contains("Tracks"), "Tracks card missing");
    assert!(joined.contains("Artists"), "Artists card missing");
    assert!(
        joined.contains("Luther Vandross"),
        "Luther Vandross row missing"
    );
}

#[test]
fn search_keeps_selected_titles_and_artists_readable_at_small_widths() {
    for (width, height) in [(40, 24), (60, 24), (80, 24), (140, 32)] {
        let mut app = test_app();
        app.screen = Screen::Search;
        app.search_results = vec![
            item_kind_full(
                "spotify:track:one",
                "Have You Ever Loved Somebody",
                "Freddie Jackson",
                240_000,
                MediaKind::Track,
            ),
            item_kind("spotify:artist:one", "Artist One", MediaKind::Artist),
            item_kind("spotify:album:one", "Album One", MediaKind::Album),
            item_kind("spotify:playlist:one", "Playlist One", MediaKind::Playlist),
            item_kind("spotify:show:one", "Show One", MediaKind::Show),
            item_kind("spotify:episode:one", "Episode One", MediaKind::Episode),
        ];
        app.search_results[0].album =
            Some("An album title that should not displace the artist".to_string());
        let lines = render_lines(&mut app, width, height);
        let rendered = lines.join("\n");
        assert!(
            rendered.contains("Have You Ever Loved Somebody"),
            "title clipped at {width} columns: {rendered}"
        );
        assert!(
            rendered.contains("Freddie Jackson"),
            "artist clipped at {width} columns: {rendered}"
        );
        assert!(rendered.contains("Tab types"));
        assert!(
            !rendered.contains("Playlist One"),
            "inactive types must not compete for list width"
        );
        println!("\nSearch at {width} columns\n{rendered}");
    }
}

#[test]
fn search_rows_preserve_cjk_artists_and_combining_graphemes() {
    let app = test_app();
    let mut track = item_kind_full(
        "spotify:track:hikari",
        "光 – Cafe\u{301} au lait / 明日の歌",
        "宇多田ヒカル",
        240_000,
        MediaKind::Track,
    );
    track.album = Some("初恋 – Cafe\u{301} au lait / 宇多田ヒカル".to_string());
    let tracks = [track];
    let mut terminal = Terminal::new(TestBackend::new(32, 2)).expect("terminal");
    terminal
        .draw(|frame| {
            let area = frame.area();
            render_media_rows(frame, &app, &tracks, 0, area, None, None);
        })
        .expect("render search row");
    let buffer = terminal.backend().buffer();
    for (index, symbol) in ["宇", "多", "田", "ヒ", "カ", "ル"].iter().enumerate() {
        assert_eq!(buffer[(3 + index as u16 * 2, 1)].symbol(), *symbol);
    }
    assert_eq!(
        buffer[(17, 1)].symbol(),
        "初",
        "album follows the complete artist"
    );
    assert_eq!(
        buffer[(27, 1)].symbol(),
        "e\u{301}",
        "the combining mark stays attached"
    );
    assert_eq!(buffer[(28, 1)].symbol(), "…");
    for y in 0..2 {
        assert_eq!(
            buffer[(30, y)].symbol(),
            " ",
            "text must keep its right margin"
        );
        assert_eq!(buffer[(31, y)].symbol(), " ");
    }
}

#[test]
fn media_row_truncation_uses_cells_and_never_splits_graphemes() {
    assert_eq!(truncate_media_row("宇多田", 0), "");
    assert_eq!(truncate_media_row("宇多田", 1), "…");
    assert_eq!(truncate_media_row("宇多田", 3), "宇…");
    assert_eq!(truncate_media_row("e\u{301}xy", 2), "e\u{301}…");
    assert_eq!(truncate_media_row("e\u{301}xy", 3), "e\u{301}xy");
}

#[test]
fn snapshot_06_player_body() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.player_large = true;
    app.viz_enabled = true;
    app.playback.item = Some(item("spotify:track:doves", "Doves in the Wind"));
    app.playback.is_playing = true;
    app.playback.shuffle = true;
    app.playback.repeat = RepeatMode::Context;
    app.playback.device = Some(Device {
        id: Some("d1".to_string()),
        name: "Living Room".to_string(),
        kind: "Speaker".to_string(),
        is_active: true,
        is_restricted: false,
        supports_volume: true,
        volume_percent: Some(60),
    });
    app.queue.session_active = true;
    app.queue.items = vec![
        item("spotify:track:next1", "Sweet Thing"),
        item("spotify:track:next2", "Never Too Much"),
        item("spotify:track:next3", "A House Is Not a Home"),
    ];
    app.spectrum_bands = [
        0.2, 0.5, 0.9, 0.7, 0.3, 0.8, 0.6, 0.4, 0.5, 0.85, 0.65, 0.45,
    ];

    let lines = render_lines(&mut app, 140, 40);
    // Player body sits between the tabs and the bottom player chrome.
    let body_start = 4; // approx after tabs+banner
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = &lines[body_start..body_end];
    println!(
        "\n--- 06-player-body — body region at 140x40 ---\n{}\n--- end ---\n",
        body.join("\n")
    );
    assert!(
        body.iter().any(|l| l.contains("Sweet Thing")),
        "queue rows should be in the body"
    );
}

#[test]
fn player_body_renders_queue_without_library_or_podcast_feeds() {
    let mut app = test_app();
    app.screen = Screen::Player;
    app.player_large = true;
    app.library_items = vec![
        item("spotify:track:first", "First Saved Track"),
        item_kind("spotify:show:show", "Saved Show", MediaKind::Show),
        item_kind(
            "spotify:episode:episode",
            "Saved Episode",
            MediaKind::Episode,
        ),
    ];
    app.queue.session_active = true;
    app.queue.items = vec![item("spotify:track:next", "Next Queue Track")];

    let lines = render_lines(&mut app, 140, 40);
    let body_start = 4;
    let body_end = lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize);
    let body = lines[body_start..body_end].join("\n");
    let joined = lines.join("\n");

    assert!(joined.contains("Home"), "home tab missing: {joined}");
    assert!(
        !body.contains("First Saved Track"),
        "saved feed leaked: {body}"
    );
    assert!(!body.contains("Saved Show"), "podcast feed leaked: {body}");
    assert!(
        !body.contains("Saved Episode"),
        "episode feed leaked: {body}"
    );
    assert!(
        body.contains("Next Queue Track"),
        "queue panel missing live queue item: {body}"
    );
}

#[test]
fn snapshot_03_transport_chips() {
    let mut app = test_app();
    app.screen = Screen::Library;
    app.playback.item = Some(item("spotify:track:now", "Doves in the Wind"));
    app.playback.is_playing = true;
    app.playback.shuffle = true;
    app.playback.repeat = RepeatMode::Context;
    app.playback.device = Some(Device {
        id: Some("d1".to_string()),
        name: "Living Room".to_string(),
        kind: "Speaker".to_string(),
        is_active: true,
        is_restricted: false,
        supports_volume: true,
        volume_percent: Some(72),
    });

    let lines = render_lines(&mut app, 140, 32);
    // Player chrome is the bottom PLAYER_HEIGHT rows.
    let player_rows = &lines[lines.len() - (PLAYER_HEIGHT as usize + STATUS_HEIGHT as usize)
        ..lines.len() - STATUS_HEIGHT as usize];
    println!(
        "\n--- 03-transport — player chrome (PLAYER_HEIGHT={}) at 140 cols ---\n{}\n--- end ---\n",
        PLAYER_HEIGHT,
        player_rows.join("\n")
    );
    // Visual sanity: chip glyphs visible, volume bar present.
    let joined = player_rows.join(" ");
    assert!(joined.contains('⏸'), "play/pause glyph missing");
    assert!(joined.contains('⏭'), "next glyph missing");
    assert!(joined.contains('⏮'), "prev glyph missing");
    assert!(
        joined.contains('█') || joined.contains('▰'),
        "volume bar missing"
    );
}

#[test]
fn snapshot_02_hint_bar_after_revamp() {
    // Print the bottom 4 rows of the TUI at 140 cols so we can
    // verify visually that the hint bar uses chip-styled keys and
    // is never displaced by toast/banner/pending text.
    let mut app = test_app();
    app.screen = Screen::Search;
    app.search_results = vec![item("spotify:track:wonder", "Wonderwall")];

    let lines_no_toast = render_lines(&mut app, 140, 32);
    let bottom_no_toast = &lines_no_toast[lines_no_toast.len() - 4..];

    app.toast = Some(crate::app::Toast::success("Liked Wonderwall"));
    let lines_toast = render_lines(&mut app, 140, 32);
    let bottom_toast = &lines_toast[lines_toast.len() - 4..];

    println!(
        "\n--- 02-hint-bar (no toast) — bottom 4 rows of 140-wide TUI ---\n{}\n--- end ---\n",
        bottom_no_toast.join("\n")
    );
    println!(
        "\n--- 02-hint-bar (with toast) — toast on its own row, hints still rendered below ---\n{}\n--- end ---\n",
        bottom_toast.join("\n")
    );

    // The hint row must contain shortcut copy in BOTH cases so a
    // toast never hides discoverability.
    assert!(
        bottom_no_toast.iter().any(|l| l.contains('·')),
        "hint row missing without toast"
    );
    assert!(
        bottom_toast.iter().any(|l| l.contains('·')),
        "hint row missing when toast is visible"
    );
}

#[test]
fn failed_toast_uses_error_glyph_and_danger_color() {
    let mut app = test_app();
    app.toast = Some(crate::app::Toast::error("Failed: rate limited"));
    let backend = TestBackend::new(100, 32);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &mut app))
        .expect("draw");
    let buffer = terminal.backend().buffer();

    let error_cell = buffer
        .content()
        .iter()
        .find(|cell| cell.symbol() == "✗")
        .expect("failed toast should render an error glyph");
    assert_eq!(error_cell.bg, danger());
    assert!(buffer.content().iter().all(|cell| cell.symbol() != "✓"));
}

#[test]
fn successful_toast_uses_success_glyph_and_color() {
    let mut app = test_app();
    app.toast = Some(crate::app::Toast::success("Liked Wonderwall"));
    let backend = TestBackend::new(100, 32);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &mut app))
        .expect("draw");
    let buffer = terminal.backend().buffer();

    let success_cell = buffer
        .content()
        .iter()
        .find(|cell| cell.symbol() == "✓")
        .expect("successful toast should render a success glyph");
    assert_eq!(success_cell.bg, success());
    assert!(buffer.content().iter().all(|cell| cell.symbol() != "✗"));
}

#[test]
fn hint_bar_in_status_row_renders_chip_styled_shortcuts_for_current_screen() {
    // Status bar always carries a dedicated hint row. The chip
    // format is `[key] [label] · [key] [label] · …` so the user
    // can scan the next action without parsing colons.
    let mut app = test_app();
    app.screen = Screen::Library;
    app.library_items = vec![item("spotify:track:one", "One")];

    let lines = render_lines(&mut app, 140, 32);
    let status_rows = &lines[lines.len().saturating_sub(STATUS_HEIGHT as usize)..];
    let joined = status_rows.join("\n");

    // The hint row is delimited by `·` between shortcuts. At least
    // two shortcuts visible → at least one separator.
    assert!(
        joined.contains('·'),
        "hint bar should separate shortcuts with `·`, got rows: {status_rows:?}"
    );
    // And the row should reference at least one known global
    // shortcut's label (Play / Queue / Mark / Filter / Like) so
    // the user actually sees actionable copy.
    let has_known_action = ["Play", "Queue", "Mark", "Filter", "Like"]
        .iter()
        .any(|label| joined.contains(label));
    assert!(
        has_known_action,
        "hint bar should label a known action, got rows: {status_rows:?}"
    );
}

#[test]
fn empty_library_and_diagnostics_do_not_tell_user_to_manual_sync() {
    let mut app = test_app();
    app.screen = Screen::Library;
    let library = render_lines(&mut app, 120, 32).join("\n");
    // Daemon owns the sync now — the empty-state copy explains
    // that and tells the user they can just wait.
    assert!(
        library.contains("syncs this in the background")
            || library.contains("Fetching your library"),
        "library empty state should explain auto-sync, got: {}",
        &library[..library.len().min(400)]
    );
    assert!(!library.contains("Run spotuify sync library"));
    assert!(!library.contains("Press u to force"));

    app.fullscreen_panel = Some(FullscreenPanel::Diagnostics);
    let diagnostics = render_lines(&mut app, 120, 32).join("\n");
    assert!(diagnostics.contains("Loading doctor"));
    assert!(!diagnostics.contains("Press u to fetch"));
}

#[test]
fn fullscreen_queue_overlay_uses_queue_items_from_any_screen() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    app.queue.session_active = true;
    app.queue.items = vec![item("spotify:track:first", "First Up")];

    let output = render_lines(&mut app, 120, 32).join("\n");

    assert!(output.contains("Queue Fullscreen"));
    assert!(output.contains("First Up"));
    assert!(output.contains("F/Esc close"));
}

#[test]
fn queue_overlay_preserves_duplicate_queue_rows() {
    let mut app = test_app();
    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    app.queue.session_active = true;
    app.queue.items = vec![
        item("spotify:track:same", "Same Up"),
        item("spotify:track:same", "Same Up"),
    ];

    let output = render_lines(&mut app, 120, 32).join("\n");

    assert_eq!(
        output.matches("Same Up").count(),
        2,
        "queue overlay should render one row per queued occurrence: {output}"
    );
}

#[test]
fn fullscreen_queue_overlay_preserves_duplicate_queue_rows() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    app.queue.session_active = true;
    app.queue.items = vec![
        item("spotify:track:same", "Same Up"),
        item("spotify:track:same", "Same Up"),
    ];

    let output = render_lines(&mut app, 120, 32).join("\n");

    assert_eq!(
        output.matches("Same Up").count(),
        2,
        "fullscreen queue should render one row per queued occurrence: {output}"
    );
}

#[test]
fn fullscreen_queue_overlay_hides_cached_items_without_active_session() {
    let mut app = test_app();
    app.screen = Screen::Search;
    app.fullscreen_panel = Some(FullscreenPanel::Queue);
    app.queue.session_active = false;
    app.queue.items = vec![item("spotify:track:first", "First Up")];

    let output = render_lines(&mut app, 120, 32).join("\n");

    assert!(output.contains("Queue Fullscreen"));
    assert!(output.contains("No active playback session."));
    assert!(!output.contains("First Up"));
}
