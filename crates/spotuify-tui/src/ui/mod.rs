use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;
use ratatui_image::StatefulImage;

use crate::app::{
    App, ArtworkSubject, BannerState, FullscreenPanel, RightRailMode, Screen, ToastKind,
};
// top_hints is referenced via crate path inside render_hint_bar.
use crate::now_playing::{NowPlayingView, PlaybackDisplayState};
use crate::widgets::viz::{VizViewport, VizWidget};
use spotuify_core::{active_lyric_line_index, MediaItem, MediaKind, Playlist, RepeatMode};

use crate::widgets::style::{
    accent, accent_foreground, bg, border, border_strong, chip_bg, chip_fg, contrast_fg,
    cover_accent, danger, kind_album, kind_artist, kind_podcast, now_playing_rail,
    panel_background, progress_filled, progress_unfilled, soft_accent, success, surface, text,
    text_muted, warn,
};
use crate::widgets::terminal::{
    banner_glyph, device_kind_glyph, speaker_glyph, speaker_glyph_width, spinner_frame, volume_bar,
    BannerGlyph, SpeakerLevel,
};
pub const PLAYER_HEIGHT: u16 = 10;
pub const STATUS_HEIGHT: u16 = 3;

/// The root body/player/status split. Shared with the mouse geometry
/// in `app.rs`: below ~25 rows the solver shrinks the chrome, and
/// hit-test helpers that assumed "player is always the bottom
/// PLAYER_HEIGHT rows" drifted from what was drawn.
pub fn root_chrome_layout(area: Rect) -> std::rc::Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(12),
            Constraint::Length(PLAYER_HEIGHT),
            Constraint::Length(STATUS_HEIGHT),
        ])
        .split(area)
}

/// Carve a 1-row breathing space off the top of a pane's content
/// area so the first list item never butts directly against the
/// pane's title-bearing top border. No-op for panes shorter than 2
/// rows.
fn pad_pane_top(area: Rect) -> Rect {
    if area.height < 2 {
        return area;
    }
    Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height - 1,
    }
}

pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    // Publish the album-adaptive palette for this frame; `accent()` /
    // `soft_accent()` / `accent_foreground()` and the style helpers all
    // read it, so every accent surface follows the cover art together.
    crate::widgets::style::set_active_palette(app.palette);
    // …and the user's theme, which every `tokens::*` accessor resolves
    // through. Set before the first token read so no widget can paint a
    // frame half in the old palette.
    crate::widgets::style::set_active_theme(&app.theme);
    // Fresh click-target registry for this frame; renderers re-register
    // exactly what they draw.
    app.hit_map.borrow_mut().clear();
    let area = frame.area();
    frame.render_widget(Block::default().style(Style::default().bg(bg())), area);

    let root = root_chrome_layout(area);

    render_body(frame, app, root[0]);
    render_now_playing(frame, app, root[1]);
    render_status(frame, app, root[2]);
    // The fullscreen panel replaces the page body, so it paints before the
    // overlay stack. Painting it after would hide any modal opened on top of
    // it while that modal still owned the keyboard.
    if app.fullscreen_panel.is_some() {
        render_fullscreen_panel(frame, area, app);
    }
    if app.command_palette.visible {
        render_command_palette(frame, area, app);
    }
    if app.playlist_picker.is_some() {
        render_playlist_picker(frame, area, app);
    }
    if app.device_picker.is_some() {
        render_device_picker(frame, area, app);
    }
    if app.viz_style_picker.is_some() {
        render_viz_style_picker(frame, area, app);
    }
    if app.theme_picker.is_some() {
        render_theme_picker(frame, area, app);
    }
    if app.audio_output_picker.is_some() {
        render_audio_output_picker(frame, area, app);
    }
    if app.reminder_picker.is_some() {
        render_reminder_picker(frame, area, app);
    }
    if app.bookmark_note.is_some() {
        render_bookmark_note(frame, area, app);
    }
    if app.artist_view.is_some() {
        render_artist_view(frame, area, app);
    }
    if app.show_help {
        render_help(frame, area, app);
    }
    // Above help (which `handle_key` checks after the EQ overlay) and below
    // the three modals that can appear on top of it without a keystroke:
    // an error, the auth-revoked login modal, and a confirm. Input routes to
    // those first, so they have to paint over the overlay too.
    if app.eq_overlay.is_some() {
        render_eq_overlay(frame, area, app);
    }
    if app.error.is_some() {
        render_error_modal(frame, area, app);
    }
    // Auth re-login modal sits between error and confirm — it's a
    // blocker (you can't usefully play anything without auth) but it
    // shouldn't paint *over* an error modal that the user hasn't
    // dismissed yet.
    if app.login_modal.is_some() {
        render_login_modal(frame, area, app);
    }
    // Phase 13 (P13-L) — destructive-action confirmation popup. Drawn
    // after every other overlay so it's always on top.
    if app.confirm_modal.is_some() {
        render_confirm_modal(frame, area, app);
    }
}

fn render_artist_view(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::app::{ArtistViewSide, TopTracksState, ARTIST_ALBUM_GROUPS};
    use crate::widgets::style::{card_block, focused_card_block};
    let Some(view) = app.artist_view.as_ref() else {
        return;
    };
    let modal_area = centered_rect(88, 80, area);
    frame.render_widget(Clear, modal_area);
    let follow_hint = if view.is_followed == Some(true) {
        "Following ✓ · F unfollow"
    } else {
        "F follow"
    };
    let outer = focused_card_block(&format!(
        "Artist · {}  ·  {}  ·  Tab switch pane  ·  Enter play  ·  e queue  ·  L library/all  ·  Esc close",
        view.artist_name, follow_hint
    ));
    let inner = outer.inner(modal_area);
    frame.render_widget(outer, modal_area);

    // Drop a 1-row gap below the modal's title bar so the Albums /
    // Tracks pane titles don't share a line with the outer title.
    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner)[1];

    // Popular sits above the discography, as on Spotify's artist page. It
    // takes one row per track plus its frame, capped so the albums keep at
    // least half the height; providers without top tracks skip it.
    let body = if view.top_tracks_state == TopTracksState::Unsupported {
        body
    } else {
        let wanted = view.top_tracks.len().max(1) as u16 + 3;
        let height = wanted.min(body.height / 2).max(4);
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(height),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(body);
        render_artist_popular(frame, rows[0], app, view);
        rows[2]
    };

    // Two columns side-by-side with a 1-col gap between them so Albums
    // and Tracks panes don't share borders / feel mooshed together.
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(body);
    let albums_col = columns[0];
    let tracks_col = columns[2];

    // ===== Albums (left) =====
    let albums_focused = view.focus == ArtistViewSide::Albums;
    let albums_title = if view.library_only {
        format!("Albums  Library · {}", view.in_library_count())
    } else {
        format!(
            "Albums  All · {}  ({} in library)",
            view.albums.len(),
            view.in_library_count()
        )
    };
    let albums_block = if albums_focused {
        focused_card_block(&albums_title)
    } else {
        card_block(&albums_title)
    };
    let albums_inner = pad_pane_top(albums_block.inner(albums_col));
    frame.render_widget(albums_block, albums_col);
    if view.loading_albums {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {spinner} "),
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ),
                Span::styled("Loading albums…", Style::default().fg(text())),
            ]))
            .style(Style::default().bg(surface())),
            albums_inner,
        );
    } else if view.visible_albums().is_empty() {
        let message = if view.library_only {
            "No saved albums for this artist. Press L to see all releases."
        } else {
            "No albums released by this artist."
        };
        frame.render_widget(
            Paragraph::new(Span::styled(message, Style::default().fg(text_muted())))
                .style(Style::default().bg(surface())),
            albums_inner,
        );
    } else {
        let visible = view.visible_albums();
        let selected = view.album_selected.min(visible.len() - 1);
        // Flatten into section header + album rows; remember which flat row
        // the selected album maps to so the highlight lands on it (headers
        // are rendered but never highlighted).
        let mut rows: Vec<ListItem<'_>> =
            Vec::with_capacity(visible.len() + ARTIST_ALBUM_GROUPS.len());
        let mut selected_row = 0usize;
        let mut current_group: Option<&str> = None;
        let mut started = false;
        for (idx, album) in visible.iter().enumerate() {
            let group = album.album_group.as_ref().map(|group| group.as_str());
            if !started || group != current_group {
                let label = ARTIST_ALBUM_GROUPS
                    .iter()
                    .find(|(key, _)| Some(*key) == group)
                    .map_or("Other", |(_, label)| *label);
                rows.push(ListItem::new(Line::from(Span::styled(
                    label.to_string(),
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ))));
                current_group = group;
                started = true;
            }
            if idx == selected {
                selected_row = rows.len();
            }
            let heart = if album.in_library == Some(true) {
                Span::styled("♥ ", Style::default().fg(accent()))
            } else {
                Span::raw("")
            };
            rows.push(ListItem::new(vec![
                Line::from(vec![
                    Span::styled("💿  ", Style::default().fg(accent())),
                    heart,
                    Span::styled(
                        album.name.clone(),
                        Style::default().fg(text()).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::raw("    "),
                    Span::styled(context_suffix(album), Style::default().fg(text_muted())),
                ]),
            ]));
        }
        let list = List::new(rows)
            .highlight_style(
                Style::default()
                    .fg(accent_foreground())
                    .bg(accent())
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▌")
            .style(Style::default().bg(surface()));
        let mut state = ListState::default();
        state.select(Some(selected_row));
        frame.render_stateful_widget(list, albums_inner, &mut state);
    }

    // ===== Tracks (right) =====
    let tracks_focused = view.focus == ArtistViewSide::Tracks;
    let visible_albums = view.visible_albums();
    let focused_album_name = visible_albums
        .get(view.album_selected)
        .map_or("—", |a| a.name.as_str());
    let tracks_title = format!(
        "Tracks  {}  ·  {}",
        view.album_tracks.len(),
        focused_album_name
    );
    let tracks_block = if tracks_focused {
        focused_card_block(&tracks_title)
    } else {
        card_block(&tracks_title)
    };
    let tracks_inner = pad_pane_top(tracks_block.inner(tracks_col));
    frame.render_widget(tracks_block, tracks_col);
    if view.loading_tracks {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {spinner} "),
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ),
                Span::styled("Loading tracks…", Style::default().fg(text())),
            ]))
            .style(Style::default().bg(surface())),
            tracks_inner,
        );
    } else if view.album_tracks.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No tracks for this album.",
                Style::default().fg(text_muted()),
            ))
            .style(Style::default().bg(surface())),
            tracks_inner,
        );
    } else {
        let rows: Vec<ListItem<'_>> = view
            .album_tracks
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let duration = if t.duration_ms > 0 {
                    fmt_ms(t.duration_ms)
                } else {
                    String::new()
                };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!(" {:>2}. ", idx + 1),
                        Style::default().fg(text_muted()),
                    ),
                    Span::styled(
                        t.name.clone(),
                        Style::default().fg(text()).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {duration}"), Style::default().fg(text_muted())),
                ]))
            })
            .collect();
        let list = List::new(rows)
            .highlight_style(
                Style::default()
                    .fg(accent_foreground())
                    .bg(accent())
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▌")
            .style(Style::default().bg(surface()));
        let mut state = ListState::default();
        state.select(if view.album_tracks.is_empty() {
            None
        } else {
            Some(view.track_selected.min(view.album_tracks.len() - 1))
        });
        frame.render_stateful_widget(list, tracks_inner, &mut state);
    }

    if let Some(err) = &view.error {
        let err_area = Rect {
            x: inner.x,
            y: inner.y + inner.height.saturating_sub(2),
            width: inner.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                err.clone(),
                Style::default().fg(danger()).add_modifier(Modifier::BOLD),
            )))
            .style(Style::default().bg(surface())),
            err_area,
        );
    }
}

/// The artist's popular tracks: numbered, with album and length, in the same
/// list style as the album tracks pane.
fn render_artist_popular(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &crate::app::ArtistViewState,
) {
    use crate::app::{ArtistViewSide, TopTracksState};
    use crate::widgets::style::{card_block, focused_card_block};

    let title = if view.top_tracks.is_empty() {
        "Popular".to_string()
    } else {
        // Spotify's rule for the order, short enough for a pane title.
        format!(
            "Popular  {} · streams in your country, recent weigh more",
            view.top_tracks.len()
        )
    };
    let block = if view.focus == ArtistViewSide::Popular {
        focused_card_block(&title)
    } else {
        card_block(&title)
    };
    let inner = pad_pane_top(block.inner(area));
    frame.render_widget(block, area);

    let quiet = |message: &str| {
        Paragraph::new(Span::styled(
            message.to_string(),
            Style::default().fg(text_muted()),
        ))
        .style(Style::default().bg(surface()))
    };
    match &view.top_tracks_state {
        TopTracksState::Unsupported => {}
        TopTracksState::Loading => {
            let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        format!(" {spinner} "),
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("Loading popular tracks…", Style::default().fg(text())),
                ]))
                .style(Style::default().bg(surface())),
                inner,
            );
        }
        // Quiet on purpose: the discography below still works.
        TopTracksState::Failed(_) => {
            frame.render_widget(quiet("Popular tracks aren't available right now."), inner);
        }
        TopTracksState::Loaded if view.top_tracks.is_empty() => {
            frame.render_widget(quiet("No popular tracks for this artist."), inner);
        }
        TopTracksState::Loaded => {
            let rows: Vec<ListItem<'_>> = view
                .top_tracks
                .iter()
                .enumerate()
                .map(|(idx, track)| {
                    let duration = if track.duration_ms > 0 {
                        fmt_ms(track.duration_ms)
                    } else {
                        String::new()
                    };
                    let album = track.album.as_deref().unwrap_or_default();
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!(" {:>2}. ", idx + 1),
                            Style::default().fg(text_muted()),
                        ),
                        Span::styled(
                            track.name.clone(),
                            Style::default().fg(text()).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            if album.is_empty() {
                                String::new()
                            } else {
                                format!("  ·  {album}")
                            },
                            Style::default().fg(text_muted()),
                        ),
                        Span::styled(format!("  {duration}"), Style::default().fg(text_muted())),
                    ]))
                })
                .collect();
            let list = List::new(rows)
                .highlight_style(
                    Style::default()
                        .fg(accent_foreground())
                        .bg(accent())
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▌")
                .style(Style::default().bg(surface()));
            let mut state = ListState::default();
            // Only highlight while focused, so the pane doesn't read as a
            // second current selection next to the album tracks.
            if view.focus == ArtistViewSide::Popular {
                state.select(Some(view.top_selected.min(view.top_tracks.len() - 1)));
            }
            frame.render_stateful_widget(list, inner, &mut state);
        }
    }
}

/// Render the interactive re-authentication modal. Visual treatment
/// uses the adaptive accent border (action / opportunity) rather than `danger()`
/// of `render_confirm_modal` (danger) — re-login is recovery, not
/// destruction.
fn render_login_modal(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::app::LoginPhase;
    use crate::widgets::style::{button_chip, ButtonRole};
    let Some(modal) = app.login_modal.as_ref() else {
        return;
    };
    let area = centered_rect(60, 30, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(accent()).add_modifier(Modifier::BOLD))
        .title(Span::styled(
            format!(
                " {}  Provider re-authentication ",
                banner_glyph(BannerGlyph::Lock)
            ),
            Style::default()
                .fg(accent_foreground())
                .bg(accent())
                .add_modifier(Modifier::BOLD),
        ));

    let (body, footer): (Vec<Line<'_>>, Line<'_>) = match &modal.phase {
        LoginPhase::AwaitingConfirm => (
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Your provider session has expired.",
                    Style::default().fg(text()),
                )),
                Line::from(Span::styled(
                    "Press Enter to open your browser and re-authenticate.",
                    Style::default().fg(text_muted()),
                )),
                Line::from(""),
            ],
            Line::from(vec![
                Span::raw("  "),
                button_chip("Enter · re-auth", ButtonRole::Affirm),
                Span::raw("   "),
                button_chip("Esc · dismiss", ButtonRole::Cancel),
            ]),
        ),
        LoginPhase::InProgress => {
            use spotuify_protocol::AuthSessionState;
            let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
            let body_lines: Vec<Line<'_>> = match modal.session.as_ref().map(|s| &s.state) {
                Some(AuthSessionState::Starting) | None => vec![
                    Line::from(""),
                    Line::from(vec![
                        Span::styled(
                            format!(" {spinner} "),
                            Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            "Opening browser — complete login there.",
                            Style::default().fg(text()),
                        ),
                    ]),
                    Line::from(Span::styled(
                        "This window will update automatically.",
                        Style::default().fg(text_muted()),
                    )),
                    Line::from(""),
                ],
                Some(
                    AuthSessionState::AwaitingUser {
                        authorization_url,
                        browser_error,
                        ..
                    }
                    | AuthSessionState::Waiting {
                        authorization_url,
                        browser_error,
                        ..
                    },
                ) => {
                    let status = browser_error.as_ref().map_or_else(
                        || "Finish sign-in in your browser.".to_string(),
                        |error| format!("Couldn't open the browser automatically ({error})."),
                    );
                    vec![
                        Line::from(""),
                        Line::from(vec![
                            Span::styled(
                                format!(" {spinner} "),
                                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(status, Style::default().fg(text())),
                        ]),
                        Line::from(Span::styled(
                            "Authorization URL:",
                            Style::default().fg(text_muted()),
                        )),
                        Line::from(Span::styled(
                            authorization_url.clone(),
                            Style::default().fg(accent()),
                        )),
                        Line::from(""),
                    ]
                }
                Some(AuthSessionState::Authorized) => vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "✓  Provider auth saved.",
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                ],
                Some(AuthSessionState::Failed { message }) => vec![
                    Line::from(""),
                    Line::from(Span::styled(message.clone(), Style::default().fg(warn()))),
                    Line::from(""),
                ],
                Some(AuthSessionState::Cancelled) => vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "Authentication cancelled.",
                        Style::default().fg(text_muted()),
                    )),
                    Line::from(""),
                ],
            };
            (
                body_lines,
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        "Esc · cancel authentication",
                        Style::default().fg(text_muted()),
                    ),
                ]),
            )
        }
        LoginPhase::Cancelling => (
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Cancelling — waiting for the daemon's final auth state.",
                    Style::default().fg(text()),
                )),
                Line::from(Span::styled(
                    "If credential commit already started, it will finish safely.",
                    Style::default().fg(text_muted()),
                )),
                Line::from(""),
            ],
            Line::from(Span::styled(
                "  Please wait…",
                Style::default().fg(text_muted()),
            )),
        ),
        LoginPhase::Failed(message) => (
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Login failed:",
                    Style::default().fg(danger()).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(message.clone(), Style::default().fg(text()))),
                Line::from(""),
            ],
            Line::from(vec![
                Span::raw("  "),
                button_chip("Enter · retry", ButtonRole::Affirm),
                Span::raw("   "),
                button_chip("Esc · dismiss", ButtonRole::Cancel),
            ]),
        ),
    };

    let mut lines = body;
    lines.push(footer);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .style(Style::default().bg(surface())),
        area,
    );
}

/// Relative time label like "in 2h" / "3d ago" for a reminder/notification.
fn fmt_reminder_when(ms: i64) -> String {
    let now = chrono::Local::now().timestamp_millis();
    let delta = ms - now;
    let mins = delta.abs() / 60_000;
    let label = if mins < 1 {
        "now".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else if mins < 1440 {
        format!("{}h", mins / 60)
    } else {
        format!("{}d", mins / 1440)
    };
    if label == "now" {
        label
    } else if delta >= 0 {
        format!("in {label}")
    } else {
        format!("{label} ago")
    }
}

fn notification_state_span(state: spotuify_core::NotificationState) -> Span<'static> {
    use spotuify_core::NotificationState as S;
    let (text, color) = match state {
        S::Unseen => ("● new", accent()),
        S::Seen => ("seen", text_muted()),
        S::Snoozed => ("snoozed", danger()),
        S::Dismissed => ("dismissed", text_muted()),
        S::Done => ("done", text_muted()),
    };
    Span::styled(text, Style::default().fg(color))
}

/// Notifications screen: Inbox (fired reminders) above, Scheduled reminders
/// below. The combined selection (`app.selected`) indexes inbox first, then
/// scheduled, matching `App::active_len(Notifications)`.
fn render_notifications(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::widgets::style::card_block;
    let highlight = Style::default()
        .fg(accent_foreground())
        .bg(accent())
        .add_modifier(Modifier::BOLD);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    let n_count = app.notifications.len();
    let unseen = app
        .notifications
        .iter()
        .filter(|n| matches!(n.state, spotuify_core::NotificationState::Unseen))
        .count();
    let inbox_block = card_block(&format!(
        "Inbox · {unseen} new  ·  Enter play · s snooze · d dismiss"
    ));
    let inbox_inner = inbox_block.inner(rows[0]);
    frame.render_widget(inbox_block, rows[0]);
    if app.notifications.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  No reminders have fired yet.",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            inbox_inner,
        );
    } else {
        let items: Vec<ListItem<'_>> = app
            .notifications
            .iter()
            .map(|n| {
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(
                            n.name.clone(),
                            Style::default().fg(text()).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw("  "),
                        notification_state_span(n.state),
                    ]),
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled(
                            n.message.clone().unwrap_or_else(|| n.subtitle.clone()),
                            Style::default().fg(text_muted()),
                        ),
                        Span::styled("  ·  ", Style::default().fg(text_muted())),
                        Span::styled(
                            fmt_reminder_when(n.due_at_ms),
                            Style::default().fg(text_muted()),
                        ),
                    ]),
                ])
            })
            .collect();
        let mut state = ListState::default();
        if app.selected < n_count {
            state.select(Some(app.selected));
        }
        frame.render_stateful_widget(
            List::new(items)
                .highlight_style(highlight)
                .highlight_symbol("▌")
                .style(Style::default().bg(surface())),
            inbox_inner,
            &mut state,
        );
    }

    let sched_block = card_block(&format!(
        "Scheduled · {}  ·  Enter play · x cancel",
        app.reminders.len()
    ));
    let sched_inner = sched_block.inner(rows[1]);
    frame.render_widget(sched_block, rows[1]);
    if app.reminders.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  Nothing scheduled. Press R on a track/album/playlist to add one.",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            sched_inner,
        );
    } else {
        let items: Vec<ListItem<'_>> = app
            .reminders
            .iter()
            .map(|r| {
                let mut meta = vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("next {}", fmt_reminder_when(r.next_due_at_ms)),
                        Style::default().fg(text_muted()),
                    ),
                ];
                if r.recurrence.is_recurring() {
                    meta.push(Span::styled(
                        format!("  ·  {}", r.recurrence.label()),
                        Style::default().fg(accent()),
                    ));
                }
                ListItem::new(vec![
                    Line::from(Span::styled(
                        r.name.clone(),
                        Style::default().fg(text()).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(meta),
                ])
            })
            .collect();
        let mut state = ListState::default();
        if app.selected >= n_count {
            state.select(Some(app.selected - n_count));
        }
        frame.render_stateful_widget(
            List::new(items)
                .highlight_style(highlight)
                .highlight_symbol("▌")
                .style(Style::default().bg(surface())),
            sched_inner,
            &mut state,
        );
    }
}

fn render_reminder_picker(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::app::REMINDER_PRESETS;
    use crate::widgets::style::{button_chip, focused_card_block, ButtonRole};
    let Some(picker) = app.reminder_picker.as_ref() else {
        return;
    };
    let area = centered_rect(64, 62, area);
    let block = focused_card_block(&format!("Remind me  ·  {}", picker.label));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let custom_idx = REMINDER_PRESETS.len() - 1;
    let items: Vec<ListItem<'_>> = REMINDER_PRESETS
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let label = if i == custom_idx {
                format!("{label}  [{}]", picker.custom)
            } else {
                (*label).to_string()
            };
            ListItem::new(Line::from(Span::styled(label, Style::default().fg(text()))))
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(picker.preset.min(REMINDER_PRESETS.len() - 1)));
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(
                Style::default()
                    .fg(accent_foreground())
                    .bg(accent())
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▌"),
        body[0],
        &mut state,
    );

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Repeat: ", Style::default().fg(text_muted())),
            Span::styled(
                picker.recurrence.label(),
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            ),
            Span::styled("   (Tab to cycle)", Style::default().fg(text_muted())),
        ]))
        .style(Style::default().bg(surface())),
        body[1],
    );

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            button_chip("Enter set", ButtonRole::Affirm),
            Span::raw("  "),
            button_chip("Tab repeat", ButtonRole::Cancel),
            Span::raw("  "),
            Span::styled("Esc cancel", Style::default().fg(text_muted())),
        ]))
        .style(Style::default().bg(surface())),
        body[2],
    );
}

fn render_confirm_modal(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{button_chip, ButtonRole};
    let Some(modal) = app.confirm_modal.as_ref() else {
        return;
    };
    let area = centered_rect(60, 30, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(danger()).add_modifier(Modifier::BOLD))
        .title(Span::styled(
            format!(" ⚠  {} ", modal.title),
            Style::default()
                .fg(contrast_fg())
                .bg(danger())
                .add_modifier(Modifier::BOLD),
        ));
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            modal.body.clone(),
            Style::default().fg(text()),
        )),
        Line::from(""),
        Line::from(vec![
            Span::raw("  "),
            button_chip("y · yes", ButtonRole::Danger),
            Span::raw("   "),
            button_chip("n · no", ButtonRole::Cancel),
            Span::raw("   "),
            Span::styled("Esc cancel", Style::default().fg(text_muted())),
        ]),
    ];
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .style(Style::default().bg(surface())),
        area,
    );
}

fn render_playlist_picker(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{button_chip, focused_card_block, ButtonRole};
    let Some(picker) = app.playlist_picker.as_ref() else {
        return;
    };
    let area = centered_rect(72, 60, area);
    let playlists = app.filtered_playlists();
    let block = focused_card_block(&format!(
        "Add to playlist  ·  {} item(s)",
        picker.uris.len()
    ));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let body_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let rows: Vec<ListItem<'_>> = if playlists.is_empty() {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        vec![
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!(" {spinner} "),
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ),
                Span::styled("Loading playlists…", Style::default().fg(text())),
            ])),
            ListItem::new(Line::from(Span::styled(
                "    Auto-syncs on first auth. Esc cancels.",
                Style::default().fg(text_muted()),
            ))),
        ]
    } else {
        playlists
            .iter()
            .map(|playlist| {
                let checked = picker.selected_playlist_ids.contains(&playlist.id);
                let bullet = if checked {
                    Span::styled(
                        "●",
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled("○", Style::default().fg(text_muted()))
                };
                ListItem::new(vec![
                    Line::from(vec![
                        bullet,
                        Span::raw("  "),
                        Span::styled(
                            playlist.name.clone(),
                            Style::default().fg(text()).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::from(vec![
                        Span::raw("    "),
                        Span::styled(
                            format!("{} tracks · by {}", playlist.tracks_total, playlist.owner),
                            Style::default().fg(text_muted()),
                        ),
                    ]),
                ])
            })
            .collect()
    };
    let mut state = ListState::default();
    state.select((!playlists.is_empty()).then(|| picker.selected.min(playlists.len() - 1)));
    frame.render_stateful_widget(
        List::new(rows)
            .highlight_style(
                Style::default()
                    .fg(accent_foreground())
                    .bg(accent())
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▌"),
        body_rows[0],
        &mut state,
    );

    // Footer with button chips.
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            button_chip("Space toggle", ButtonRole::Cancel),
            Span::raw("  "),
            button_chip("Enter add", ButtonRole::Affirm),
            Span::raw("  "),
            Span::styled("Esc cancel", Style::default().fg(text_muted())),
        ]))
        .style(Style::default().bg(surface())),
        body_rows[1],
    );
}

/// Rows of live preview inside the style picker: tall enough for the Braille
/// styles to show their shape, short enough to leave the list readable.
const VIZ_PREVIEW_ROWS: u16 = 6;

/// Visualizer picker: every renderer plus the analyzer sources, over a live
/// preview strip so moving the selection shows the style running instead of
/// making the user commit to find out what it looks like.
fn render_viz_style_picker(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::focused_card_block;
    let Some(picker) = app.viz_style_picker.as_ref() else {
        return;
    };
    let rows = app.viz_picker_rows();
    let title = if picker.filter.is_empty() {
        format!("Visualizer  ·  style={}", app.viz_style)
    } else {
        format!("Visualizer  ·  matching `{}`", picker.filter)
    };
    let area = centered_rect(60, 70, area);
    let block = focused_card_block(&title);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(VIZ_PREVIEW_ROWS),
            Constraint::Length(1),
        ])
        .split(inner);

    let items: Vec<ListItem<'_>> = if rows.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            " No matching styles.",
            Style::default().fg(text_muted()),
        )))]
    } else {
        rows.iter()
            .map(|row| {
                ListItem::new(Line::from(vec![
                    Span::styled(format!(" {:<14}", row.label()), Style::default().fg(text())),
                    Span::styled(row.description(), Style::default().fg(text_muted())),
                ]))
            })
            .collect()
    };
    let mut list_state = ListState::default();
    if !rows.is_empty() {
        list_state.select(Some(picker.selected.min(rows.len() - 1)));
    }
    frame.render_stateful_widget(
        List::new(items)
            .style(Style::default().bg(surface()))
            .highlight_style(
                Style::default()
                    .fg(accent_foreground())
                    .bg(accent())
                    .add_modifier(Modifier::BOLD),
            ),
        body[0],
        &mut list_state,
    );

    render_viz(frame, app, body[1], VizViewport::Preview);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " up/down preview   Enter keep   / filter   Esc cancel",
            Style::default().fg(text_muted()),
        )))
        .style(Style::default().bg(surface())),
        body[2],
    );
}

/// Theme picker: the whole list with a colour strip per row, drawn over a
/// screen already repainted in the highlighted theme — the preview *is* the
/// rest of the UI, so there is nothing to mock up inside the modal.
fn render_theme_picker(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::focused_card_block;
    let Some(picker) = app.theme_picker.as_ref() else {
        return;
    };
    let rows = app.theme_picker_rows();
    let title = if picker.filter.is_empty() {
        format!("Theme  ·  {}", app.theme.name)
    } else {
        format!("Theme  ·  matching `{}`", picker.filter)
    };
    let area = centered_rect(56, 70, area);
    let block = focused_card_block(&title);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let items: Vec<ListItem<'_>> = if rows.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            " No matching themes.",
            Style::default().fg(text_muted()),
        )))]
    } else {
        rows.iter()
            .map(|theme| {
                let orphaned = picker.orphaned.as_deref() == Some(theme.name.as_str());
                theme_picker_row(theme, orphaned)
            })
            .collect()
    };
    let mut list_state = ListState::default();
    if !rows.is_empty() {
        list_state.select(Some(picker.selected.min(rows.len() - 1)));
    }
    frame.render_stateful_widget(
        List::new(items)
            .style(Style::default().bg(surface()))
            .highlight_style(Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)),
        body[0],
        &mut list_state,
    );

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " up/down preview   Enter keep   / filter   Esc cancel",
            Style::default().fg(text_muted()),
        )))
        .style(Style::default().bg(surface())),
        body[1],
    );
}

/// One picker row: name, where it came from, and a swatch per colour role.
/// The swatch is the point — names like `kanagawa` say nothing until you
/// see the colours.
fn theme_picker_row(theme: &spotuify_core::ThemeSpec, orphaned: bool) -> ListItem<'static> {
    let mut spans = vec![
        Span::styled(format!(" {:<16}", theme.name), Style::default().fg(text())),
        Span::styled(
            format!(
                "{:<8}",
                if orphaned {
                    "missing"
                } else {
                    theme.source.label()
                }
            ),
            Style::default().fg(if orphaned { warn() } else { text_muted() }),
        ),
    ];
    for (_, value) in theme.columns() {
        let swatch = value.and_then(spotuify_core::hex_rgb);
        // A role the theme does not set (only `bg` can be) reads as a gap,
        // not as a colour the theme does not have.
        match swatch {
            Some([r, g, b]) => spans.push(Span::styled(
                "██",
                Style::default().fg(ratatui::style::Color::Rgb(r, g, b)),
            )),
            None => spans.push(Span::styled("··", Style::default().fg(border_strong()))),
        }
    }
    if orphaned {
        spans.push(Span::styled(
            "  (file removed)",
            Style::default().fg(warn()),
        ));
    }
    ListItem::new(Line::from(spans))
}

fn render_audio_output_picker(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::focused_card_block;
    let Some(picker) = app.audio_output_picker.as_ref() else {
        return;
    };
    let area = centered_rect(60, 50, area);
    let block = focused_card_block(&format!(
        "Audio output  ·  {} device(s)",
        picker.outputs.len()
    ));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let body_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let rows: Vec<ListItem<'_>> = picker
        .outputs
        .iter()
        .map(|name| {
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!(" {}  ", speaker_glyph(SpeakerLevel::High)),
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ),
                Span::styled(name.clone(), Style::default().fg(text())),
            ]))
        })
        .collect();
    let list = List::new(rows)
        .highlight_style(
            Style::default()
                .fg(text())
                .bg(soft_accent())
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌")
        .style(Style::default().bg(surface()));
    let mut state = ListState::default();
    state.select(Some(
        picker.selected.min(picker.outputs.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(list, body_rows[0], &mut state);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "↑/↓ select · Enter apply (restarts player) · Esc cancel",
            Style::default().fg(text_muted()),
        )))
        .style(Style::default().bg(surface())),
        body_rows[1],
    );
}

fn render_device_picker(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{button_chip, focused_card_block, ButtonRole};
    let Some(picker) = app.device_picker.as_ref() else {
        return;
    };
    let area = centered_rect(60, 50, area);
    let unavailable = app.devices_unavailable_reason();
    let devices = if unavailable.is_none() {
        app.filtered_devices()
    } else {
        Vec::new()
    };
    let title = if unavailable.is_some() {
        "Devices  ·  unavailable".to_string()
    } else if app.list_filter_query.is_empty() {
        format!("Devices  ·  {} available", devices.len())
    } else {
        format!(
            "Devices  ·  {} matching `{}`",
            devices.len(),
            app.list_filter_query
        )
    };
    let block = focused_card_block(&title);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let body_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(2)])
        .split(inner);

    if let Some(reason) = unavailable {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {reason}"),
                Style::default().fg(text_muted()),
            )))
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            body_rows[0],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Esc close",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            body_rows[1],
        );
        return;
    }

    let rows: Vec<ListItem<'_>> = if devices.is_empty() && !app.list_filter_query.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            " No matching devices.",
            Style::default().fg(text_muted()),
        )))]
    } else if devices.is_empty() {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        vec![
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!(" {spinner} "),
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ),
                Span::styled("Loading devices…", Style::default().fg(text())),
            ])),
            ListItem::new(Line::from(Span::styled(
                "    Open your provider app on a phone/laptop/speaker to make it visible.",
                Style::default().fg(text_muted()),
            ))),
        ]
    } else {
        devices
            .iter()
            .map(|device| {
                let icon = device_kind_glyph(&device.kind);
                let mut header: Vec<Span<'_>> = vec![
                    Span::styled(
                        format!(" {icon}  "),
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        device.name.clone(),
                        Style::default().fg(text()).add_modifier(Modifier::BOLD),
                    ),
                ];
                if device.is_active {
                    header.push(Span::raw("  "));
                    header.push(Span::styled(
                        "● active",
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    ));
                }
                if device.is_restricted {
                    header.push(Span::raw("  "));
                    header.push(Span::styled(
                        "restricted",
                        Style::default().fg(danger()).add_modifier(Modifier::BOLD),
                    ));
                }
                let volume = if device.supports_volume {
                    format!("vol {}%", device.volume_percent.unwrap_or(0))
                } else {
                    "vol fixed".to_string()
                };
                let detail = Line::from(vec![
                    Span::raw("      "),
                    Span::styled(device.kind.clone(), Style::default().fg(text_muted())),
                    Span::styled("  ·  ", Style::default().fg(text_muted())),
                    Span::styled(volume, Style::default().fg(text_muted())),
                ]);
                ListItem::new(vec![Line::from(header), detail])
            })
            .collect()
    };

    let mut state = ListState::default();
    state.select((!devices.is_empty()).then(|| picker.selected.min(devices.len() - 1)));
    frame.render_stateful_widget(
        List::new(rows)
            .highlight_style(
                Style::default()
                    .fg(accent_foreground())
                    .bg(accent())
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▌"),
        body_rows[0],
        &mut state,
    );

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::raw(" "),
                button_chip("Enter/x transfer", ButtonRole::Affirm),
                Span::raw("  "),
                Span::styled("+/- volume · j/k move", Style::default().fg(text_muted())),
            ]),
            Line::from(Span::styled(
                " Ctrl-f filter · u refresh · O audio output · Esc cancel",
                Style::default().fg(text_muted()),
            )),
        ])
        .style(Style::default().bg(surface())),
        body_rows[1],
    );
}

fn render_fullscreen_panel(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let Some(panel) = app.fullscreen_panel else {
        return;
    };
    // Clear the whole screen, then inset. Clearing only the inset area left
    // the margin showing the player screen underneath — its borders framed
    // the fullscreen panel, most visibly around the visualizer.
    frame.render_widget(Clear, area);
    frame.render_widget(Block::default().style(Style::default().bg(bg())), area);
    let area = area.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    match panel {
        FullscreenPanel::Queue => render_queue_fullscreen(frame, app, area),
        FullscreenPanel::Lyrics => render_lyrics(frame, app, area),
        FullscreenPanel::Diagnostics => render_diagnostics(frame, app, area),
        FullscreenPanel::Visualizer => render_visualizer_fullscreen(frame, app, area),
    }
}

/// The visualizer, filling the terminal. Same renderer as the player panel —
/// only the area changes, so every style scales up for free.
fn render_visualizer_fullscreen(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let title = spectrum_title(app);
    let block = panel_block(&title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if !app.viz_enabled {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Visualizer is off. Press v to enable it, ctrl+v to pick a style.",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }
    render_viz(frame, app, inner, VizViewport::Fullscreen);
}

fn render_queue_fullscreen(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    use crate::widgets::style::card_block;
    use tui_big_text::{BigText, PixelSize};

    // Focus / fullscreen mode = a hero header (giant art on the
    // left, big-text title + gauge in the middle) plus the queue
    // filling the rest of the screen. This is the "show me what's
    // playing, big" view the user gets with F.
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(12), Constraint::Min(1)])
        .split(area);

    // Hero block.
    let hero_block = card_block("Queue Fullscreen  ·  F/Esc close");
    let hero_inner = hero_block.inner(rows[0]);
    frame.render_widget(hero_block, rows[0]);
    let hero_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(20), Constraint::Min(8)])
        .split(hero_inner);

    if let Some(reason) = app.queue_unavailable_reason() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    reason.clone(),
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Queue content is unavailable for the selected provider.",
                    Style::default().fg(accent()),
                )),
            ])
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            hero_cols[1],
        );

        let block = panel_block(" Up Next ");
        let inner = block.inner(rows[1]);
        frame.render_widget(block, rows[1]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                reason,
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            )))
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }

    // Phase 6 — derive the canonical view ONCE so the hero title and
    // gauge are guaranteed to refer to the same track. Pre-Phase-6 this
    // block read title from `queue.currently_playing` while pulling
    // progress from `playback.progress_ms`, producing
    // "Title A / Progress against duration of Track B" mismatches when
    // the queue snapshot was a poll fresher than playback (or vice
    // versa). The view ties them together and surfaces `uri_mismatch`
    // so the rail can show a dim "(queue ahead)" hint elsewhere.
    let view = NowPlayingView::derive(&app.playback, &app.queue, &app.devices);
    if let Some(item) = view.item {
        let initial = item
            .name
            .chars()
            .next()
            .map_or_else(|| "♪".to_string(), |c| c.to_ascii_uppercase().to_string());
        let cover_seed = item.uri.clone();
        let cover_matches =
            view.active_uri.is_some() && view.art_url == app.current_art_url.as_deref();
        // Right side: big-text title + artist + gauge.
        let right_rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(4),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(hero_cols[1]);
        // Bigger big-text (Full size) for focus mode.
        let title_chars_fit = (right_rows[1].width as usize / 4).max(8);
        let title_truncated = if item.name.chars().count() > title_chars_fit {
            let mut s: String = item
                .name
                .chars()
                .take(title_chars_fit.saturating_sub(1))
                .collect();
            s.push('…');
            s
        } else {
            item.name.clone()
        };
        let title = BigText::builder()
            .pixel_size(PixelSize::Full)
            .style(Style::default().fg(text()).add_modifier(Modifier::BOLD))
            .lines(vec![Line::from(title_truncated)])
            .build();
        frame.render_widget(title, right_rows[1]);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    kind_icon(&item.kind),
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(item.subtitle.clone(), Style::default().fg(text())),
                Span::styled(context_suffix(item), Style::default().fg(text_muted())),
            ]))
            .style(Style::default().bg(surface())),
            right_rows[2],
        );
        let progress = progress_ratio(view.progress_ms, view.duration_ms);
        frame.render_widget(
            Gauge::default()
                .gauge_style(
                    Style::default()
                        .fg(progress_filled())
                        .bg(progress_unfilled()),
                )
                .ratio(progress)
                .label(format!(
                    "{} / {}",
                    fmt_ms(view.progress_ms),
                    fmt_ms(view.duration_ms)
                ))
                .style(Style::default().bg(surface())),
            right_rows[4],
        );
        render_current_cover_or_gradient(
            frame,
            app,
            cover_matches,
            hero_cols[0],
            &cover_seed,
            initial,
        );
    } else {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    "Queue is unavailable until playback is active.",
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Press / to search and Enter to start playback.",
                    Style::default().fg(accent()),
                )),
            ])
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            hero_cols[1],
        );
    }

    // Queue list below.
    let queue_items: &[MediaItem] = if app.queue.session_active {
        &app.queue.items
    } else {
        &[]
    };
    if !app.queue.session_active {
        let block = panel_block(" Up Next ");
        let inner = block.inner(rows[1]);
        frame.render_widget(block, rows[1]);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    "No active playback session.",
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Start playback from Search or Library to load a live queue.",
                    Style::default().fg(accent()),
                )),
            ])
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }
    render_media_list(
        frame,
        area_title(" Up Next ", queue_items.len()),
        queue_items,
        app.selected,
        app,
        rows[1],
        true,
    );
}

fn render_now_playing(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let block = Block::default()
        .title(Line::from(vec![Span::styled(
            " spotuify ",
            Style::default()
                .fg(accent_foreground())
                .bg(accent())
                .add_modifier(Modifier::BOLD),
        )]))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(now_playing_rail()))
        .style(Style::default().bg(panel_background()));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let layout = now_playing_layout(inner);
    if let Some(cover) = layout.cover {
        render_cover(frame, app, cover);
    }
    if let Some(track) = layout.track {
        render_track(frame, app, track);
    }
    render_transport(frame, app, layout.transport, layout.compact_transport);
}

pub(crate) const TRANSPORT_FULL_WIDTH: u16 = 40;
pub(crate) const TRANSPORT_COMPACT_WIDTH: u16 = 26;
const COVER_WIDTH: u16 = 24;
const TRACK_MIN_WIDTH: u16 = 30;

/// Regions of the bottom now-playing bar, computed from its inner rect.
pub(crate) struct NowPlayingLayout {
    pub cover: Option<Rect>,
    pub track: Option<Rect>,
    pub transport: Rect,
    pub compact_transport: bool,
}

/// Width-aware layout for the bottom now-playing bar. Shared with the
/// mouse hit-testing in `app.rs` so click zones always match what's
/// drawn. Collapse order as the terminal narrows: cover art goes first,
/// then the transport switches to its compact form, then the track
/// panel is dropped so the controls keep the full row.
pub(crate) fn now_playing_layout(inner: Rect) -> NowPlayingLayout {
    let width = inner.width;
    if width >= COVER_WIDTH + TRACK_MIN_WIDTH + TRANSPORT_FULL_WIDTH {
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(COVER_WIDTH),
                Constraint::Min(TRACK_MIN_WIDTH),
                Constraint::Length(TRANSPORT_FULL_WIDTH),
            ])
            .split(inner);
        return NowPlayingLayout {
            cover: Some(chunks[0]),
            track: Some(chunks[1]),
            transport: chunks[2],
            compact_transport: false,
        };
    }
    if width >= 24 + TRANSPORT_FULL_WIDTH {
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(24),
                Constraint::Length(TRANSPORT_FULL_WIDTH),
            ])
            .split(inner);
        return NowPlayingLayout {
            cover: None,
            track: Some(chunks[0]),
            transport: chunks[1],
            compact_transport: false,
        };
    }
    if width >= 14 + TRANSPORT_COMPACT_WIDTH {
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(14),
                Constraint::Length(TRANSPORT_COMPACT_WIDTH),
            ])
            .split(inner);
        return NowPlayingLayout {
            cover: None,
            track: Some(chunks[0]),
            transport: chunks[1],
            compact_transport: true,
        };
    }
    NowPlayingLayout {
        cover: None,
        track: None,
        transport: inner,
        compact_transport: true,
    }
}

fn render_cover(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let area = area.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    // Reserve the top row as a gap so the " spotuify " chip on the block
    // border doesn't visually merge with the cover art below it.
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    let area = cover_art_rect(rows[1]);
    let view = NowPlayingView::derive(&app.playback, &app.queue, &app.devices);
    let (seed, label) = if let (Some(uri), Some(item)) = (view.active_uri, view.item) {
        let first_char = item
            .name
            .chars()
            .next()
            .map_or_else(|| "♪".to_string(), |c| c.to_ascii_uppercase().to_string());
        (uri.to_string(), first_char)
    } else {
        ("spotuify:empty-state".to_string(), "♪".to_string())
    };
    let cover_matches = view.active_uri.is_some() && view.art_url == app.current_art_url.as_deref();
    render_current_cover_or_gradient(frame, app, cover_matches, area, &seed, label);
}

fn render_current_cover_or_gradient(
    frame: &mut Frame<'_>,
    app: &mut App,
    cover_matches: bool,
    area: Rect,
    fallback_seed: &str,
    fallback_label: String,
) {
    if cover_matches {
        if let Some(cover) = app.cover.as_mut() {
            let image = StatefulImage::default();
            frame.render_stateful_widget(image, area, cover);
            if let Some(Err(err)) = cover.last_encoding_result() {
                app.error = Some(err.to_string());
            }
            return;
        }
    }

    let art = crate::widgets::album_art::GradientArt::new(fallback_seed).with_label(fallback_label);
    frame.render_widget(art, area);
}

fn cover_art_rect(area: Rect) -> Rect {
    if area.width == 0 || area.height == 0 {
        return area;
    }
    let width = area.width.min(area.height.saturating_mul(2).max(1));
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y,
        width,
        height: area.height,
    }
}

fn render_track(frame: &mut Frame<'_>, app: &App, area: Rect) {
    // Phase 6 — derive once. All sub-fields (title, state label, progress,
    // device, volume) read from the same canonical view so they can never
    // disagree within a single frame.
    let view = NowPlayingView::derive(&app.playback, &app.queue, &app.devices);
    let Some(item) = view.item else {
        let empty = if app.playback_known {
            let title = if app.queue.session_active {
                "Ready when you are"
            } else {
                "No active playback session"
            };
            let hint = if app.queue.session_active {
                app.spotifyd_status
                    .as_deref()
                    .unwrap_or("Search for music or open a playlist, then press Enter to play.")
            } else {
                "Start playback from Search, Library, or Playlists."
            };
            Paragraph::new(vec![
                Line::from(Span::styled(
                    title,
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(hint, Style::default().fg(accent()))),
                Line::from(Span::styled(
                    "Use the tabs below to browse; Alt-q opens the queue from anywhere.",
                    Style::default().fg(text_muted()),
                )),
            ])
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface()))
        } else {
            // Daemon hasn't told us what's currently playing yet. Show
            // a transient loading state so the user knows we're working,
            // not that nothing is playing.
            Paragraph::new(vec![
                Line::from(Span::styled(
                    "Connecting…",
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Fetching current playback from the provider.",
                    Style::default().fg(text_muted()),
                )),
            ])
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface()))
        };
        frame.render_widget(empty, area);
        return;
    };

    let state = match view.state {
        PlaybackDisplayState::Playing => "playing",
        PlaybackDisplayState::Paused => "paused",
        // Caller already returned for the Empty branch above.
        PlaybackDisplayState::Empty => "paused",
    };
    let progress_ms = view.progress_ms;
    let progress = progress_ratio(progress_ms, view.duration_ms);
    // 8 rows usable inside the player chrome (PLAYER_HEIGHT=10 minus
    // borders). Lay out the track area as a tight stack — title,
    // subtitle, a one-row seek gauge, and a single pad row at the
    // bottom so nothing hugs the bottom border.
    //   0   spacer
    //   1   title (bold)
    //   2   kind glyph + artist subtitle
    //   3+  spacer
    //   -2  state · device  +  gauge (single row, mm:ss label)
    //   -1  bottom pad
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    let title_width = rows[1].width.saturating_sub(2) as usize;
    frame.render_widget(
        Paragraph::new(Line::from(vec![Span::styled(
            truncate(&item.name, title_width),
            Style::default().fg(text()).add_modifier(Modifier::BOLD),
        )]))
        .style(Style::default().bg(surface())),
        rows[1],
    );

    // Subtitle row: kind icon + artist (subtitle) muted text.
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                kind_icon(&item.kind),
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(&item.subtitle, rows[2].width.saturating_sub(3) as usize),
                Style::default().fg(text_muted()),
            ),
        ]))
        .style(Style::default().bg(surface())),
        rows[2],
    );

    // State + device on the left, gauge filling the rest of the row.
    // Geometry comes from `track_gauge_rect` — shared with the seek
    // click hit-test in app.rs so clicks land on the drawn gauge.
    let gauge_rect = track_gauge_rect(area);
    let label_rect = Rect::new(
        rows[4].x,
        rows[4].y,
        gauge_rect.x.saturating_sub(rows[4].x),
        1,
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(state, Style::default().fg(accent())),
            Span::styled(" on ", Style::default().fg(text_muted())),
            Span::styled(truncate(&device_name(app), 20), Style::default().fg(text())),
        ]))
        .style(Style::default().bg(surface())),
        label_rect,
    );
    frame.render_widget(
        Gauge::default()
            .gauge_style(
                Style::default()
                    .fg(
                        if app.action_supported(crate::tui_actions::TuiAction::SeekForward) {
                            progress_filled()
                        } else {
                            border_strong()
                        },
                    )
                    .bg(progress_unfilled()),
            )
            .ratio(progress)
            .label(format!(
                "{} / {}",
                fmt_ms(progress_ms),
                fmt_ms(view.duration_ms)
            ))
            .style(Style::default().bg(surface())),
        gauge_rect,
    );
}

/// The seek gauge's rect inside the track panel. Shared with the mouse
/// hit-test in `app.rs` — the old hit-test sat one row below the drawn
/// gauge (forgot the bottom border) and measured the ratio from the
/// panel's left edge instead of the gauge start, skewing every seek.
pub(crate) fn track_gauge_rect(track: Rect) -> Rect {
    if track.width == 0 || track.height < 2 {
        return Rect::new(track.x, track.y, 0, 0);
    }
    let label_width = 28u16.min(track.width.saturating_sub(8));
    Rect::new(
        track.x + label_width,
        track.y + track.height.saturating_sub(2),
        track.width.saturating_sub(label_width),
        1,
    )
}

/// Column ranges (relative to the transport block's 1-cell inner
/// margin) of the prev / play-pause / next chips on the primary row.
/// Shared with mouse hit-testing — the old equal-thirds split fired
/// PlayPause for clicks on the ⏭ chip (chips are left-packed, not
/// evenly distributed).
pub(crate) fn transport_primary_ranges(compact: bool) -> [std::ops::Range<u16>; 3] {
    let chip: u16 = if compact { 3 } else { 7 };
    let gap: u16 = if compact { 2 } else { 3 };
    let first: u16 = 1;
    let second = first + chip + gap;
    let third = second + chip + gap;
    [
        first..first + chip,
        second..second + chip,
        third..third + chip,
    ]
}

/// Column range of the volume bar on the transport's volume row.
/// The speaker width follows the selected terminal glyph set.
pub(crate) fn transport_volume_bar_range(compact: bool) -> std::ops::Range<u16> {
    let bar_width: u16 = if compact { 8 } else { 16 };
    let start = 1 + speaker_glyph_width() + 2;
    start..start + bar_width
}

fn active_singalong_lyric_line_index(
    lines: &[spotuify_core::LyricLine],
    position_ms: u64,
    offset_ms: i64,
) -> Option<usize> {
    let active = active_lyric_line_index(lines, position_ms, offset_ms)?;
    if !lines[active].text.trim().is_empty() {
        return Some(active);
    }
    lines[..active]
        .iter()
        .rposition(|line| !line.text.trim().is_empty())
}

/// Toggle-chip labels for the transport's shuffle / repeat / like row.
/// Shared with `transport_toggle_ranges` so the mouse hit-testing in
/// `app.rs` tracks the rendered chip widths in both layouts.
pub(crate) fn transport_toggle_labels(
    repeat: &str,
    shuffle: bool,
    liked: bool,
    compact: bool,
) -> (&'static str, &'static str, &'static str) {
    let shuffle_label = match (compact, shuffle) {
        (false, true) => "SHUFFLE",
        (false, false) => "shuffle",
        (true, true) => "SHUF",
        (true, false) => "shuf",
    };
    let repeat_label = match (compact, repeat) {
        (false, "track") => "REPEAT ONE",
        (false, "context" | "on") => "REPEAT ALL",
        (false, _) => "repeat",
        (true, "track") => "REP 1",
        (true, "context" | "on") => "REP A",
        (true, _) => "rep",
    };
    let like_label = match (compact, liked) {
        (false, true) => "LIKED",
        (true, true) => "LIKE",
        (_, false) => "like",
    };
    (shuffle_label, repeat_label, like_label)
}

/// Column ranges (relative to the transport block's 1-cell inner
/// margin) of the shuffle / repeat / like chips on the toggles row.
pub(crate) fn transport_toggle_ranges(
    repeat: &str,
    shuffle: bool,
    liked: bool,
    compact: bool,
) -> [std::ops::Range<u16>; 3] {
    let (shuffle_label, repeat_label, like_label) =
        transport_toggle_labels(repeat, shuffle, liked, compact);
    let gap: u16 = 2;
    let shuffle_start: u16 = 1;
    let shuffle_end = shuffle_start + shuffle_label.len() as u16 + 2;
    let repeat_start = shuffle_end + gap;
    let repeat_end = repeat_start + repeat_label.len() as u16 + 2;
    let like_start = repeat_end + gap;
    let like_end = like_start + like_label.len() as u16 + 2;
    [
        shuffle_start..shuffle_end,
        repeat_start..repeat_end,
        like_start..like_end,
    ]
}

/// Label for the now-playing EQ chip, or `None` when it should not be drawn.
///
/// A flat curve is the default state, so `EQ Flat` on every screen is noise —
/// and on a compact transport (26 columns) it shoves the like chip off the
/// row entirely. When the curve IS doing something the marker earns its
/// space, but the preset name only fits on a wide transport: fall back to a
/// bare `EQ`, then to nothing rather than overflowing.
///
/// `used` is the columns the toggles row has already consumed, `width` the
/// transport's total width.
pub(crate) fn eq_chip_label(preset: &str, is_flat: bool, used: u16, width: u16) -> Option<String> {
    if is_flat {
        return None;
    }
    // A chip renders as ` {label} ` and carries a two-column gap before it.
    let cost = |label: &str| label.chars().count() as u16 + 4;
    let remaining = width.saturating_sub(used);
    [format!("EQ {preset}"), "EQ".to_string()]
        .into_iter()
        .find(|label| cost(label) <= remaining)
}

fn render_transport(frame: &mut Frame<'_>, app: &App, area: Rect, compact: bool) {
    use crate::widgets::style::{state_chip, StateRole};
    // Phase 6 — canonical view: volume falls back to devices cache for
    // the same active-device id (never a different device), liked
    // resolves against the view's active item.
    let view = NowPlayingView::derive(&app.playback, &app.queue, &app.devices);
    let volume = view.volume_percent.unwrap_or(0);
    let play_glyph = if view.is_playing { "⏸" } else { "▶" };
    let liked = view.item.is_some_and(|i| {
        app.marked_uris.contains(&i.uri) || app.library_items.iter().any(|saved| saved.uri == i.uri)
    });

    // Chunky transport chips: 7 cells wide each (`   X   `) so the
    // glyph sits in a chip the user can actually click. 3-cell gaps
    // between primary buttons. Compact mode shrinks chips to 3 cells
    // and gaps to 2 so the row fits `TRANSPORT_COMPACT_WIDTH`.
    let chip_pad = if compact { " " } else { "   " };
    let chip_gap = if compact { "  " } else { "   " };
    let big_chip = |glyph: &str, role: ButtonHeroRole, enabled: bool| {
        let (fg, bg) = if !enabled {
            (border_strong(), surface())
        } else {
            match role {
                ButtonHeroRole::Primary => (accent_foreground(), accent()),
                ButtonHeroRole::Secondary => (chip_fg(), chip_bg()),
            }
        };
        Span::styled(
            format!("{chip_pad}{glyph}{chip_pad}"),
            Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
        )
    };

    let primary_row = Line::from(vec![
        Span::raw(" "),
        big_chip(
            "⏮",
            ButtonHeroRole::Secondary,
            app.action_supported(crate::tui_actions::TuiAction::Previous),
        ),
        Span::raw(chip_gap),
        big_chip(
            play_glyph,
            ButtonHeroRole::Primary,
            app.action_supported(crate::tui_actions::TuiAction::PlayPause),
        ),
        Span::raw(chip_gap),
        big_chip(
            "⏭",
            ButtonHeroRole::Secondary,
            app.action_supported(crate::tui_actions::TuiAction::Next),
        ),
    ]);

    // Toggles: drop the small unicode glyphs (⇄ ↻ ♡) for plain word
    // labels — they render in the terminal's normal font weight and
    // are legible at any size. State communicates via chip colour:
    // Adaptive accent background when ON, dim `chip_bg()` when OFF.
    let toggle_chip = |label: &str, active: bool, enabled: bool| {
        if !enabled {
            Span::styled(
                format!(" {label} "),
                Style::default().fg(border_strong()).bg(surface()),
            )
        } else if active {
            state_chip(label, StateRole::Active)
        } else {
            state_chip(label, StateRole::Idle)
        }
    };
    let (shuffle_label, repeat_label, like_label) = transport_toggle_labels(
        app.playback.repeat.label(),
        app.playback.shuffle,
        liked,
        compact,
    );
    let repeat_on = !matches!(app.playback.repeat, RepeatMode::Off);
    let shuffle_chip = toggle_chip(
        shuffle_label,
        app.playback.shuffle,
        app.action_supported(crate::tui_actions::TuiAction::ToggleShuffle),
    );
    let repeat_chip = toggle_chip(
        repeat_label,
        repeat_on,
        app.action_supported(crate::tui_actions::TuiAction::CycleRepeat),
    );
    let like_chip = toggle_chip(
        like_label,
        liked,
        app.action_supported(crate::tui_actions::TuiAction::LikeSelection),
    );
    let mut toggles = vec![
        Span::raw(" "),
        shuffle_chip,
        Span::raw("  "),
        repeat_chip,
        Span::raw("  "),
        like_chip,
    ];
    // Podcast speed chip: only meaningful while an episode is loaded.
    if app
        .playback
        .item
        .as_ref()
        .is_some_and(|item| item.kind == MediaKind::Episode)
    {
        let speed = app.playback.playback_speed.unwrap_or_default();
        toggles.push(Span::raw("  "));
        toggles.push(toggle_chip(
            &format!("{speed} [ ]"),
            !speed.is_normal(),
            true,
        ));
    }
    // EQ chip. Unlike speed this applies to music too, but it only earns a
    // slot when the curve is non-flat and the row has room — see
    // `eq_chip_label`.
    let used: u16 = toggles
        .iter()
        .map(|span| span.content.chars().count() as u16)
        .sum();
    if let Some(label) = eq_chip_label(app.eq.label(), app.eq.is_flat(), used, area.width) {
        toggles.push(Span::raw("  "));
        toggles.push(toggle_chip(&label, true, true));
    }
    let toggles_row = Line::from(toggles);

    // Volume row — bar + numeric.
    let speaker = if volume == 0 {
        SpeakerLevel::Muted
    } else if volume < 33 {
        SpeakerLevel::Low
    } else if volume < 66 {
        SpeakerLevel::Medium
    } else {
        SpeakerLevel::High
    };
    let bar_width: usize = if compact { 8 } else { 16 };
    let volume_color = if app.action_supported(crate::tui_actions::TuiAction::VolumeUp) {
        accent()
    } else {
        border_strong()
    };
    let volume_text_color = if app.action_supported(crate::tui_actions::TuiAction::VolumeUp) {
        text_muted()
    } else {
        border_strong()
    };
    let volume_row = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!("{}  ", speaker_glyph(speaker)),
            Style::default().fg(volume_text_color),
        ),
        Span::styled(
            volume_bar(volume, bar_width),
            Style::default().fg(volume_color),
        ),
        Span::styled(
            format!("  {volume:>3}"),
            Style::default().fg(volume_text_color),
        ),
    ]);

    let inner = area.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    // 8 usable rows (PLAYER_HEIGHT=10 minus borders). Distribute as:
    //   row 0-1 breathing room so controls sit in the lower player band
    //   row 2   primary buttons
    //   row 3   pad
    //   row 4   toggles
    //   row 5   viz hint
    //   row 6   volume
    //   row 7   bottom pad
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);
    frame.render_widget(
        Paragraph::new(primary_row).style(Style::default().bg(surface())),
        rows[1],
    );
    frame.render_widget(
        Paragraph::new(toggles_row).style(Style::default().bg(surface())),
        rows[3],
    );
    frame.render_widget(
        Paragraph::new(volume_row).style(Style::default().bg(surface())),
        rows[5],
    );
    // Phase 7 — when the visualizer is enabled but has no active PCM
    // source (or stalled out), surface a one-line hint in the previously
    // empty pad row so the user understands why they're seeing flat
    // bars. Pulled from the daemon's diagnostics so the explanation
    // tracks daemon-side reality.
    if let Some(hint) = viz_status_hint(app) {
        frame.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                hint,
                Style::default()
                    .fg(text_muted())
                    .add_modifier(Modifier::ITALIC),
            )]))
            .style(Style::default().bg(surface())),
            rows[4],
        );
    }
}

/// Phase 7 — derive a short, human-readable viz status string when the
/// visualizer is enabled but has nothing to render. Returns `None` when
/// the visualizer is off or the source is live and producing frames.
///
/// Priority:
/// 1. Daemon-supplied `viz_hint` (set by `VizSourceChanged`)
/// 2. Backend-kind-aware fallback ("switch to embedded for sink tap" etc.)
/// 3. Generic "no source" message
fn viz_status_hint(app: &App) -> Option<String> {
    use spotuify_protocol::{VizActiveSource, VizSourceKindData};

    if !app.viz_enabled {
        return None;
    }

    // Live source: only warn when frames have actually stalled.
    if !matches!(app.viz_active_source, VizActiveSource::None) {
        let stalled = app
            .viz_last_frame_at
            .is_some_and(|t| t.elapsed().as_millis() > 2_000);
        return if stalled {
            Some("viz: frames stalled — source may have hung".to_string())
        } else {
            None
        };
    }

    // Active source is None — explain why.
    if let Some(hint) = app.viz_hint.as_deref() {
        return Some(format!("viz: {hint}"));
    }

    Some(
        match (app.viz_configured_source, app.viz_backend_kind.as_deref()) {
            (VizSourceKindData::Sink, Some("embedded")) => {
                "viz: waiting for sink — embedded backend warming up".to_string()
            }
            (VizSourceKindData::Sink, _) => {
                "viz: no sink — switch playback to the embedded backend".to_string()
            }
            (VizSourceKindData::Auto, Some("embedded")) => "viz: warming up sink tap".to_string(),
            (VizSourceKindData::Auto, _) => {
                "viz: no PCM source — switch to embedded or set viz.source = \"loopback\""
                    .to_string()
            }
            (VizSourceKindData::Loopback, _) => {
                "viz: loopback unavailable — install BlackHole (macOS) or check device".to_string()
            }
            (VizSourceKindData::None, _) => {
                // User explicitly set source=none; visualizer-enabled with
                // source-none is contradictory but accept it as "disabled".
                return None;
            }
        },
    )
}

#[derive(Copy, Clone)]
enum ButtonHeroRole {
    Primary,
    Secondary,
}

fn render_body(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let outer = Block::default()
        .borders(Borders::LEFT | Borders::RIGHT)
        .border_style(Style::default().fg(border()))
        .style(Style::default().bg(bg()));
    let inner = outer.inner(area).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    frame.render_widget(outer, area);

    // Tab row is exactly 1 line tall so the chip backgrounds don't
    // float over a hollow 3-row band. A blank pad row above and below
    // the tabs gives the strip breathing room without making the
    // chips look like they're hugging the floor of an empty column.
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);
    let tabs_row = rows[1];
    // Tabs: each tab is `[N] Label`. The numeric prefix is a small
    // `chip_bg()` chip so the keyboard shortcut reads as a button. The
    // active tab gets the inverted adaptive-accent treatment. Layout is computed
    // by `tab_strip_layout` (shared with mouse hit-testing) so narrow
    // terminals degrade to short labels / a window around the active
    // tab instead of silently clipping the right-hand tabs.
    let selected = Screen::ALL
        .iter()
        .position(|screen| *screen == app.screen)
        .unwrap_or(0);
    let unavailable = Screen::ALL
        .iter()
        .enumerate()
        .filter_map(|(index, screen)| (!app.screen_supported(*screen)).then_some(index))
        .collect::<Vec<_>>();
    let (tab_line, _) = tab_strip_layout_with_unavailable(selected, tabs_row.width, &unavailable);
    frame.render_widget(
        Paragraph::new(tab_line).style(Style::default().bg(bg())),
        tabs_row,
    );

    let body_area = rows[3];
    let content = if app.right_rail == RightRailMode::Hidden || body_area.width < 96 {
        vec![body_area]
    } else {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(54), Constraint::Length(38)])
            .split(body_area)
            .to_vec()
    };

    render_screen(frame, app, content[0]);
    if content.len() > 1 {
        render_right_rail(frame, app, content[1]);
    }
}

/// Width-aware tab strip. Tries the roomiest presentation first and
/// degrades in steps as the terminal narrows: full labels with the wide
/// divider, full labels with a tight divider, short labels (the active
/// tab keeps its full label), then a window of short-label tabs around
/// the active one with `‹`/`›` overflow markers. Returns the styled
/// line plus each visible tab's column range (relative to the strip
/// start) so mouse hit-testing in `app.rs` always matches what's drawn.
pub(crate) fn tab_strip_layout(
    selected: usize,
    width: u16,
) -> (Line<'static>, Vec<(usize, std::ops::Range<u16>)>) {
    tab_strip_layout_with_unavailable(selected, width, &[])
}

fn tab_strip_layout_with_unavailable(
    selected: usize,
    width: u16,
    unavailable: &[usize],
) -> (Line<'static>, Vec<(usize, std::ops::Range<u16>)>) {
    let screens = Screen::ALL;
    let n = screens.len();

    let cell_width = |index: usize, short: bool| -> u16 {
        let screen = screens[index];
        let label = if short && index != selected {
            screen.short_label()
        } else {
            screen.label()
        };
        (screen.key_label().len() + label.len() + 4) as u16
    };
    let total_width = |short: bool, divider_width: u16| -> u16 {
        (0..n).map(|i| cell_width(i, short)).sum::<u16>()
            + divider_width.saturating_mul(n as u16 - 1)
    };

    let modes: [(bool, &str); 4] = [(false, "  │  "), (false, " │ "), (true, " │ "), (true, " ")];
    let fitting_mode = modes
        .iter()
        .find(|(short, divider)| total_width(*short, divider.chars().count() as u16) <= width);

    let (short, divider, start, end, left_marker, right_marker) = match fitting_mode {
        Some((short, divider)) => (*short, *divider, 0, n, false, false),
        None => {
            // Window around the selected tab: grow rightward then
            // leftward while the strip (plus overflow markers) fits.
            let divider = " ";
            let fits = |start: usize, end: usize| -> bool {
                let cells: u16 = (start..end).map(|i| cell_width(i, true)).sum();
                let dividers = (end - start).saturating_sub(1) as u16;
                let markers = if start > 0 { 2u16 } else { 0 } + if end < n { 2u16 } else { 0 };
                cells + dividers + markers <= width
            };
            let (mut start, mut end) = (selected, selected + 1);
            loop {
                let grew_right = end < n && fits(start, end + 1);
                if grew_right {
                    end += 1;
                }
                let grew_left = start > 0 && fits(start - 1, end);
                if grew_left {
                    start -= 1;
                }
                if !grew_right && !grew_left {
                    break;
                }
            }
            (true, divider, start, end, start > 0, end < n)
        }
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut ranges: Vec<(usize, std::ops::Range<u16>)> = Vec::new();
    let mut x: u16 = 0;
    let marker_style = Style::default().fg(text_muted()).bg(bg());
    if left_marker {
        spans.push(Span::styled("‹ ", marker_style));
        x += 2;
    }
    for (index, screen) in screens.iter().copied().enumerate().take(end).skip(start) {
        if index > start {
            spans.push(Span::styled(
                divider.to_string(),
                Style::default().fg(border_strong()).bg(bg()),
            ));
            x += divider.chars().count() as u16;
        }
        let is_active = index == selected;
        let is_unavailable = unavailable.contains(&index);
        let key_chip_style = if is_unavailable {
            Style::default().fg(border_strong()).bg(bg())
        } else if is_active {
            Style::default()
                .fg(accent())
                .bg(bg())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(chip_fg())
                .bg(chip_bg())
                .add_modifier(Modifier::BOLD)
        };
        let label_style = if is_unavailable {
            Style::default().fg(border_strong())
        } else if is_active {
            Style::default().fg(text()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(text_muted())
        };
        let label = if short && !is_active {
            screen.short_label()
        } else {
            screen.label()
        };
        let cell_start = x;
        let chip = format!(" {} ", screen.key_label());
        x += chip.chars().count() as u16;
        spans.push(Span::styled(chip, key_chip_style));
        let label_cell = format!(" {label} ");
        x += label_cell.chars().count() as u16;
        spans.push(Span::styled(label_cell, label_style));
        ranges.push((index, cell_start..x));
    }
    if right_marker {
        spans.push(Span::styled(" ›", marker_style));
    }
    (Line::from(spans), ranges)
}

fn render_screen(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    match app.screen {
        Screen::Player => render_player_page(frame, app, area),
        Screen::Search => render_search(frame, app, area),
        Screen::Library => render_library(frame, app, area),
        Screen::Playlists => render_playlists(frame, app, area),
        Screen::Podcasts => render_podcasts(frame, app, area),
        Screen::History => render_history(frame, app, area),
        Screen::Notifications => render_notifications(frame, app, area),
        Screen::Bookmarks => render_bookmarks(frame, app, area),
    }
}

/// Bookmarks screen: saved positions, newest first. Enter plays from the
/// saved position, e edits the note, x deletes, B bookmarks the live position.
fn render_bookmarks(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::app::bookmark_position_label;
    use crate::widgets::style::card_block;
    let highlight = Style::default()
        .fg(accent_foreground())
        .bg(accent())
        .add_modifier(Modifier::BOLD);
    let block = card_block(&format!(
        "Bookmarks · {}  ·  Enter play · e note · x delete · B bookmark now",
        app.bookmarks.len()
    ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if app.bookmarks.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  No bookmarks yet. Press B while listening to save the current position.",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }
    let items: Vec<ListItem<'_>> = app
        .bookmarks
        .iter()
        .map(|b| {
            let mut detail = vec![
                Span::raw("  "),
                Span::styled(b.subtitle.clone(), Style::default().fg(text_muted())),
            ];
            if let Some(note) = b.note.as_deref() {
                detail.push(Span::styled("  ·  ", Style::default().fg(text_muted())));
                detail.push(Span::styled(
                    note.to_string(),
                    Style::default().fg(text()).add_modifier(Modifier::ITALIC),
                ));
            }
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(
                        format!("{:>8}", bookmark_position_label(b.position_ms)),
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("  "),
                    Span::styled(
                        b.name.clone(),
                        Style::default().fg(text()).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(detail),
            ])
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.selected.min(app.bookmarks.len() - 1)));
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(highlight)
            .highlight_symbol("▌"),
        inner,
        &mut state,
    );
}

/// Vertical EQ editor: one column per band, bars growing up from the 0 dB
/// line for boosts and down for cuts. The selected band is accent-coloured.
fn render_eq_overlay(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{focused_card_block, key_chip};
    let Some(overlay) = app.eq_overlay.as_ref() else {
        return;
    };
    const BAND_WIDTH: usize = 6;
    /// Rows above and below the 0 dB line; ±12 dB maps onto them.
    const HALF_ROWS: i32 = 6;

    let area = centered_rect(66, 52, area);
    let status = if app.eq_applied {
        "in effect"
    } else {
        "saved; applies on the spotuify device"
    };
    let block = focused_card_block(&format!("Equalizer · {} · {status}", app.eq.label()));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let bands = app.eq.bands_db();
    let filled: Vec<i32> = bands
        .iter()
        .map(|db| ((db / 12.0) * f64::from(HALF_ROWS)).round() as i32)
        .collect();

    let mut rows: Vec<Line<'static>> = Vec::new();
    for row in (-HALF_ROWS..=HALF_ROWS).rev() {
        let mut spans = vec![Span::raw(" ")];
        for (index, height) in filled.iter().enumerate() {
            let lit = if row == 0 {
                true
            } else if row > 0 {
                *height >= row
            } else {
                *height <= row
            };
            let glyph = if row == 0 {
                "──────"
            } else if lit {
                "  ██  "
            } else {
                "      "
            };
            let style = if index == overlay.band {
                Style::default().fg(accent())
            } else if lit {
                Style::default().fg(text())
            } else {
                Style::default().fg(text_muted())
            };
            spans.push(Span::styled(glyph, style));
        }
        rows.push(Line::from(spans));
    }

    let mut labels = vec![Span::raw(" ")];
    let mut gains = vec![Span::raw(" ")];
    for (index, db) in bands.iter().enumerate() {
        let hz = spotuify_core::EQ_FREQUENCIES_HZ[index];
        let label = if hz >= 1000 {
            format!("{}k", hz / 1000)
        } else {
            format!("{hz}")
        };
        let style = if index == overlay.band {
            Style::default().fg(accent())
        } else {
            Style::default().fg(text_muted())
        };
        labels.push(Span::styled(format!("{label:^BAND_WIDTH$}"), style));
        gains.push(Span::styled(format!("{db:^BAND_WIDTH$.0}"), style));
    }
    rows.push(Line::from(labels));

    frame.render_widget(
        Paragraph::new(rows).style(Style::default().bg(surface())),
        body[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(gains)).style(Style::default().bg(surface())),
        body[1],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" limiter: {}", app.eq_limiting),
            Style::default().fg(text_muted()),
        )))
        .style(Style::default().bg(surface())),
        body[2],
    );
    let hint = |key: &str, label: &'static str| {
        [
            key_chip(key),
            Span::styled(format!(" {label}  "), Style::default().fg(text_muted())),
        ]
    };
    frame.render_widget(
        Paragraph::new(Line::from(
            std::iter::once(Span::raw(" "))
                .chain(hint("h/l", "band"))
                .chain(hint("j/k", "±1 dB"))
                .chain(hint("p", "preset"))
                .chain(hint("r", "reset"))
                .chain(hint("Esc", "close"))
                .collect::<Vec<_>>(),
        ))
        .style(Style::default().bg(surface())),
        body[3],
    );
}

fn render_bookmark_note(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{button_chip, focused_card_block, ButtonRole};
    let Some(modal) = app.bookmark_note.as_ref() else {
        return;
    };
    let area = centered_rect(64, 7, area);
    let block = focused_card_block(&format!("Note  ·  {}", modal.label));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(modal.text.clone(), Style::default().fg(text())),
            Span::styled("▏", Style::default().fg(accent())),
        ]))
        .wrap(Wrap { trim: false })
        .style(Style::default().bg(surface())),
        body[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            button_chip("Enter save", ButtonRole::Affirm),
            Span::raw("  "),
            Span::styled("Esc cancel", Style::default().fg(text_muted())),
            Span::styled(
                "   (empty note clears it)",
                Style::default().fg(text_muted()),
            ),
        ]))
        .style(Style::default().bg(surface())),
        body[1],
    );
}

/// Listening history: sessions (newest first) flattened into a track list, with
/// a dim session header on each session's first row. Selection indexes the flat
/// track list (matching `App::visible_items` on the History screen), so Enter /
/// e / o / O work through the standard item-action path.
fn render_history(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::widgets::style::card_block;
    let total_tracks: usize = app.history_sessions.iter().map(|s| s.tracks.len()).sum();
    let session_count = app.history_sessions.len();
    let block = card_block(&format!(
        "History · {session_count} session{} · {total_tracks} tracks  ·  Enter play · e queue · o artist · O album",
        if session_count == 1 { "" } else { "s" }
    ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.history_loading && app.history_sessions.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  Loading history…",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }
    if let Some(err) = &app.history_error {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("  {err}"),
                Style::default().fg(danger()),
            )))
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }
    if total_tracks == 0 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  No listening history yet. Tracks you play show up here.",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }

    let highlight = Style::default()
        .fg(accent_foreground())
        .bg(accent())
        .add_modifier(Modifier::BOLD);
    let mut items: Vec<ListItem<'_>> = Vec::with_capacity(total_tracks);
    for session in &app.history_sessions {
        for (i, track) in session.tracks.iter().enumerate() {
            let track_line = Line::from(vec![
                Span::styled(
                    track.name.clone(),
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(track.subtitle.clone(), Style::default().fg(text_muted())),
            ]);
            if i == 0 {
                let label = session
                    .context_label
                    .clone()
                    .unwrap_or_else(|| "Mixed session".to_string());
                let header = Line::from(Span::styled(
                    format!("— {label} · {}", fmt_reminder_when(session.started_at_ms)),
                    Style::default().fg(accent()),
                ));
                items.push(ListItem::new(vec![header, track_line]));
            } else {
                items.push(ListItem::new(track_line));
            }
        }
    }
    let mut state = ListState::default();
    if app.selected < total_tracks {
        state.select(Some(app.selected));
    }
    frame.render_stateful_widget(
        List::new(items).highlight_style(highlight),
        inner,
        &mut state,
    );
}

fn render_right_rail(frame: &mut Frame<'_>, app: &App, area: Rect) {
    match app.right_rail {
        RightRailMode::Queue => render_queue_rail(frame, app, area),
        RightRailMode::Lyrics => render_lyrics_rail(frame, app, area),
        RightRailMode::Hints => render_hints_rail(frame, app, area),
        RightRailMode::Hidden => {}
    }
    // Title-row click targets. The hide chip rect matches the text the
    // user actually sees ("Q hide" used to be drawn on the LEFT while
    // the hotspot was the rightmost 10 columns). Fullscreen is pushed
    // first so the toggle chip wins where they overlap.
    use crate::hit::HitTarget;
    let mut map = app.hit_map.borrow_mut();
    let title_row = Rect::new(area.x, area.y, area.width, 1);
    match app.right_rail {
        RightRailMode::Queue => {
            map.push(title_row, HitTarget::RailFullscreen);
            // card_block titles render as ` {title} ` starting one cell
            // inside the border: "Q hide" begins after "Queue  ·  ".
            // chars().count(), NOT len(): "·" is 2 bytes wide in UTF-8
            // but 1 terminal cell.
            let hide_x = area.x + 2 + "Queue  ·  ".chars().count() as u16;
            map.push(
                Rect::new(hide_x, area.y, "Q hide".len() as u16, 1),
                HitTarget::RailToggle,
            );
        }
        RightRailMode::Lyrics => {
            // Lyrics reuses the fullscreen chrome; keep the legacy
            // right-edge hide hotspot until that title grows a chip.
            map.push(title_row, HitTarget::RailFullscreen);
            let width = 10.min(area.width);
            map.push(
                Rect::new(area.x + area.width.saturating_sub(width), area.y, width, 1),
                HitTarget::RailToggle,
            );
        }
        RightRailMode::Hints => {
            map.push(title_row, HitTarget::RailToggle);
        }
        RightRailMode::Hidden => {}
    }
}

fn render_queue_rail(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::widgets::style::{card_block, section_chip, state_chip, StateRole};

    if let Some(reason) = app.queue_unavailable_reason() {
        let block = card_block("Queue  ·  Q hide  ·  unavailable");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {reason}"),
                Style::default().fg(text_muted()),
            )))
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }

    let view = NowPlayingView::derive(&app.playback, &app.queue, &app.devices);

    let session_active = app.queue.session_active;
    let queue_items: &[MediaItem] = if session_active {
        &app.queue.items
    } else {
        &[]
    };
    let queue_title = if session_active {
        format!("Queue  ·  Q hide  ·  {}", queue_items.len())
    } else {
        "Queue  ·  Q hide  ·  no active session".to_string()
    };
    let block = card_block(&queue_title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    // Only render the "Now" header when Spotify reports an active
    // session. With no session, `currently_playing` is the last track
    // from a dead session — labelling it "now playing" would be a lie.
    if let Some(item) = app
        .queue
        .currently_playing
        .as_ref()
        .filter(|_| session_active)
    {
        let mut now_row = vec![
            section_chip("Now"),
            Span::raw("  "),
            state_chip(
                if view.is_playing { "playing" } else { "paused" },
                if view.is_playing {
                    StateRole::Active
                } else {
                    StateRole::Idle
                },
            ),
        ];
        if view.uri_mismatch {
            // Phase 6 — when the queue snapshot has advanced past
            // playback (or vice versa), the queue's "currently_playing"
            // disagrees with the bottom player. Surface that as a dim
            // hint so the user knows the queue rail isn't the source of
            // truth — the bottom-player chrome is.
            now_row.push(Span::raw("  "));
            now_row.push(Span::styled(
                "(queue ahead)",
                Style::default()
                    .fg(text_muted())
                    .add_modifier(Modifier::ITALIC),
            ));
        }
        lines.push(Line::from(now_row));
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::styled(
                item.name.clone(),
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::styled(item.subtitle.clone(), Style::default().fg(text_muted())),
        ]));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(vec![section_chip("Up Next")]));
    if !session_active {
        lines.push(Line::from(Span::styled(
            " no active playback session",
            Style::default().fg(text_muted()),
        )));
    } else if queue_items.is_empty() {
        lines.push(Line::from(Span::styled(
            " queue is empty — press `e` on any track or album to enqueue",
            Style::default().fg(text_muted()),
        )));
    } else {
        lines.extend(
            queue_items
                .iter()
                .take(12)
                .enumerate()
                .map(|(index, item)| {
                    Line::from(vec![
                        Span::styled(
                            format!(" {:>2}. ", index + 1),
                            Style::default().fg(text_muted()),
                        ),
                        Span::styled(
                            item.name.clone(),
                            Style::default().fg(text()).add_modifier(Modifier::BOLD),
                        ),
                    ])
                }),
        );
        if queue_items.len() > 12 {
            lines.push(Line::from(Span::styled(
                format!(" + {} more", queue_items.len() - 12),
                Style::default().fg(text_muted()),
            )));
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
        inner,
    );
}

fn render_lyrics_rail(frame: &mut Frame<'_>, app: &App, area: Rect) {
    // Rail re-uses the fullscreen lyrics renderer (card chrome,
    // header thumb, active-line emphasis, footer chip). The narrow
    // rect just constrains it.
    render_lyrics(frame, app, area);
}

fn render_hints_rail(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::widgets::style::{card_block, key_chip, section_chip};

    let block = card_block(&format!(
        "Keymap  ·  H hide  ·  {}",
        app.current_action_context().label()
    ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let actions =
        crate::tui_actions::actions_for_context(app.current_action_context(), app.selected_count());
    // Group by category string so the rail reads as sections, not a
    // flat wall of shortcuts.
    let mut by_cat: std::collections::BTreeMap<&'static str, Vec<_>> =
        std::collections::BTreeMap::new();
    for action in actions.into_iter().take(40) {
        by_cat.entry(action.category).or_default().push(action);
    }
    // Render in a curated section order; anything outside the list
    // falls into a trailing "Other" bucket.
    let order = [
        "Playback",
        "Navigation",
        "Selection",
        "View",
        "Edit",
        "Diagnostics",
        "Help",
    ];
    let mut lines: Vec<Line<'_>> = Vec::new();
    for cat in order {
        if let Some(rows) = by_cat.remove(cat) {
            lines.push(Line::from(vec![section_chip(cat)]));
            for action in rows {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    key_chip(action.shortcut),
                    Span::raw(" "),
                    Span::styled(action.label.to_string(), Style::default().fg(text())),
                ]));
            }
            lines.push(Line::from(""));
        }
    }
    // Any leftover categories (future-proofing).
    for (cat, rows) in by_cat {
        lines.push(Line::from(vec![section_chip(cat)]));
        for action in rows {
            lines.push(Line::from(vec![
                Span::raw(" "),
                key_chip(action.shortcut),
                Span::raw(" "),
                Span::styled(action.label.to_string(), Style::default().fg(text())),
            ]));
        }
        lines.push(Line::from(""));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
        inner,
    );
}

fn render_player_page(frame: &mut Frame<'_>, app: &App, area: Rect) {
    if !app.player_large {
        render_home_queue_panel(frame, app, area);
        return;
    }

    let home_area = if app.viz_enabled && area.height >= 18 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(8), Constraint::Length(8)])
            .split(area);
        render_spectrum(frame, app, rows[1]);
        rows[0]
    } else {
        area
    };
    render_home_queue_panel(frame, app, home_area);
}

fn render_home_queue_panel(frame: &mut Frame<'_>, app: &App, area: Rect) {
    if let Some(reason) = app.queue_unavailable_reason() {
        use crate::widgets::style::card_block;
        let block = card_block("Queue · Up Next · unavailable");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                reason,
                Style::default().fg(text_muted()),
            )))
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }

    let queue_items: &[MediaItem] = if app.queue.session_active {
        &app.queue.items
    } else {
        &[]
    };
    if !app.queue.session_active {
        use crate::widgets::style::card_block;
        let block = card_block("Queue · Up Next");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No active playback session. Start playback from Search or Library.",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }
    render_media_list(
        frame,
        area_title(" Queue · Up Next ", queue_items.len()),
        queue_items,
        app.selected,
        app,
        area,
        true,
    );
}

/// Phase 17 — render the 12-band FFT spectrum at the bottom of the
/// `player_large` left pane. Pure cell-level rendering: writes a column
/// of 8-level block glyphs per band into the frame buffer.
fn render_spectrum(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let title = spectrum_title(app);
    let block = panel_block(&title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    render_viz(frame, app, inner, VizViewport::Panel);
}

/// The visualizer widget for the current app state. Split out of
/// [`render_viz`] so a test can render it with colour forced on and still be
/// exercising the real accent decision.
fn viz_widget(app: &App) -> VizWidget<'_> {
    VizWidget::new(&app.spectrum_bands)
        .waveform(&app.spectrum_waveform)
        .style(app.viz_style_enum())
        .color_scheme(&app.viz_color_scheme)
        // Only tint the bars when there is a cover to tint them with.
        // `accent()` falls back to the theme's accent, and passing that
        // overrode the spectrum's own low/mid/high tiers — under
        // `spotify-green` with no art the whole panel came out one green.
        .accent(cover_accent())
}

fn render_viz(frame: &mut Frame<'_>, app: &App, area: Rect, viewport: VizViewport) {
    frame.render_stateful_widget(
        viz_widget(app),
        area,
        &mut app.viz_state(viewport).borrow_mut(),
    );
}

fn spectrum_title(app: &App) -> String {
    use spotuify_protocol::VizActiveSource;
    let active = match app.viz_active_source {
        VizActiveSource::Sink => "sink".to_string(),
        VizActiveSource::LoopbackCpal => "loopback (cpal)".to_string(),
        VizActiveSource::LoopbackPipewire => "loopback (pipewire)".to_string(),
        VizActiveSource::None => "no source".to_string(),
    };
    let cfg = app.viz_configured_source.as_str();
    let style = &app.viz_style;
    format!(" Spectrum  style={style}  source={active}  configured={cfg} ")
}

/// Estimate how many rows a lyric line occupies once wrapped to `width`.
/// Char-count proxy for display width — exact enough to keep the active
/// line centered (the teleprompter scroll tolerates being a row off).
fn wrapped_row_count(text: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    text.chars().count().div_ceil(width).max(1)
}

fn render_lyrics(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::widgets::style::{card_block, section_chip};

    let block = card_block("Lyrics");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
    // Phase 6 — derive the canonical view ONCE. `view.item` is live
    // playback only, and lyrics rendering anchors to the same URI used
    // by the bottom player. `view.lyrics_match()` gates the synced-line
    // picker below so an in-flight lyrics fetch can never paint stale
    // lines against a different track's progress.
    let view = NowPlayingView::derive(&app.playback, &app.queue, &app.devices);
    let track = view.item;

    // Header: tiny gradient thumb · 2-col gutter · track name (bold) +
    // artist (muted). The gutter is what prevents the Y-thumb from
    // sitting right against the track title — without it the header
    // reads as one mashed-up blob.
    let header_columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(5),
            Constraint::Length(2),
            Constraint::Min(8),
        ])
        .split(rows[1]);
    if let Some(item) = track {
        let initial = item
            .name
            .chars()
            .next()
            .map_or_else(|| "♪".to_string(), |c| c.to_ascii_uppercase().to_string());
        frame.render_widget(
            crate::widgets::album_art::GradientArt::new(&item.uri).with_label(initial),
            header_columns[0],
        );
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    item.name.clone(),
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    item.subtitle.clone(),
                    Style::default().fg(text_muted()),
                )),
                Line::from(Span::styled(
                    context_suffix(item),
                    Style::default().fg(text_muted()),
                )),
            ])
            .style(Style::default().bg(surface())),
            header_columns[2],
        );
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No active track.",
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            rows[1],
        );
    }

    // Body: synced lyrics with active-line emphasis, or empty state.
    let Some(lyrics) = &app.lyrics else {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        let lines = if app.lyrics_loading {
            vec![
                Line::from(vec![
                    Span::styled(
                        format!(" {spinner} "),
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("Fetching synced lyrics…", Style::default().fg(text())),
                ]),
                Line::from(Span::styled(
                    "Configured provider first, LRCLIB fallback.",
                    Style::default().fg(text_muted()),
                )),
            ]
        } else if let Some(err) = &app.lyrics_error {
            vec![
                Line::from(Span::styled(err.clone(), Style::default().fg(warn()))),
                Line::from(Span::styled(
                    "Press u to retry.",
                    Style::default().fg(text_muted()),
                )),
            ]
        } else {
            vec![
                Line::from(Span::styled(
                    "No synced lyrics for this track.",
                    Style::default().fg(text()),
                )),
                Line::from(Span::styled(
                    "(some tracks are instrumental, or the provider doesn't have them.)",
                    Style::default().fg(text_muted()),
                )),
            ]
        };
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: true })
                .style(Style::default().bg(surface())),
            rows[2],
        );
        return;
    };

    let visible = rows[2].height.max(1) as usize;
    // Phase 6 — only highlight the active line when the lyrics's track
    // URI matches the currently-active playback URI. Otherwise, the
    // lyrics are leftover from a previous track and any "active" line
    // would be a lie. `view.progress_ms` is 0 when no live item exists,
    // so even falling back to it would point at line 0 — render the
    // lyrics as a static read with no highlight instead.
    let lyrics_active = view.lyrics_match(app.lyrics_track_uri.as_deref());
    let active = lyrics
        .synced
        .then(|| {
            if !lyrics_active {
                return None;
            }
            active_singalong_lyric_line_index(&lyrics.lines, view.progress_ms, app.lyrics_offset_ms)
        })
        .flatten();
    // Teleprompter scroll: keep the active line vertically centered and
    // let the lyrics auto-scroll past it. The pane wraps long lines, so
    // we center by *visual* rows (sum of wrapped row counts above the
    // active line), not by logical line index — otherwise wrapped lines
    // above the highlight shove it to the bottom of the pane.
    let wrap_width = rows[2].width.max(1) as usize;
    let scroll_rows: u16 = active.map_or(0, |a| {
        let rows_above: usize = lyrics.lines[..a]
            .iter()
            .map(|line| wrapped_row_count(&line.text, wrap_width))
            .sum();
        rows_above
            .saturating_sub(visible / 2)
            .min(u16::MAX as usize) as u16
    });
    let body: Vec<Line<'_>> = lyrics
        .lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let distance = active.map_or(usize::MAX, |a| a.abs_diff(index));
            let style = if Some(index) == active {
                Style::default()
                    .fg(text())
                    .bg(chip_bg())
                    .add_modifier(Modifier::BOLD)
            } else if distance == 1 {
                Style::default().fg(text())
            } else if distance == 2 {
                Style::default().fg(text_muted())
            } else {
                Style::default().fg(border_strong())
            };
            Line::from(Span::styled(line.text.clone(), style))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .scroll((scroll_rows, 0))
            .style(Style::default().bg(surface())),
        rows[2],
    );

    // Footer: provider chip + offset.
    let footer = if app.lyrics_loading {
        vec![Span::styled("Fetching…", Style::default().fg(accent()))]
    } else if let Some(lyrics) = &app.lyrics {
        vec![
            section_chip(lyrics.provider.label()),
            Span::raw("  "),
            Span::styled(
                format!(
                    "{} lines  ·  offset {:+}ms",
                    lyrics.lines.len(),
                    app.lyrics_offset_ms
                ),
                Style::default().fg(text_muted()),
            ),
        ]
    } else {
        vec![Span::styled(
            "No provider",
            Style::default().fg(text_muted()),
        )]
    };
    frame.render_widget(
        Paragraph::new(Line::from(footer)).style(Style::default().bg(surface())),
        rows[3],
    );
}

fn render_search(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let compact = area.height < 10;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(if compact { 1 } else { 3 }),
            Constraint::Min(1),
        ])
        .split(area);
    let sort_label = match app.search_sort {
        spotuify_protocol::SearchSortData::Relevance => "Relevance",
        spotuify_protocol::SearchSortData::Name => "Name",
        spotuify_protocol::SearchSortData::Duration => "Duration",
        spotuify_protocol::SearchSortData::Artist => "Artist",
        spotuify_protocol::SearchSortData::Date => "Date",
    };
    let filter_label = app
        .search_kind_filter
        .as_ref()
        .map_or("All", |kind| kind.label());
    let prompt = if app.search_input_active {
        "Enter search  ·  Esc cancel".to_string()
    } else {
        format!("S sort: {sort_label}  ·  T type: {filter_label}")
    };
    let input_style = if app.search_input_active {
        Style::default().fg(text()).bg(surface())
    } else {
        Style::default().fg(text_muted()).bg(surface())
    };
    let mut input = Paragraph::new(Line::from(vec![
        Span::styled("/ ", Style::default().fg(accent())),
        Span::styled(&app.search_query, Style::default().fg(text())),
        Span::styled(format!("  {prompt}"), Style::default().fg(text_muted())),
    ]))
    .style(input_style);
    if !compact {
        input = input.block(panel_block(" Search "));
    }
    frame.render_widget(input, rows[0]);
    let items = app.visible_items();
    let title = if app.is_searching {
        " Results  searching... ".to_string()
    } else {
        area_title(" Results ", items.len())
    };
    if items.is_empty() && app.is_searching {
        // First pages are still streaming in — skeletons, not the
        // empty-state copy (waiting and no-results must look different).
        let block = crate::widgets::style::card_block(&title);
        let inner = pad_pane_top(block.inner(rows[1]));
        frame.render_widget(block, rows[1]);
        frame.render_widget(
            Paragraph::new(crate::widgets::skeleton::skeleton_rows(
                ((inner.height as usize) / 2).min(5),
                inner.width,
            ))
            .style(Style::default().bg(surface())),
            inner,
        );
    } else if items.is_empty() {
        render_media_list(frame, title, &items, app.selected, app, rows[1], true);
    } else {
        let artwork = app.selected_artwork_subject();
        let (results_area, preview_area) = split_art_preview_area(rows[1], artwork.as_ref());
        render_search_groups(frame, app, &items, results_area);
        if let (Some(subject), Some(preview_area)) = (artwork.as_ref(), preview_area) {
            render_artwork_preview(frame, app, subject, preview_area);
        }
    }
}

fn render_search_groups(frame: &mut Frame<'_>, app: &App, items: &[MediaItem], area: Rect) {
    use crate::widgets::style::focused_card_block;

    let kinds = [
        (MediaKind::Track, "Tracks"),
        (MediaKind::Artist, "Artists"),
        (MediaKind::Album, "Albums"),
        (MediaKind::Playlist, "Playlists"),
        (MediaKind::Show, "Podcasts"),
        (MediaKind::Episode, "Episodes"),
    ];
    let Some(selected) = items.get(app.selected).or_else(|| items.first()) else {
        return;
    };
    let active_kind = &selected.kind;
    let active_title = kinds
        .iter()
        .find(|(kind, _)| kind == active_kind)
        .map_or("Results", |(_, title)| *title);
    let mut tab_lines = vec![Line::default()];
    let mut tab_width = 0u16;
    let mut tab_hits = Vec::new();
    for (kind, label) in kinds {
        // Short terminals keep the active type and its Tab shortcut visible;
        // the list gets the rows that six wrapped labels would otherwise use.
        if area.height < 9 && &kind != active_kind {
            continue;
        }
        let Some(first_index) = items.iter().position(|item| item.kind == kind) else {
            continue;
        };
        let count = items.iter().filter(|item| item.kind == kind).count();
        let label = format!(" {label} {count} ");
        let width = label.len() as u16;
        if tab_width > 0 && tab_width.saturating_add(width) > area.width {
            tab_lines.push(Line::default());
            tab_width = 0;
        }
        let style = if &kind == active_kind {
            Style::default()
                .fg(accent_foreground())
                .bg(accent())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(text_muted()).bg(surface())
        };
        let tab_row = tab_lines.len() as u16 - 1;
        tab_hits.push((tab_width, tab_row, width.min(area.width), first_index));
        tab_lines
            .last_mut()
            .expect("tab row")
            .spans
            .push(Span::styled(label, style));
        tab_width = tab_width.saturating_add(width);
    }
    // One result list keeps titles readable and leaves a single selection to
    // follow. Type tabs wrap instead of dividing a small terminal into cards.
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(tab_lines.len() as u16),
            Constraint::Min(3),
        ])
        .split(area);
    frame.render_widget(Paragraph::new(tab_lines), rows[0]);
    for (x, y, width, index) in tab_hits {
        if y < rows[0].height {
            app.hit_map.borrow_mut().push(
                Rect::new(rows[0].x + x, rows[0].y + y, width, 1),
                crate::hit::HitTarget::Row { index },
            );
        }
    }
    let group_indices = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| (&item.kind == active_kind).then_some(index))
        .collect::<Vec<_>>();
    let group_items = group_indices
        .iter()
        .map(|index| items[*index].clone())
        .collect::<Vec<_>>();
    let selected_index = group_indices
        .iter()
        .position(|index| *index == app.selected)
        .unwrap_or(0);
    let title = format!(" {}  {}  ·  Tab types ", active_title, group_items.len());
    let block = focused_card_block(&title);
    let inner = block.inner(rows[1]);
    let inner = if inner.height > 3 {
        pad_pane_top(inner)
    } else {
        inner
    };
    frame.render_widget(block, rows[1]);
    let footer = app.search_panes.get(active_kind).and_then(|pane| {
        if pane.loading {
            Some(Span::styled("Loading more…", Style::default().fg(accent())))
        } else if let Some(error) = pane.error.as_deref() {
            Some(Span::styled(
                format!("! {error}"),
                Style::default().fg(warn()),
            ))
        } else if pane.exhausted {
            Some(Span::styled(
                "End of results",
                Style::default().fg(text_muted()),
            ))
        } else {
            None
        }
    });
    render_media_rows(
        frame,
        app,
        &group_items,
        selected_index,
        inner,
        footer,
        Some(&group_indices),
    );
}

/// Register the visible rows of a just-rendered item list into the hit
/// map so mouse clicks resolve against what was actually drawn.
/// `index_for` maps the local (pane) item position to the screen's
/// selection-space index; return `None` to leave a row unclickable.
fn register_row_hits(
    app: &App,
    inner: Rect,
    first_visible: usize,
    len: usize,
    rows_per_item: u16,
    index_for: impl Fn(usize) -> Option<usize>,
) {
    if inner.width == 0 || inner.height == 0 || rows_per_item == 0 {
        return;
    }
    let mut map = app.hit_map.borrow_mut();
    for i in first_visible..len {
        let offset_rows = ((i - first_visible) as u16).saturating_mul(rows_per_item);
        if offset_rows >= inner.height {
            break;
        }
        let y = inner.y + offset_rows;
        let height = rows_per_item.min(inner.height - offset_rows);
        if let Some(index) = index_for(i) {
            map.push(
                Rect::new(inner.x, y, inner.width, height),
                crate::hit::HitTarget::Row { index },
            );
        }
    }
}

/// Renders just the rows of a media list into a pre-sized inner rect,
/// without drawing its own block. Used by `render_search_groups` where
/// the results pane already supplies its own border and title.
///
/// Each item occupies TWO terminal rows: name on the first, subtitle
/// (artist) + context (album/show) on the second. Matches the convention
/// used by `media_item_with` in queue/library views so tracks with the
/// same title but different artists are visually distinguishable.
/// `hit_remap` maps pane positions to the screen's selection-space
/// indices for the hit map (None = identity).
fn render_media_rows(
    frame: &mut Frame<'_>,
    app: &App,
    items: &[MediaItem],
    selected: usize,
    area: Rect,
    footer: Option<Span<'_>>,
    hit_remap: Option<&[usize]>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    if items.is_empty() {
        let placeholder = match footer {
            Some(span) => span,
            None => Span::styled("no results", Style::default().fg(text_muted())),
        };
        frame.render_widget(
            Paragraph::new(placeholder).style(Style::default().bg(surface())),
            area,
        );
        return;
    }
    // Reserve the bottom row for the pane footer (↓ loading more… or
    // — end —) when present. The rows area shrinks by one; items
    // window calculation uses the shrunken height.
    let (rows_area, footer_area) = if footer.is_some() && area.height >= 2 {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(area);
        (split[0], Some(split[1]))
    } else {
        (area, None)
    };
    // Each item is 2 rows; the visible item count is the area's height
    // halved. At least 1 so a 1-row card still shows the top item's name.
    let rows_per_item = 2usize;
    let visible_items = ((rows_area.height as usize) / rows_per_item).max(1);
    // A list without a selection starts at the top instead of anchoring
    // the sentinel value to the bottom through saturating arithmetic.
    let start =
        if selected == usize::MAX || selected < visible_items / 2 || items.len() <= visible_items {
            0
        } else {
            selected
                .saturating_sub(visible_items / 2)
                .min(items.len().saturating_sub(visible_items))
        };
    let mut lines: Vec<Line<'_>> = Vec::with_capacity(visible_items * rows_per_item);
    for (i, item) in items.iter().enumerate().skip(start).take(visible_items) {
        let is_sel = i == selected;
        let marker = if app.marked_uris.contains(&item.uri) {
            Span::styled(
                "●",
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            )
        } else if is_sel {
            Span::styled(
                "▌",
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw(" ")
        };
        let name_style = if is_sel {
            Style::default().fg(accent()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(text()).add_modifier(Modifier::BOLD)
        };
        // Line 1: marker + name. Reserve 4 cols for marker + spacing.
        let name_budget = area.width.saturating_sub(4) as usize;
        let truncated_name = truncate_media_row(&item.name, name_budget);
        lines.push(Line::from(vec![
            marker,
            Span::raw(" "),
            Span::styled(truncated_name, name_style),
        ]));
        // Line 2: indent + subtitle (artist) + context suffix (album).
        // Context suffix is empty for items without a context.
        let detail_budget = area.width.saturating_sub(4) as usize;
        let suffix = truncate_media_row(&context_suffix(item), detail_budget / 2);
        let subtitle_budget = detail_budget.saturating_sub(Span::raw(&suffix).width());
        let truncated_subtitle = truncate_media_row(&item.subtitle, subtitle_budget);
        lines.push(Line::from(vec![
            Span::raw("   "),
            Span::styled(truncated_subtitle, Style::default().fg(text_muted())),
            Span::styled(suffix, Style::default().fg(text_muted())),
        ]));
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(surface())),
        rows_area,
    );
    register_row_hits(
        app,
        rows_area,
        start,
        items.len(),
        rows_per_item as u16,
        |i| hit_remap.map_or(Some(i), |map| map.get(i).copied()),
    );
    if let (Some(footer_rect), Some(footer_span)) = (footer_area, footer) {
        frame.render_widget(
            Paragraph::new(footer_span).style(Style::default().bg(surface())),
            footer_rect,
        );
    }
}

// Search rows budget terminal cells; slicing codepoints can split combining
// marks or leave wide titles consuming the artist's reserved space.
fn truncate_media_row(value: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    let span = Span::raw(value);
    if span.width() <= max_cells {
        return value.to_string();
    }
    let mut remaining = max_cells - 1;
    let mut truncated = String::new();
    for grapheme in span.styled_graphemes(Style::default()) {
        let width = Span::raw(grapheme.symbol).width();
        if width > remaining {
            break;
        }
        truncated.push_str(grapheme.symbol);
        remaining -= width;
    }
    truncated.push('…');
    truncated
}

fn render_library(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    use crate::widgets::style::card_block;

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(area);
    render_filter_bar(frame, app, " Library Filter ", rows[0]);
    let items = app.visible_items();

    // Empty-state branch: spinner + reassurance. Auto-sync owned by
    // the daemon means the user just waits.
    if items.is_empty() {
        let block = card_block("Library");
        let inner = block.inner(rows[1]);
        frame.render_widget(block, rows[1]);
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(vec![
                    Span::styled(
                        format!(" {spinner} "),
                        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "Fetching your library…",
                        Style::default().fg(text()).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(Span::styled(
                    "The daemon syncs tracks, albums, and artists in the background.",
                    Style::default().fg(text_muted()),
                )),
            ])
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }

    let artwork = app.selected_artwork_subject();
    let (list_area, preview_area) = split_art_preview_area(rows[1], artwork.as_ref());
    let indices = (0..items.len()).collect::<Vec<_>>();
    render_library_section(
        frame,
        &format!("Music  {}", items.len()),
        &items,
        items.get(app.selected).map(|item| item.uri.as_str()),
        true,
        app,
        list_area,
        &indices,
    );
    if let (Some(subject), Some(preview_area)) = (artwork.as_ref(), preview_area) {
        render_artwork_preview(frame, app, subject, preview_area);
    }
}

fn render_podcasts(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    use crate::widgets::style::card_block;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(area);
    render_filter_bar(frame, app, " Podcast Filter ", rows[0]);
    let items = app.visible_items();

    if let Some(name) = app.selected_podcast_show_name.as_deref() {
        let block = card_block(&format!("{name} · Episodes · press b to go back"));
        let inner = block.inner(rows[1]);
        frame.render_widget(block, rows[1]);
        if items.is_empty() {
            let message = app
                .podcasts_error
                .as_deref()
                .unwrap_or(if app.podcasts_loading {
                    "Loading episodes…"
                } else {
                    "No episodes available."
                });
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    message.to_string(),
                    Style::default().fg(text_muted()),
                )))
                .style(Style::default().bg(surface())),
                inner,
            );
            return;
        }
        let list = List::new(
            items
                .iter()
                .map(|item| media_item(item, app.marked_uris.contains(&item.uri)))
                .collect::<Vec<_>>(),
        )
        .highlight_style(
            Style::default()
                .fg(accent_foreground())
                .bg(accent())
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌")
        .style(Style::default().bg(surface()));
        let mut state = ListState::default();
        state.select((app.selected < items.len()).then_some(app.selected));
        frame.render_stateful_widget(list, inner, &mut state);
        register_row_hits(app, inner, state.offset(), items.len(), 2, Some);
        return;
    }

    let artwork = app.selected_artwork_subject();
    let (list_area, preview_area) = split_art_preview_area(rows[1], artwork.as_ref());
    let indices = (0..items.len()).collect::<Vec<_>>();
    render_library_section(
        frame,
        &format!("Podcasts  {} · Enter open", items.len()),
        &items,
        items.get(app.selected).map(|item| item.uri.as_str()),
        true,
        app,
        list_area,
        &indices,
    );
    if let (Some(subject), Some(preview_area)) = (artwork.as_ref(), preview_area) {
        render_artwork_preview(frame, app, subject, preview_area);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_library_section(
    frame: &mut Frame<'_>,
    title: &str,
    items: &[MediaItem],
    selected_uri: Option<&str>,
    focused: bool,
    app: &App,
    area: Rect,
    hit_remap: &[usize],
) {
    use crate::widgets::style::{card_block, focused_card_block};
    let block = if focused {
        focused_card_block(title)
    } else {
        card_block(title)
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                if title.starts_with("Podcasts") {
                    "No subscribed podcasts."
                } else if title.starts_with("Episodes") {
                    "No episodes available."
                } else {
                    "No saved music yet."
                },
                Style::default().fg(text_muted()),
            )))
            .style(Style::default().bg(surface())),
            inner,
        );
        return;
    }
    let list_items: Vec<ListItem<'_>> = items
        .iter()
        .map(|item| media_item(item, app.marked_uris.contains(&item.uri)))
        .collect();
    let local_selected = selected_uri.and_then(|uri| items.iter().position(|i| i.uri == uri));
    let list = List::new(list_items)
        .highlight_style(
            Style::default()
                .fg(accent_foreground())
                .bg(accent())
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌")
        .style(Style::default().bg(surface()));
    let mut state = ListState::default();
    state.select(local_selected);
    frame.render_stateful_widget(list, inner, &mut state);
    // `state.offset()` is the widget-computed scroll position — the
    // hit map gets the rows that were ACTUALLY drawn.
    register_row_hits(app, inner, state.offset(), items.len(), 2, |i| {
        hit_remap.get(i).copied()
    });
}

fn render_playlists(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    use crate::widgets::style::card_block;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(area);
    render_filter_bar(frame, app, " Playlist Filter ", rows[0]);

    if let Some(name) = app.selected_playlist_name.as_deref() {
        // Inside-a-playlist view: card with the playlist name as the
        // chip + the track list as the body. `b` to go back is one of
        // the hint-bar shortcuts so we don't need to crowd the title.
        let block = card_block(&format!("{name}  ·  press b to go back"));
        let inner = block.inner(rows[1]);
        frame.render_widget(block, rows[1]);
        let items = app.visible_items();
        if items.is_empty() {
            let message = if app.is_liked_songs_open() {
                "No liked songs yet."
            } else {
                "Loading tracks…"
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    message,
                    Style::default().fg(text_muted()),
                )))
                .style(Style::default().bg(surface())),
                inner,
            );
            return;
        }
        let occurrences = app.visible_playlist_occurrences();
        let list = List::new(
            items
                .iter()
                .enumerate()
                .map(|(visible_position, item)| {
                    let marked = if app.is_liked_songs_open() {
                        app.marked_uris.contains(&item.uri)
                    } else {
                        app.playlist_marks_playlist_id == app.selected_playlist_id
                            && occurrences
                                .get(visible_position)
                                .is_some_and(|(position, _)| {
                                    app.playlist_marked_positions.contains(position)
                                })
                    };
                    media_item(item, marked)
                })
                .collect::<Vec<_>>(),
        )
        .highlight_style(
            Style::default()
                .fg(accent_foreground())
                .bg(accent())
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌")
        .style(Style::default().bg(surface()));
        let mut state = ListState::default();
        state.select(if app.selected >= items.len() {
            None
        } else {
            Some(app.selected)
        });
        frame.render_stateful_widget(list, inner, &mut state);
        register_row_hits(app, inner, state.offset(), items.len(), 2, Some);
    } else {
        let playlists = app.filtered_playlists();
        let artwork = app.selected_artwork_subject();
        let (list_area, preview_area) = split_art_preview_area(rows[1], artwork.as_ref());
        render_playlist_list(frame, app, &playlists, app.playlist_selected, list_area);
        if let (Some(subject), Some(preview_area)) = (artwork.as_ref(), preview_area) {
            render_artwork_preview(frame, app, subject, preview_area);
        }
    }
}

fn render_filter_bar(frame: &mut Frame<'_>, app: &App, title: &str, area: Rect) {
    let style = if app.list_filter_active {
        Style::default().fg(text()).bg(surface())
    } else {
        Style::default().fg(text_muted()).bg(surface())
    };
    let prompt = if app.list_filter_active {
        "type to filter current list"
    } else {
        "Ctrl-f filters this list only"
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("filter ", Style::default().fg(accent())),
            Span::styled(&app.list_filter_query, Style::default().fg(text())),
            Span::styled(format!("  {prompt}"), Style::default().fg(text_muted())),
        ]))
        .block(panel_block(title))
        .style(style),
        area,
    );
}

fn render_diagnostics(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::widgets::style::{card_block, section_chip, state_chip, StateRole};

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(area);

    // ===== Left card: health + findings =====
    let left_block = card_block("Diagnostics");
    let left_inner = left_block.inner(columns[0]);
    frame.render_widget(left_block, columns[0]);
    let mut left = Vec::new();
    if let Some(report) = &app.diagnostics_report {
        left.push(Line::from(vec![
            section_chip("Health"),
            Span::raw(" "),
            state_chip(
                report.health_class.as_str(),
                if report.healthy {
                    StateRole::Active
                } else {
                    StateRole::Error
                },
            ),
        ]));
        left.push(Line::from(""));
        left.push(Line::from(vec![
            Span::styled("Daemon   ", Style::default().fg(text_muted())),
            Span::styled(
                format!(
                    "pid {:?}, uptime {:?}s",
                    report.daemon.daemon_pid, report.daemon.uptime_secs
                ),
                Style::default().fg(text()),
            ),
        ]));
        left.push(Line::from(vec![
            Span::styled("Auth     ", Style::default().fg(text_muted())),
            Span::styled(&report.keychain_token.message, Style::default().fg(text())),
        ]));
        left.push(Line::from(vec![
            Span::styled("Logs     ", Style::default().fg(text_muted())),
            Span::styled(&report.logs_path, Style::default().fg(text())),
        ]));
        left.push(Line::from(""));
        left.push(Line::from(vec![
            section_chip("Findings"),
            Span::raw(" "),
            state_chip(
                &format!("{}", report.findings.len()),
                if report.findings.is_empty() {
                    StateRole::Active
                } else {
                    StateRole::Warn
                },
            ),
        ]));
        if report.findings.is_empty() {
            left.push(Line::from(Span::styled(
                "Nothing to flag.",
                Style::default().fg(accent()),
            )));
        } else {
            left.extend(report.findings.iter().take(6).map(|finding| {
                Line::from(vec![
                    Span::styled("• ", Style::default().fg(warn())),
                    Span::styled(&finding.message, Style::default().fg(text())),
                ])
            }));
        }
    } else {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        left.push(Line::from(vec![
            Span::styled(
                format!(" {spinner} "),
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Loading doctor…",
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            ),
        ]));
        left.push(Line::from(Span::styled(
            "Auto-fetching the daemon report, cache stats, and recent logs.",
            Style::default().fg(text_muted()),
        )));
    }
    frame.render_widget(
        Paragraph::new(left)
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
        left_inner,
    );

    // ===== Right card: cache + logs + ops =====
    let right_block = card_block("Cache · Logs · Operations");
    let right_inner = right_block.inner(columns[1]);
    frame.render_widget(right_block, columns[1]);

    let mut right = Vec::new();
    if let Some(status) = &app.cache_status {
        right.push(Line::from(vec![section_chip("Cache / Index")]));
        right.push(Line::from(format!("  media items: {}", status.media_items)));
        right.push(Line::from(format!(
            "  library items: {}",
            status.library_items
        )));
        right.push(Line::from(format!("  playlists: {}", status.playlists)));
        right.push(Line::from(format!(
            "  playlist items: {}",
            status.playlist_items
        )));
        right.push(Line::from(format!(
            "  index docs: {}",
            status.index_documents
        )));
        right.push(Line::from(format!(
            "  lyrics: {} cached / {} offsets",
            status.lyrics_cache, status.lyrics_offsets
        )));
        if !status.cover_cache_path.is_empty() {
            right.push(Line::from(format!(
                "  cover cache: {} files / {} bytes",
                status.cover_cache_files, status.cover_cache_bytes
            )));
            right.push(Line::from(format!(
                "  cover ttl: {} days",
                status.cover_cache_ttl_secs / 86_400
            )));
        }
        right.push(Line::from(""));
    }

    let log_lines = app.filtered_diagnostics_logs();
    right.push(Line::from(if app.list_filter_query.is_empty() {
        vec![
            section_chip("Recent Logs"),
            Span::raw(" "),
            Span::styled(
                format!("({})", log_lines.len()),
                Style::default().fg(text_muted()),
            ),
            Span::styled("  ·  Ctrl-f filter", Style::default().fg(text_muted())),
        ]
    } else {
        vec![
            section_chip("Recent Logs"),
            Span::raw(" "),
            Span::styled(
                format!("matching `{}`", app.list_filter_query),
                Style::default().fg(accent()),
            ),
        ]
    }));
    if log_lines.is_empty() {
        right.push(Line::from(Span::styled(
            if app.diagnostics_logs.is_empty() {
                "  no logs loaded yet — auto-fetch in progress"
            } else {
                "  no matching logs"
            },
            Style::default().fg(text_muted()),
        )));
    } else {
        let visible_count = 12usize;
        let start = app
            .selected
            .min(log_lines.len().saturating_sub(visible_count));
        let end = (start + visible_count).min(log_lines.len());
        for (offset, line) in log_lines[start..end].iter().enumerate() {
            let index = start + offset;
            right.push(format_log_line(line, index == app.selected));
        }
    }

    right.push(Line::from(""));
    right.push(Line::from(vec![
        section_chip("Operations"),
        Span::styled("  ·  u to undo selected", Style::default().fg(text_muted())),
    ]));
    if app.operations.is_empty() {
        right.push(Line::from(Span::styled(
            "  no recorded operations yet",
            Style::default().fg(text_muted()),
        )));
    } else {
        for (i, op) in app.operations.iter().take(20).enumerate() {
            let cursor = if i == app.operations_cursor {
                Span::styled(
                    "▌ ",
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                )
            } else {
                Span::raw("  ")
            };
            let status_chip = match op.status.label() {
                "Confirmed" | "confirmed" | "ok" => state_chip("ok", StateRole::Active),
                "Failed" | "failed" => state_chip("fail", StateRole::Error),
                "Pending" | "pending" => state_chip("pending", StateRole::Warn),
                other => state_chip(other, StateRole::Idle),
            };
            let summary = format!(
                " {:<16}  {}",
                op.kind.label(),
                op.subject_uris.first().map_or("-", String::as_str),
            );
            right.push(Line::from(vec![
                cursor,
                status_chip,
                Span::styled(summary, Style::default().fg(text())),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(right)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(text()).bg(surface())),
        right_inner,
    );
}

/// Parse a recent-log line for its severity prefix (`ERROR`/`WARN`/
/// `INFO`/`DEBUG`) and turn it into a coloured chip plus the rest of
/// the message. `selected = true` flips the row to inverted.
fn format_log_line(line: &str, selected: bool) -> Line<'static> {
    use crate::widgets::style::state_chip;
    let (level, role, rest) = classify_log(line);
    let chip = state_chip(level, role);
    let mut spans = vec![
        if selected {
            Span::styled(
                "▌ ",
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw("  ")
        },
        chip,
        Span::raw(" "),
    ];
    let body_style = if selected {
        Style::default().fg(text()).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(text())
    };
    spans.push(Span::styled(rest.to_string(), body_style));
    Line::from(spans)
}

fn classify_log(line: &str) -> (&'static str, crate::widgets::style::StateRole, &str) {
    use crate::widgets::style::StateRole;
    let upper = line.to_ascii_uppercase();
    if upper.contains("ERROR") {
        ("ERR", StateRole::Error, line)
    } else if upper.contains("WARN") {
        ("WRN", StateRole::Warn, line)
    } else if upper.contains("DEBUG") {
        ("DBG", StateRole::Idle, line)
    } else if upper.contains("TRACE") {
        ("TRC", StateRole::Idle, line)
    } else {
        ("INF", StateRole::Accent, line)
    }
}

// `health_style`: replaced by `state_chip(... , StateRole::Active|Error)`.

fn render_command_palette(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{
        button_chip, focused_card_block, key_chip, state_chip, ButtonRole, StateRole,
    };
    let area = centered_rect(82, 60, area);
    let block = focused_card_block(&format!(
        "Command Palette  ·  {}",
        app.command_palette.context.label()
    ));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    // Input row with cursor block.
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " › ",
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                app.command_palette.input.clone(),
                Style::default().fg(text()),
            ),
            Span::styled(
                "▍",
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            ),
        ]))
        .style(Style::default().bg(surface())),
        rows[0],
    );

    let commands = app.command_palette.visible_commands();
    let items: Vec<ListItem<'_>> = commands
        .iter()
        .map(|command| {
            ListItem::new(Line::from(vec![
                Span::raw(" "),
                key_chip(command.shortcut),
                Span::raw("  "),
                Span::styled(
                    command.label.to_string(),
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                state_chip(command.category, StateRole::Accent),
            ]))
        })
        .collect();
    let mut state = ListState::default();
    state.select(if items.is_empty() {
        None
    } else {
        Some(app.command_palette.selected.min(items.len() - 1))
    });
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(
                Style::default()
                    .fg(accent_foreground())
                    .bg(accent())
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▌")
            .style(Style::default().bg(surface())),
        rows[1],
        &mut state,
    );

    // Footer with action chips.
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            button_chip("Enter run", ButtonRole::Affirm),
            Span::raw("  "),
            Span::styled("↑/↓ move", Style::default().fg(text_muted())),
            Span::raw("  "),
            Span::styled("Esc close", Style::default().fg(text_muted())),
        ]))
        .style(Style::default().bg(surface())),
        rows[2],
    );
}

fn render_error_modal(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{button_chip, ButtonRole};
    let Some(error) = &app.error else {
        return;
    };
    // Categorise the error so the title chip carries a glyph users
    // can recognise at a distance.
    let upper = error.to_ascii_uppercase();
    // `scope X required` is what Spotify's API returns on 403 missing
    // permissions, surfaced via `SpotifyError::Forbidden`. Match it
    // explicitly so the user sees the recovery path even when the
    // literal "403" never appears in the wrapped error.
    // True scope/auth issue: Spotify literally said "scope" or it's a
    // 401. These the user can fix with logout + login.
    let scope_drift = upper.contains("SCOPE") && upper.contains("REQUIRED");
    let is_auth = scope_drift
        || upper.contains("401")
        || upper.contains("UNAUTH")
        || upper.contains("MISSING THE")
        || upper.contains("INSUFFICIENT");
    // Spotify locked editorial / algorithmic playlists (Daily Mix,
    // Discover Weekly, Made For You, Spotify-curated mood pages, etc.)
    // behind a "first-party only" wall in Nov 2024. No scope unlocks
    // them; the endpoint just returns 403.
    let is_curated_playlist = upper.contains("403")
        && upper.contains("PLAYLISTS/")
        && (upper.contains("/TRACKS") || upper.contains("FORBIDDEN"));
    let (icon, title_chip_bg, hint) = if is_auth {
        (
            banner_glyph(BannerGlyph::Lock),
            danger(),
            "Your provider token is missing a permission. Quit, run `spotuify logout && spotuify login`, then restart.",
        )
    } else if is_curated_playlist {
        (
            banner_glyph(BannerGlyph::Lock),
            warn(),
            "This provider-managed playlist does not expose its tracks to third-party apps. Your own playlists may still work.",
        )
    } else if upper.contains("403") || upper.contains("FORBIDDEN") {
        (
            banner_glyph(BannerGlyph::Lock),
            warn(),
            "The provider refused this request. Common causes: plan restrictions, restricted content, or no active playback device.",
        )
    } else if upper.contains("411") {
        (
            "⚡",
            danger(),
            "The provider rejected the request body. This is an internal bug — please file an issue.",
        )
    } else if upper.contains("5") && upper.contains("API") {
        (
            "✖",
            danger(),
            "Provider server error. Retry; if it persists check the provider status page.",
        )
    } else if upper.contains("NETWORK") || upper.contains("TIMED OUT") || upper.contains("DNS") {
        (
            device_kind_glyph("cast"),
            warn(),
            "Network blip. The daemon will keep retrying in the background.",
        )
    } else {
        ("⚠", warn(), "Hit Esc to dismiss and try again.")
    };

    let area = centered_rect(72, 36, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(
            Style::default()
                .fg(title_chip_bg)
                .add_modifier(Modifier::BOLD),
        )
        .title(Span::styled(
            format!(" {icon}  Action failed "),
            Style::default()
                .fg(contrast_fg())
                .bg(title_chip_bg)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(inner);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(text()).add_modifier(Modifier::BOLD),
        )))
        .wrap(Wrap { trim: true })
        .style(Style::default().bg(surface())),
        rows[1],
    );

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default().fg(text_muted()),
        )))
        .wrap(Wrap { trim: true })
        .style(Style::default().bg(surface())),
        rows[2],
    );

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            button_chip("Esc dismiss", ButtonRole::Cancel),
            Span::raw("   "),
            Span::styled("? help", Style::default().fg(text_muted())),
        ]))
        .style(Style::default().bg(surface())),
        rows[3],
    );
}

fn render_media_list(
    frame: &mut Frame<'_>,
    title: String,
    items: &[MediaItem],
    selected: usize,
    app: &App,
    area: Rect,
    register_hits: bool,
) {
    if items.is_empty() {
        let message = empty_media_state(app);
        frame.render_widget(
            Paragraph::new(message)
                .block(panel_block(&title))
                .wrap(Wrap { trim: true })
                .style(Style::default().fg(text_muted()).bg(surface())),
            area,
        );
        return;
    }
    let now_playing_uri = app.playback.item.as_ref().map(|i| i.uri.as_str());
    let rows = items
        .iter()
        .map(|item| {
            media_item_with(
                item,
                app.marked_uris.contains(&item.uri),
                now_playing_uri == Some(item.uri.as_str()),
                now_playing_rail(),
            )
        })
        .collect::<Vec<_>>();
    let list = List::new(rows)
        .block(panel_block(&title))
        .highlight_style(
            // The soft accent keeps the family but stops the selection
            // chip from looking like a second seeker bar.
            Style::default()
                .fg(text())
                .bg(soft_accent())
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(" ")
        .style(Style::default().bg(surface()));
    let mut state = ListState::default();
    state.select(if items.is_empty() || selected >= items.len() {
        None
    } else {
        Some(selected)
    });
    frame.render_stateful_widget(list, area, &mut state);
    if register_hits {
        // The list draws inside its own panel block.
        let inner = panel_block(&title).inner(area);
        register_row_hits(app, inner, state.offset(), items.len(), 2, Some);
    }
}

fn render_playlist_list(
    frame: &mut Frame<'_>,
    app: &App,
    playlists: &[Playlist],
    selected: usize,
    area: Rect,
) {
    use crate::widgets::style::card_block;
    let liked_count = app.liked_songs_items().len();
    let total = playlists.len() + 1;
    // Tabular layout so the right side of the screen isn't dead space.
    // Columns: art marker · name · owner · track count. A blank spacer
    // row between playlists gives the same breathing room the devices
    // table uses without making every row a 2-line stack.
    let mut table_rows: Vec<ratatui::widgets::Row<'_>> = vec![
        ratatui::widgets::Row::new(vec![
            ratatui::widgets::Cell::from(Line::from(Span::styled(
                " ♥ ",
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            ))),
            ratatui::widgets::Cell::from(Line::from(Span::styled(
                "Liked Songs",
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            ))),
            ratatui::widgets::Cell::from(Line::from(Span::styled(
                "Your Library",
                Style::default().fg(text_muted()),
            ))),
            ratatui::widgets::Cell::from(Line::from(Span::styled(
                format!("{liked_count} tracks"),
                Style::default().fg(text_muted()),
            ))),
        ]),
        ratatui::widgets::Row::new(Vec::<&str>::new()),
    ];
    table_rows.extend(playlists.iter().flat_map(|playlist| {
        let marker = if playlist.image_url.is_some() {
            Span::styled(
                " ▣ ",
                Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(" ▢ ", Style::default().fg(text_muted()))
        };
        let row = ratatui::widgets::Row::new(vec![
            ratatui::widgets::Cell::from(Line::from(marker)),
            ratatui::widgets::Cell::from(Line::from(Span::styled(
                playlist.name.clone(),
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            ))),
            ratatui::widgets::Cell::from(Line::from(Span::styled(
                playlist.owner.clone(),
                Style::default().fg(text_muted()),
            ))),
            ratatui::widgets::Cell::from(Line::from(Span::styled(
                format!("{} tracks", playlist.tracks_total),
                Style::default().fg(text_muted()),
            ))),
        ]);
        [row, ratatui::widgets::Row::new(Vec::<&str>::new())]
    }));
    let table = ratatui::widgets::Table::new(
        table_rows,
        [
            Constraint::Length(4),
            Constraint::Min(20),
            Constraint::Length(28),
            Constraint::Length(14),
        ],
    )
    .block(card_block(&format!(
        "Playlists  {}  ·  Enter open · e enqueue · a add",
        total
    )))
    .row_highlight_style(
        Style::default()
            .fg(accent_foreground())
            .bg(accent())
            .add_modifier(Modifier::BOLD),
    )
    .style(Style::default().bg(surface()));
    let mut state = ratatui::widgets::TableState::default();
    // Each playlist occupies two table rows (content + spacer). The
    // selection state must point at the content row so the highlight
    // lands on the right line.
    state.select(Some(selected.min(total - 1) * 2));
    frame.render_stateful_widget(table, area, &mut state);
    // Hit map: each playlist spans its content row + spacer row; the
    // table's offset is in TABLE rows (2 per playlist).
    let inner = card_block("x").inner(area);
    let table_offset = state.offset();
    {
        let mut map = app.hit_map.borrow_mut();
        for index in 0..total {
            let table_row = index * 2;
            if table_row + 1 < table_offset {
                continue;
            }
            let offset_rows = (table_row.saturating_sub(table_offset)) as u16;
            if offset_rows >= inner.height {
                break;
            }
            let height = 2u16.min(inner.height - offset_rows);
            map.push(
                Rect::new(inner.x, inner.y + offset_rows, inner.width, height),
                crate::hit::HitTarget::Row { index },
            );
        }
    }
}

fn split_art_preview_area(area: Rect, artwork: Option<&ArtworkSubject>) -> (Rect, Option<Rect>) {
    if artwork.is_none() || area.width < 92 || area.height < 9 {
        return (area, None);
    }
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(42),
            Constraint::Length(1),
            Constraint::Length(30),
        ])
        .split(area);
    (columns[0], Some(columns[2]))
}

fn render_artwork_preview(
    frame: &mut Frame<'_>,
    app: &mut App,
    subject: &ArtworkSubject,
    area: Rect,
) {
    use crate::widgets::style::card_block;
    let block = card_block("Artwork");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let text_height = inner.height.min(4);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(text_height)])
        .split(inner);
    let art_area = cover_art_rect(rows[0]);

    if subject.image_url.is_some() {
        if let Some(cover) = app.selected_art_cover.as_mut() {
            let image = StatefulImage::default();
            frame.render_stateful_widget(image, art_area, cover);
            if let Some(Err(err)) = cover.last_encoding_result() {
                app.error = Some(err.to_string());
            }
        } else {
            frame.render_widget(
                crate::widgets::album_art::GradientArt::new(&subject.uri)
                    .with_label(subject.label.clone()),
                art_area,
            );
        }
    } else {
        frame.render_widget(
            crate::widgets::album_art::GradientArt::new(&subject.uri)
                .with_label(subject.label.clone()),
            art_area,
        );
    }

    let text_width = rows[1].width.saturating_sub(2) as usize;
    let status = if subject.image_url.is_some() {
        "cover from provider"
    } else {
        "generated fallback"
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                truncate(&subject.title, text_width),
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                truncate(&subject.subtitle, text_width),
                Style::default().fg(text_muted()),
            )),
            Line::from(Span::styled(
                truncate(&subject.detail, text_width),
                Style::default().fg(text_muted()),
            )),
            Line::from(Span::styled(status, Style::default().fg(accent()))),
        ])
        .wrap(Wrap { trim: true })
        .style(Style::default().bg(surface())),
        rows[1],
    );
}

fn empty_media_state(app: &App) -> Vec<Line<'static>> {
    let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
    let spinner_owned = spinner.to_string();
    match app.screen {
        Screen::Search if app.is_searching => vec![
            Line::from(vec![
                Span::styled(format!(" {spinner_owned} "), Style::default().fg(accent()).add_modifier(Modifier::BOLD)),
                Span::styled(
                    "Searching provider and local cache…",
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
                "Local matches surface first; remote results stream in.",
                Style::default().fg(text_muted()),
            )),
        ],
        Screen::Search => vec![
            Line::from(Span::styled(
                "Ready to search.",
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Press / and type an artist, song, album, or playlist.",
                Style::default().fg(accent()),
            )),
            Line::from(Span::styled(
                "Once results land: g t/r/b/p/s/e jumps to Tracks/Artists/Albums/Playlists/Shows/Episodes.",
                Style::default().fg(text_muted()),
            )),
        ],
        Screen::Library => vec![
            Line::from(vec![
                Span::styled(format!(" {spinner_owned} "), Style::default().fg(accent()).add_modifier(Modifier::BOLD)),
                Span::styled(
                    "Fetching your library…",
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
                "It refreshes automatically and stays cached.",
                Style::default().fg(text_muted()),
            )),
        ],
        Screen::Podcasts => vec![
            Line::from(Span::styled(
                "No followed podcasts yet.",
                Style::default().fg(text()).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Follow a show in your provider, then refresh.",
                Style::default().fg(accent()),
            )),
        ],
        Screen::Playlists if app.selected_playlist_id.is_some() => vec![
            Line::from(vec![
                Span::styled(format!(" {spinner_owned} "), Style::default().fg(accent()).add_modifier(Modifier::BOLD)),
                Span::styled(
                    "Loading tracks…",
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
                "Press b to go back.",
                Style::default().fg(text_muted()),
            )),
        ],
        _ => vec![Line::from(Span::styled(
            "Nothing here yet.",
            Style::default().fg(text_muted()),
        ))],
    }
}

fn render_status(frame: &mut Frame<'_>, app: &App, area: Rect) {
    // Status area is 3 rows: top border, ephemeral message row, hint
    // chip row. The hint row is ALWAYS rendered with the current
    // contextual shortcuts so the user can find the next action no
    // matter what else is happening above.
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(border_strong()));
    let inner = block.inner(area);
    frame.render_widget(Block::default().style(Style::default().bg(bg())), area);
    frame.render_widget(block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(inner);

    render_ephemeral_status(frame, app, rows[0]);
    render_hint_bar(frame, app, rows[1]);
}

fn render_ephemeral_status(frame: &mut Frame<'_>, app: &App, area: Rect) {
    use crate::widgets::style::{key_chip, state_chip, StateRole};
    // Real banners win; otherwise surface a pending in-place upgrade as a
    // synthetic `UpdateAvailable` banner so it never clobbers an Auth or
    // rate-limit notice.
    let active_banner: Option<BannerState> = app
        .banner
        .clone()
        .or_else(|| app.update_available.then_some(BannerState::UpdateAvailable));
    if let Some(banner) = &active_banner {
        let (text, color) = banner_message(banner);
        let (icon, role) = match banner {
            BannerState::Auth { .. } => (banner_glyph(BannerGlyph::Lock), StateRole::Error),
            BannerState::RateLimited { .. } => (banner_glyph(BannerGlyph::Timer), StateRole::Warn),
            BannerState::Compat { .. } | BannerState::Deprecated { .. } => {
                (banner_glyph(BannerGlyph::Info), StateRole::Warn)
            }
            BannerState::UpdateAvailable => (banner_glyph(BannerGlyph::Restart), StateRole::Warn),
            BannerState::UpgradeAvailable { .. } => {
                (banner_glyph(BannerGlyph::Download), StateRole::Warn)
            }
            BannerState::AuthMigration { .. } => (banner_glyph(BannerGlyph::Key), StateRole::Warn),
        };
        // Build a single line: severity chip · message · action chip
        // (when the banner names a recovery key).
        let mut spans: Vec<Span<'static>> = vec![
            state_chip(icon, role),
            Span::raw("  "),
            Span::styled(
                text,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
        ];
        if matches!(
            banner,
            BannerState::Auth {
                kind: spotuify_protocol::AuthErrorKind::ScopeReauthRequired
            }
        ) {
            spans.push(Span::raw("  "));
            spans.push(key_chip("R"));
            spans.push(Span::styled(" re-auth", Style::default().fg(text_muted())));
        }
        if matches!(banner, BannerState::UpdateAvailable) {
            spans.push(Span::raw("  "));
            spans.push(key_chip("R"));
            spans.push(Span::styled(" restart", Style::default().fg(text_muted())));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(bg())),
            area,
        );
        return;
    }
    if !app.pending_receipts.is_empty() {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        let first = &app.pending_receipts[0].action;
        let len = app.pending_receipts.len();
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {spinner} "),
                    Style::default()
                        .fg(warn())
                        .bg(bg())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{len} pending: {first}"),
                    Style::default().fg(warn()),
                ),
            ]))
            .style(Style::default().bg(bg())),
            area,
        );
        return;
    }
    if let Some(toast) = &app.toast {
        let (glyph, color) = match toast.kind {
            ToastKind::Success => (" ✓ ", success()),
            ToastKind::Error => (" ✗ ", danger()),
            ToastKind::Info => (" • ", warn()),
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    glyph,
                    Style::default()
                        .fg(contrast_fg())
                        .bg(color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(toast.message.clone(), Style::default().fg(color)),
            ]))
            .style(Style::default().bg(bg())),
            area,
        );
        return;
    }
    if app.is_syncing {
        let spinner = spinner_frame(app.last_progress_tick.elapsed().as_millis() / 80);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {spinner} "),
                    Style::default()
                        .fg(accent())
                        .bg(bg())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "Syncing provider… Ctrl+C quits",
                    Style::default().fg(accent()),
                ),
            ]))
            .style(Style::default().bg(bg())),
            area,
        );
        return;
    }
    // No ephemeral message: leave the row blank but keep the area
    // background consistent so the layout doesn't shift.
    frame.render_widget(Paragraph::new("").style(Style::default().bg(bg())), area);
}

fn render_hint_bar(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let mut hints =
        crate::tui_actions::top_hints(app.current_action_context(), app.selected_count());
    // Filter out actions that don't apply to the focused item's kind
    // — e.g. queue/like/add-to-playlist don't work on an Artist URI.
    let focused_kind = current_focused_kind(app);
    hints.retain(|hint| {
        app.action_supported(hint.id) && action_applies_to_kind(hint.id, focused_kind.as_ref())
    });
    if app.selected_count() == 0 && focused_kind == Some(MediaKind::Playlist) {
        for hint in &mut hints {
            if hint.id == crate::tui_actions::TuiAction::QueueSelection {
                hint.label = "Queue playlist";
            }
        }
    }
    if hints.is_empty() {
        return;
    }
    // Width-aware: `top_hints` returns the context's full keymap in
    // priority order with Help last. Fit as many as the row allows,
    // always reserving room for the trailing "? Help" so the complete
    // keymap stays one keypress away even on narrow terminals.
    let hint_width = |hint: &crate::tui_actions::ActionSpec| -> u16 {
        // key chip " X " (shortcut + 2) + space + label.
        (hint.shortcut.chars().count() + 3 + hint.label.chars().count()) as u16
    };
    const SEPARATOR_WIDTH: u16 = 3; // " · "
    let help = hints.pop().expect("hints checked non-empty above");
    let help_cost = hint_width(&help) + SEPARATOR_WIDTH;
    let mut budget = area.width.saturating_sub(1); // leading space
    let mut fitted: Vec<crate::tui_actions::ActionSpec> = Vec::new();
    for hint in hints {
        let cost = hint_width(&hint)
            + if fitted.is_empty() {
                0
            } else {
                SEPARATOR_WIDTH
            };
        if budget < cost + help_cost {
            break;
        }
        budget -= cost;
        fitted.push(hint);
    }
    fitted.push(help);

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(fitted.len() * 4);
    spans.push(Span::raw(" "));
    for (idx, hint) in fitted.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(border_strong())));
        }
        spans.push(crate::widgets::style::key_chip(hint.shortcut));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            hint.label.to_string(),
            Style::default().fg(text_muted()),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(bg())),
        area,
    );
}

/// The MediaKind of whatever row the cursor is on right now (search
/// results / library / queue / playlist tracks). Returns None when
/// the active surface has no selectable items.
fn current_focused_kind(app: &App) -> Option<MediaKind> {
    // One source of truth: `selected` indexes the filtered/sorted
    // visible list. Indexing the raw backing arrays here made the hint
    // bar filter actions against the WRONG row's kind whenever a
    // search sort or filter was active. Screens without selectable
    // items return an empty visible list -> None, same as before.
    app.selected_visible_item().map(|item| item.kind)
}

/// Does this action make sense for the given selected-item kind?
/// Artists, shows, and (to a lesser extent) playlists don't support
/// the same mutations as tracks — e.g. you can't enqueue an artist URI
/// against Spotify's `/me/player/queue` and you can't add an artist to
/// a playlist.
fn action_applies_to_kind(action: crate::tui_actions::TuiAction, kind: Option<&MediaKind>) -> bool {
    use crate::tui_actions::TuiAction;
    let Some(kind) = kind else {
        return true;
    };
    match action {
        TuiAction::QueueSelection => matches!(kind, MediaKind::Track | MediaKind::Episode),
        TuiAction::AddSelectionToPlaylist => {
            matches!(kind, MediaKind::Track | MediaKind::Episode)
        }
        // Like uses /me/library for saved items and /me/following for
        // artists. All valid.
        TuiAction::LikeSelection => true,
        _ => true,
    }
}

pub(crate) fn auth_banner_message(kind: spotuify_protocol::AuthErrorKind) -> String {
    use spotuify_protocol::AuthErrorKind;
    match kind {
        AuthErrorKind::NotLoggedIn => "No provider login found. Press Enter to log in.".to_string(),
        AuthErrorKind::ScopeReauthRequired => {
            "Provider permissions out of date. Quit, run `spotuify logout && spotuify login`, then restart."
                .to_string()
        }
        AuthErrorKind::ExpiredRefresh => {
            "Provider refresh token expired. Run `spotuify login`.".to_string()
        }
        AuthErrorKind::InvalidGrant => {
            "Provider auth rejected. Run `spotuify logout && spotuify login`.".to_string()
        }
        AuthErrorKind::Forbidden => {
            "The provider denied the request (forbidden). Run `spotuify login` to refresh permissions."
                .to_string()
        }
    }
}

fn banner_message(banner: &BannerState) -> (String, Color) {
    match banner {
        BannerState::RateLimited {
            retry_after_secs,
            scope,
        } => (
            format!("rate limited on {scope}; retrying in {retry_after_secs}s"),
            warn(),
        ),
        BannerState::Auth { kind } => (auth_banner_message(*kind), danger()),
        BannerState::Deprecated { endpoint } => (
            format!("Provider removed {endpoint}; using fallback where possible"),
            warn(),
        ),
        BannerState::Compat { endpoint } => (
            format!("Provider changed {endpoint}; local compatibility applied"),
            warn(),
        ),
        BannerState::UpdateAvailable => (
            "Update installed — restart daemon to apply".to_string(),
            accent(),
        ),
        BannerState::UpgradeAvailable {
            latest_version,
            action,
        } => (
            format!("spotuify {latest_version} available · {action}"),
            accent(),
        ),
        BannerState::AuthMigration { can_login_dev_app } => {
            let message = if *can_login_dev_app {
                "First-party auth is rate-limited by the provider — run `spotuify login --dev-app` to switch"
            } else {
                "First-party auth is rate-limited by the provider — run `spotuify onboard` to switch"
            };
            (message.to_string(), warn())
        }
    }
}

fn render_help(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::widgets::style::{card_block, key_chip, section_chip};
    let area = centered_rect(82, 70, area);
    let block = card_block("Help  ·  ? toggle  ·  Ctrl-p commands  ·  Esc close");
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(inner);

    // Search box at the top.
    let cursor_glyph = if app.help_query.is_empty() { "▍" } else { "" };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                "Type to filter shortcuts and FAQs:",
                Style::default().fg(text_muted()),
            )),
            Line::from(vec![
                Span::styled(
                    " / ",
                    Style::default()
                        .fg(accent_foreground())
                        .bg(accent())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(app.help_query.clone(), Style::default().fg(text())),
                Span::styled(
                    cursor_glyph,
                    Style::default().fg(accent()).add_modifier(Modifier::BOLD),
                ),
            ]),
        ])
        .style(Style::default().bg(surface())),
        rows[0],
    );

    let faqs: Vec<(&str, &str)> = vec![
        (
            "play a playlist",
            "Press 4, pick a playlist, Enter, then Enter on a track",
        ),
        ("search", "Press /, type a query, Enter"),
        (
            "queue multiple tracks",
            "Mark with m, then press e to append",
        ),
        ("replace vs append", "Enter replaces the queue, e appends"),
        ("no active device", "Press D, choose a device, then Enter"),
        (
            "re-authorize provider",
            "spotuify logout && spotuify login, then restart",
        ),
    ];
    let actions =
        crate::tui_actions::actions_for_context(app.current_action_context(), app.selected_count());
    let query = app.help_query.to_ascii_lowercase();
    let matches_query = |a: &str, b: &str| {
        query.is_empty()
            || a.to_ascii_lowercase().contains(&query)
            || b.to_ascii_lowercase().contains(&query)
    };

    // Build two columns: FAQs on the left, shortcuts on the right.
    let body_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[1]);

    let mut left_lines: Vec<Line<'_>> = vec![Line::from(vec![section_chip("FAQ")])];
    for (q, ans) in &faqs {
        if matches_query(q, ans) {
            left_lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!("How do I {q}?"),
                    Style::default().fg(text()).add_modifier(Modifier::BOLD),
                ),
            ]));
            left_lines.push(Line::from(vec![
                Span::raw("   "),
                Span::styled(ans.to_string(), Style::default().fg(text_muted())),
            ]));
            left_lines.push(Line::from(""));
        }
    }
    frame.render_widget(
        Paragraph::new(left_lines)
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
        body_cols[0],
    );

    let mut right_lines: Vec<Line<'_>> = vec![Line::from(vec![section_chip("Shortcuts")])];
    for action in actions {
        if matches_query(action.shortcut, action.label) {
            right_lines.push(Line::from(vec![
                Span::raw(" "),
                key_chip(action.shortcut),
                Span::raw(" "),
                Span::styled(action.label.to_string(), Style::default().fg(text())),
            ]));
            if let Some(cli) = action.cli {
                right_lines.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(format!("CLI: {cli}"), Style::default().fg(text_muted())),
                ]));
            }
        }
    }
    frame.render_widget(
        Paragraph::new(right_lines)
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(surface())),
        body_cols[1],
    );
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width.saturating_sub(2));
    let height = height.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

fn media_item(item: &MediaItem, marked: bool) -> ListItem<'static> {
    media_item_with(item, marked, false, now_playing_rail())
}

fn media_item_with(
    item: &MediaItem,
    marked: bool,
    now_playing: bool,
    now_playing_rail: Color,
) -> ListItem<'static> {
    // Row 1: rail · marker · kind glyph · name (bold) · duration
    // Row 2: rail · aligned indent · artist · album/context
    // The now-playing row gets a coloured vertical rail down its
    // left edge (`▌` is the half-block, which renders as a thin
    // vertical band in most terminals); that, plus the slightly
    // tinted background, makes the live row identifiable even when
    // the user has selected a different row above or below it.
    // Marker priority: now-playing ▶ > marked ● > nothing.
    let rail = if now_playing {
        Span::styled(
            "▌",
            Style::default()
                .fg(now_playing_rail)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::raw(" ")
    };
    let marker = if now_playing {
        Span::styled(
            "▶",
            Style::default().fg(accent()).add_modifier(Modifier::BOLD),
        )
    } else if marked {
        Span::styled(
            "●",
            Style::default().fg(accent()).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::raw(" ")
    };
    let duration = if item.duration_ms > 0 {
        format!("  {}", fmt_ms(item.duration_ms))
    } else {
        String::new()
    };
    let name_style = if now_playing {
        Style::default().fg(accent()).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(text()).add_modifier(Modifier::BOLD)
    };
    let row_style = Style::default().bg(surface());
    ListItem::new(vec![
        Line::from(vec![
            rail.clone(),
            Span::raw(" "),
            marker,
            Span::raw(" "),
            Span::styled(
                kind_icon(&item.kind),
                Style::default()
                    .fg(kind_color(&item.kind))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(item.name.clone(), name_style),
            Span::styled(duration, Style::default().fg(text_muted())),
        ])
        .style(row_style),
        Line::from(vec![
            rail,
            Span::raw("      "),
            Span::styled(item.subtitle.clone(), Style::default().fg(text_muted())),
            Span::styled(context_suffix(item), Style::default().fg(text_muted())),
        ])
        .style(row_style),
    ])
}

// `device_row`: replaced by the inline ListItem rendering in
// `render_devices` so each row carries a kind icon, state chip,
// and volume bar.

fn panel_block(title: &str) -> Block<'_> {
    // Legacy block; new screens should use `widgets::style::card_block`
    // (which adds the adaptive accent title chip). This helper reuses the
    // shared `border_strong()` palette so the two block styles read as one
    // family instead of competing.
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_set(symbols::border::ROUNDED)
        .border_style(Style::default().fg(border_strong()))
        .style(Style::default().bg(surface()))
}

// `key_style`, `toggle_style`, and `hint_text` were removed: every
// caller now goes through `widgets::style::{key_chip, state_chip,
// section_chip, button_chip}` so the chip palette is the single
// source of truth.

pub fn kind_icon(kind: &MediaKind) -> &'static str {
    match kind {
        MediaKind::Track => "♪",
        MediaKind::Episode => "◉",
        MediaKind::Show => "◎",
        MediaKind::Album => "▣",
        MediaKind::Artist => "★",
        MediaKind::Playlist => "≡",
    }
}

fn kind_color(kind: &MediaKind) -> Color {
    match kind {
        MediaKind::Track => accent(),
        MediaKind::Episode => kind_podcast(),
        MediaKind::Show => kind_podcast(),
        MediaKind::Album => kind_album(),
        MediaKind::Artist => kind_artist(),
        MediaKind::Playlist => warn(),
    }
}

fn context_suffix(item: &MediaItem) -> String {
    let mut parts = Vec::new();
    // Prefer the dedicated album field (tracks); fall back to the context label.
    let album = item
        .album
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(item.context.as_str());
    if !album.is_empty() {
        parts.push(album.to_string());
    }
    // Episode listened state.
    if item.kind == MediaKind::Episode {
        if item.fully_played == Some(true) {
            parts.push("✓ played".to_string());
        } else if let Some(resume) = item.resume_position_ms.filter(|ms| *ms > 0) {
            parts.push(format!(
                "{} left",
                fmt_ms(item.duration_ms.saturating_sub(resume))
            ));
        }
    }
    if item.duration_ms > 0 {
        parts.push(fmt_ms(item.duration_ms));
    }
    if let Some(added) = item.added_at_ms.and_then(fmt_added_date) {
        parts.push(added);
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("  {}", parts.join(" · "))
    }
}

/// Short "added" date label (e.g. `added Mar 2024`) for track rows.
fn fmt_added_date(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(ms).map(|dt| dt.format("added %b %Y").to_string())
}

fn area_title(title: &str, count: usize) -> String {
    format!("{title} {count} ")
}

fn progress_ratio(progress_ms: u64, duration_ms: u64) -> f64 {
    if duration_ms == 0 {
        0.0
    } else {
        (progress_ms as f64 / duration_ms as f64).clamp(0.0, 1.0)
    }
}

fn fmt_ms(ms: u64) -> String {
    let total = ms / 1_000;
    let minutes = total / 60;
    let seconds = total % 60;
    format!("{minutes}:{seconds:02}")
}

fn device_name(app: &App) -> String {
    app.playback
        .device
        .as_ref()
        .map_or_else(|| "no device".to_string(), |device| device.name.clone())
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut out = value
        .chars()
        .take(max.saturating_sub(1))
        .collect::<String>();
    out.push('…');
    out
}

#[cfg(test)]
mod tests;
