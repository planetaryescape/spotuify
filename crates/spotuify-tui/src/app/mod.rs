use std::collections::HashSet;
use std::io;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Margin, Rect};
use ratatui::Terminal;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::FontSize;
use tokio::sync::{mpsc, watch};
use tokio::time;

use crate::tui_actions::{default_actions, ActionContext, CommandPalette, TuiAction};
use crate::ui;
use crate::widgets::style::UiPalette;
use spotuify_core::{
    AlbumGroup, Bookmark, CommandKind, CommandResult, Device, EqLimiting, EqSettings, MediaItem,
    MediaKind, Notification, Playback, Playlist, ProviderCaps, ProviderCatalog, ProviderId, Queue,
    Recurrence, Reminder, RepeatMode, ResourceUri, SyncedLyrics, UriError, UriScheme,
};
use spotuify_protocol::ipc_client::IpcClient;
use spotuify_protocol::{
    AuthSessionData, AuthSessionState, CacheStatus, DaemonEvent, DoctorReport, ListenSession,
    NotificationAction, PlaybackCommand, PlaylistItemOccurrenceRef, ProviderPolicyNotice, Request,
    Response, ResponseData, SearchScopeData, SearchSortData, UnknownReason, LIKED_SONGS_CONTEXT,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToastKind {
    Success,
    Error,
    Info,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Toast {
    pub kind: ToastKind,
    pub message: String,
}

impl Toast {
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            kind: ToastKind::Success,
            message: message.into(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: ToastKind::Error,
            message: message.into(),
        }
    }

    pub fn info(message: impl Into<String>) -> Self {
        Self {
            kind: ToastKind::Info,
            message: message.into(),
        }
    }
}

impl std::ops::Deref for Toast {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.message
    }
}

macro_rules! info_toast {
    ($message:expr $(,)?) => {
        Some(Toast::info($message))
    };
}

macro_rules! success_toast {
    ($message:expr $(,)?) => {
        Some(Toast::success($message))
    };
}

macro_rules! error_toast {
    ($message:expr $(,)?) => {
        Some(Toast::error($message))
    };
}

const TUI_PLAYLIST_TIMEOUT: Duration = Duration::from_secs(30);
const TUI_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEM_AUDIO_OUTPUT_LABEL: &str = "System Default";
// 5 minutes — the initial library sync paginates Spotify's
// `/me/tracks` 50 items at a time. A 5,000-track library takes
// ~100 round-trips; 45 s was nowhere near enough and a single
// timeout pushed the next attempt out 15 minutes via the cooldown.
const TUI_REFRESH_TIMEOUT: Duration = Duration::from_secs(300);
const TUI_REFRESH_CONCURRENCY: usize = 6;
const TUI_LIBRARY_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);
const TRANSIENT_QUEUE_INACTIVE_GRACE: Duration = Duration::from_secs(10);
const UNDECODABLE_EVENT_WARN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TuiExit {
    Quit,
    RestartDaemon,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Screen {
    Player,
    Search,
    Library,
    Playlists,
    Podcasts,
    History,
    Notifications,
    Bookmarks,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RightRailMode {
    #[default]
    Hidden,
    Queue,
    Lyrics,
    Hints,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FullscreenPanel {
    Queue,
    Lyrics,
    Diagnostics,
    /// The spectrum visualizer, filling the whole terminal.
    Visualizer,
}

impl Screen {
    pub const ALL: [Self; 8] = [
        Self::Player,
        Self::Search,
        Self::Library,
        Self::Playlists,
        Self::Podcasts,
        Self::History,
        Self::Notifications,
        Self::Bookmarks,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Player => "Home",
            Self::Search => "Search",
            Self::Library => "Library",
            Self::Playlists => "Playlists",
            Self::Podcasts => "Podcasts",
            Self::History => "History",
            Self::Notifications => "Notifications",
            Self::Bookmarks => "Bookmarks",
        }
    }

    /// Abbreviated tab label for narrow terminals.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Player => "Home",
            Self::Search => "Srch",
            Self::Library => "Lib",
            Self::Playlists => "Lists",
            Self::Podcasts => "Pods",
            Self::History => "Hist",
            Self::Notifications => "Notif",
            Self::Bookmarks => "Marks",
        }
    }

    /// The number key that jumps to this screen.
    pub fn key_label(self) -> &'static str {
        match self {
            Self::Player => "1",
            Self::Search => "2",
            Self::Library => "3",
            Self::Playlists => "4",
            Self::Podcasts => "5",
            Self::History => "6",
            Self::Notifications => "7",
            Self::Bookmarks => "8",
        }
    }

    pub fn action_context(self, in_input: bool, playlist_open: bool) -> ActionContext {
        match self {
            Self::Player => ActionContext::Player,
            Self::Search if in_input => ActionContext::SearchInput,
            Self::Search => ActionContext::SearchResults,
            Self::Library => ActionContext::Library,
            Self::Playlists if playlist_open => ActionContext::PlaylistTracks,
            Self::Playlists => ActionContext::Playlists,
            Self::Podcasts => ActionContext::Podcasts,
            // History is a track list; reuse the Library hint set (play / queue
            // / like / go-to all apply).
            Self::History => ActionContext::Library,
            Self::Notifications => ActionContext::Notifications,
            Self::Bookmarks => ActionContext::Bookmarks,
        }
    }
}

const LIKED_SONGS_PLAYLIST_ID: &str = "spotuify:liked-songs";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingReceiptState {
    pub receipt_id: spotuify_protocol::ReceiptId,
    pub action: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BannerState {
    RateLimited {
        retry_after_secs: u64,
        scope: String,
    },
    Auth {
        kind: spotuify_protocol::AuthErrorKind,
    },
    Deprecated {
        endpoint: String,
    },
    Compat {
        endpoint: String,
    },
    /// A newer spotuify binary was installed while this TUI was open, so
    /// the running daemon is now stale. Driven by the `update_available`
    /// flag (not stored here) and surfaced as a banner with a restart key.
    UpdateAvailable,
    /// A newer spotuify *release* exists on GitHub (from the daemon's
    /// `UpdateAvailable` event). Distinct from the binary-changed signal
    /// above: this tells the user a newer version is downloadable and how.
    UpgradeAvailable {
        latest_version: String,
        /// Pre-rendered action, e.g. "run: brew upgrade …" or "download: <url>".
        action: String,
    },
    /// The daemon resolved to first-party-only Spotify auth, which Spotify
    /// rate-limits heavily. Dismissible advisory (not a modal): the user
    /// migrates off it with `spotuify login --dev-app` (or `spotuify
    /// onboard` when no BYO client_id is configured — `can_login_dev_app`
    /// is `false`).
    AuthMigration {
        can_login_dev_app: bool,
    },
}

/// Destructive-action confirmation payload. Playlist occurrence removal owns
/// its exact target snapshot here so later cursor/filter changes cannot retarget it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfirmAction {
    Tui(TuiAction),
    PlaylistRemoveOccurrences {
        playlist: String,
        items: Vec<PlaylistItemOccurrenceRef>,
        message: String,
    },
}

pub struct ConfirmModal {
    pub title: String,
    pub body: String,
    pub on_confirm: ConfirmAction,
}

pub struct PlaylistPickerModal {
    pub uris: Vec<String>,
    pub selected: usize,
    pub selected_playlist_ids: HashSet<String>,
}

pub struct DevicePickerModal {
    pub selected: usize,
}

/// One row of the visualizer picker: a renderer, or the audio source the
/// analyzer listens to. Source rows live in the same list so `ctrl+v` is the
/// single place the visualizer is configured.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VizPickerRow {
    /// Always a name from `spotuify_protocol::VIZ_STYLES`.
    Style(&'static str),
    Source(spotuify_protocol::VizSourceKindData),
}

impl VizPickerRow {
    pub fn label(&self) -> String {
        match self {
            Self::Style(style) => (*style).to_string(),
            Self::Source(kind) => format!("source: {}", kind.as_str()),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Style(style) => crate::widgets::viz::VizStyle::from_name(style).description(),
            Self::Source(kind) => match kind {
                spotuify_protocol::VizSourceKindData::Auto => {
                    "Let the daemon pick based on the active backend."
                }
                spotuify_protocol::VizSourceKindData::Sink => {
                    "Tap the embedded player's own audio sink."
                }
                spotuify_protocol::VizSourceKindData::Loopback => {
                    "Capture system audio through a loopback device."
                }
                spotuify_protocol::VizSourceKindData::None => "Stop analysing audio.",
            },
        }
    }
}

/// Theme picker overlay state. `themes` is the daemon's list, snapshotted
/// when the picker opened; `previous` is what Esc restores, since moving the
/// selection previews themes without telling the daemon.
pub struct ThemePicker {
    pub themes: Vec<spotuify_core::ThemeSpec>,
    pub selected: usize,
    pub previous: spotuify_core::ThemeSpec,
    pub filter: String,
    pub filter_active: bool,
    /// Name of a row that is in the list only because it is *applied* — the
    /// daemon keeps painting a theme whose file was deleted, and a picker
    /// that silently highlighted row 0 instead would tell the user they are
    /// on `terminal-default` while their colours say otherwise.
    pub orphaned: Option<String>,
}

/// Style picker overlay state. `previous_style` is what Esc restores, since
/// moving the selection previews styles without telling the daemon.
pub struct VizStylePicker {
    pub selected: usize,
    pub previous_style: String,
    pub filter: String,
    pub filter_active: bool,
}

/// Modal listing the local audio output devices the embedded player can
/// render to (the Mac speakers/headphones). Opened with `O`; Enter sets
/// `player.audio_output_device` and asks the daemon to rebind its sink
/// live (playback resumes; no daemon restart). Carries its own snapshot
/// of the device list since it isn't part of normal app state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOutputPickerModal {
    pub outputs: Vec<String>,
    pub selected: usize,
}

/// Quick-pick reminder scheduling modal opened by `R` on a selected item(s).
/// A preset (or a typed custom offset) chooses the time; `Tab` cycles the
/// recurrence; Enter schedules a `ReminderCreate` for every target URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderPickerModal {
    pub uris: Vec<String>,
    pub label: String,
    pub preset: usize,
    pub recurrence: Recurrence,
    /// Offset text (e.g. `+3d`, `+2w`) used when the Custom preset is selected.
    pub custom: String,
}

/// Inline editor for a bookmark's note (Enter saves, Esc cancels).
#[derive(Debug, Clone)]
pub struct BookmarkNoteModal {
    pub id: String,
    pub label: String,
    pub text: String,
}

/// EQ editor overlay. Holds only the cursor: the curve itself lives on the
/// daemon and arrives as `EqChanged`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EqOverlay {
    pub band: usize,
}

/// Preset labels in display order. The last entry is the custom-offset entry.
pub const REMINDER_PRESETS: [&str; 6] = [
    "In 1 hour",
    "This evening (7pm)",
    "Tomorrow 9am",
    "This weekend (Sat 10am)",
    "Next week (Mon 9am)",
    "Custom offset…",
];

/// Modal that fires when the daemon emits
/// `DaemonEvent::AuthError { kind: InvalidGrant }` — the user's
/// refresh token has been revoked and we need them to OAuth again.
///
/// Four-phase lifecycle so the modal can show progress instead of
/// freezing during the browser handshake. See the key-routing branch
/// in `handle_key` for the transition rules.
#[derive(Debug, Clone)]
pub struct LoginModal {
    pub phase: LoginPhase,
    /// Latest daemon-owned auth session snapshot. The modal renders the
    /// authorization URL and can cancel the server-side callback task.
    pub session: Option<AuthSessionData>,
    attempt_id: Option<LoginAttemptId>,
    cancel: Option<watch::Sender<bool>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LoginAttemptId(u64);

static NEXT_LOGIN_ATTEMPT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SEED_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_login_attempt_id() -> LoginAttemptId {
    LoginAttemptId(NEXT_LOGIN_ATTEMPT_ID.fetch_add(1, Ordering::Relaxed))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPhase {
    /// Initial state. Shows "Spotify session expired. Press Enter to
    /// re-authenticate, Esc to dismiss."
    AwaitingConfirm,
    /// User pressed Enter and the daemon auth session is active.
    InProgress,
    /// Cancellation was requested; the daemon may already be committing, so
    /// keep polling until it returns an authoritative terminal state.
    Cancelling,
    /// Login attempt failed (browser closed, network error, token
    /// exchange rejected). Body shows the error; Enter retries, Esc
    /// dismisses.
    Failed(String),
}

/// Per-MediaKind pagination state for the streaming search.
///
/// Tracks the next Spotify offset to request, whether a page is in
/// flight (so repeated scroll keypresses don't fire duplicate
/// requests), and whether Spotify has signalled exhaustion (an empty
/// page or the `limit + offset > 1000` wall).
#[derive(Debug, Default, Clone)]
pub struct SearchPaneState {
    pub loading: bool,
    pub exhausted: bool,
    pub error: Option<String>,
    pub next_offset: u32,
    /// Pages keyed by Spotify offset. We store each page under its
    /// offset rather than appending to a flat list so out-of-order
    /// arrivals (Spotify's three-parallel initial fanout, or later
    /// scroll-fetches whose responses race) don't scramble the
    /// rendered order. Rebuilding the flat `search_results` walks
    /// `pages` in offset order, giving the user a stable, stream-as-
    /// you-go list that only ever grows downwards.
    pub pages: std::collections::BTreeMap<u32, Vec<MediaItem>>,
}

pub struct App {
    pub playback: Playback,
    pub queue: Queue,
    pub devices: Vec<Device>,
    /// `None` means an older daemon did not expose capabilities. An explicit
    /// empty catalog means no provider actions are available.
    pub provider_catalog: Option<ProviderCatalog>,
    pub playlists: Vec<Playlist>,
    pub inaccessible_playlist_ids: HashSet<String>,
    pub last_played: Option<MediaItem>,
    pub recent_items: Vec<MediaItem>,
    pub library_items: Vec<MediaItem>,
    pub playlist_tracks: Vec<MediaItem>,
    pub search_results: Vec<MediaItem>,
    /// Monotonic version stamped on each new search. Carried by
    /// `Request::SearchStream`/`SearchPage` and echoed in
    /// `DaemonEvent::SearchPage`/`SearchComplete`. Stale events whose
    /// version doesn't match `search_version` are dropped.
    pub search_version: u64,
    /// Provider selected when the current streaming search started. Search
    /// events from another provider are stale even when query/version match.
    pub search_provider: Option<ProviderId>,
    /// Source selected for the active search. Local searches are terminal
    /// after their single streamed result set and must never request remote
    /// scroll pages.
    pub search_source: spotuify_protocol::SearchSourceData,
    /// Per-pane scroll-pagination state. Populated when a streaming
    /// search runs; cleared on each `start_search`.
    pub search_panes: std::collections::HashMap<MediaKind, SearchPaneState>,
    /// True once the user has explicitly moved the cursor or picked a
    /// pane (`g t/r/b/p/s/e`) during the current search. While false,
    /// `app.selected` is auto-snapped to the first item of the highest-
    /// priority non-empty kind (Tracks > Artists > Albums > Playlists >
    /// Shows > Episodes) each time new results stream in. This stops
    /// the focused-pane lottery: previously `app.selected = 0` pointed
    /// at whichever provider's response landed first, so identical
    /// queries could highlight Artists one run and Podcasts the next.
    pub search_user_steered: bool,
    pub is_searching: bool,
    pub action_in_flight: bool,
    pub screen: Screen,
    pub search_query: String,
    pub search_input_active: bool,
    pub list_filter_query: String,
    pub list_filter_active: bool,
    pub selected: usize,
    pub playlist_selected: usize,
    pub selected_playlist_id: Option<String>,
    pub selected_playlist_name: Option<String>,
    pub selected_podcast_show_uri: Option<String>,
    pub selected_podcast_show_name: Option<String>,
    pub podcast_episodes: Vec<MediaItem>,
    pub podcasts_loading: bool,
    pub podcasts_error: Option<String>,
    pub toast: Option<Toast>,
    /// Inbox of fired reminder notifications (newest first). Populated from
    /// `ReminderDue` events + a `notifications-list` fetch on connect.
    pub notifications: Vec<Notification>,
    /// Scheduled reminders, shown on the Notifications screen below the inbox.
    pub reminders: Vec<Reminder>,
    /// Saved positions (newest first), shown on the Bookmarks screen.
    pub bookmarks: Vec<Bookmark>,
    pub bookmark_note: Option<BookmarkNoteModal>,
    /// Listening history sessions (newest first), shown on the History screen.
    pub history_sessions: Vec<ListenSession>,
    pub history_loading: bool,
    pub history_error: Option<String>,
    /// Search-results view refinement (client-side, like the macOS list sort):
    /// ordering + an optional single-kind filter applied in `visible_items`.
    pub search_sort: SearchSortData,
    pub search_kind_filter: Option<MediaKind>,
    pub error: Option<String>,
    active_provider_policies: std::collections::BTreeMap<ProviderId, String>,
    dismissed_provider_policies: HashSet<ProviderPolicyNotice>,
    pub last_progress_tick: Instant,
    /// Set when the user just issued a track-changing command
    /// (Next/Previous/PlayItem/PlayUri). Suppresses refresh-time
    /// overwrites of `progress_ms` while Spotify finishes transitioning
    /// — without this, the daemon's first refresh after the command
    /// often still reports the OLD track, and we'd snap the bar back
    /// to wherever that track was. Cleared once we observe the
    /// expected track URI change or after a short timeout.
    pub awaiting_track_change_until: Option<Instant>,
    pub current_art_url: Option<String>,
    pub cover: Option<StatefulProtocol>,
    pub palette: UiPalette,
    pub selected_art_url: Option<String>,
    pub selected_art_cover: Option<StatefulProtocol>,
    /// Wall-clock of the most recent event-driven write to `self.playback`.
    /// Used by the `AsyncResult::Seed` apply path to drop stale seeds when
    /// a newer `DaemonEvent::PlaybackChanged` has already updated state.
    /// `None` means no write has happened yet (pre-bootstrap or post-clear).
    pub playback_updated_at: Option<Instant>,
    /// Most recent provider-policy add or clear event. A ClientSeed issued
    /// before this instant cannot replace the newer event-driven state.
    provider_policy_updated_at: Option<Instant>,
    /// Greatest ClientSeed request generation whose completion was accepted.
    /// Repeated lag signals may leave several seed RPCs in flight.
    latest_seed_generation: u64,
    /// Greatest ClientSeed generation issued, including requests still in flight.
    latest_seed_requested_generation: u64,
    /// `false` until the daemon has confirmed playback state at least
    /// once (via Seed or PlaybackChanged). Distinguishes "we don't know
    /// yet" (render as "Connecting…") from "Spotify says nothing is
    /// playing" (render as "Ready when you are"). A 3-second
    /// degraded-daemon escape hatch flips this to `true` even without
    /// a daemon reply so the spinner can't lock the UI forever.
    pub playback_known: bool,
    /// Mirror of `playback_updated_at` for `self.queue`.
    pub queue_updated_at: Option<Instant>,
    /// Mirror of `playback_updated_at` for `self.devices`.
    pub devices_updated_at: Option<Instant>,
    /// Wall-clock the TUI process started. Used by the cold-start
    /// auth-modal grace window: if `DaemonEvent::AuthError` lands
    /// within ~5s of launch, defer the modal so startup auth recovery
    /// can settle without a second modal stacking on top.
    pub started_at: Instant,
    /// Set to `true` when an `AuthError { InvalidGrant }` event
    /// arrives; cleared on any subsequent success signal
    /// (PlaybackChanged, SyncFinished, PlayerReady). Read by the
    /// deferred modal-open handler to skip the modal if the daemon
    /// self-healed during the grace window.
    pub auth_revoked_observed: bool,
    /// Set when an `AuthError` arrives within the startup grace
    /// window and a deferred modal-open is in flight. Prevents
    /// re-scheduling on rapid repeated events.
    pub pending_auth_modal_until: Option<Instant>,
    pub picker: Picker,
    pub spotifyd_status: Option<String>,
    pub is_syncing: bool,
    pub last_sync: Option<Instant>,
    pub last_library_sync: Option<Instant>,
    pub show_help: bool,
    /// Daemon-owned EQ curve, mirrored for rendering only. Every edit goes
    /// out as an `eq-set` and comes back as `EqChanged`.
    pub eq: EqSettings,
    /// False while playback is on a remote Connect device, which spotuify
    /// cannot filter.
    pub eq_applied: bool,
    /// Gain reduction the EQ's peak limiter reported the last time the
    /// daemon answered an `eq-get`/`eq-set`. Sampled, not live: `EqChanged`
    /// carries the curve, not the meter, and the editor re-reads on open.
    pub eq_limiting: EqLimiting,
    /// Open EQ editor overlay. Holds only the cursor; the curve is `eq`.
    pub eq_overlay: Option<EqOverlay>,
    /// Curve of the most recent `eq-set` still in flight.
    ///
    /// `eq` only advances when the daemon answers, and that answer is behind
    /// a SQLite write — so holding `k` sent the same +1 dB edit two or three
    /// times before the first one landed. Editing keys base the next curve on
    /// this instead. It is intent, not display: nothing renders from it, so
    /// the daemon still owns every value the user sees.
    pub eq_pending: Option<EqSettings>,
    pub help_query: String,
    pub command_palette: CommandPalette,
    pub marked_uris: HashSet<String>,
    pub mark_anchor: Option<usize>,
    pub playlist_marked_positions: HashSet<usize>,
    pub playlist_marks_playlist_id: Option<String>,
    pub player_large: bool,
    pub right_rail: RightRailMode,
    pub fullscreen_panel: Option<FullscreenPanel>,
    // Phase 17 — visualization state. `spectrum_bands` is updated on every
    // DaemonEvent::SpectrumFrame; the player_large layout renders it as a
    // 12-bar equalizer at the bottom of the left pane when `viz_enabled`
    // is true.
    pub viz_enabled: bool,
    pub viz_configured_source: spotuify_protocol::VizSourceKindData,
    pub viz_active_source: spotuify_protocol::VizActiveSource,
    pub spectrum_bands: [f32; 12],
    /// Decimated raw samples the oscilloscope styles trace, oldest first.
    /// Every frame from a current daemon carries one, whatever `viz.style`
    /// says, so the picker can preview an oscilloscope style before it is
    /// committed. Empty only on a daemon too old to send it.
    pub spectrum_waveform: Vec<f32>,
    pub spectrum_peak: f32,
    pub viz_color_scheme: String,
    /// Configured renderer name (`viz.style`). Kept as the string the daemon
    /// persists so an unknown value from a newer daemon degrades to `bars`
    /// instead of failing to parse.
    pub viz_style: String,
    /// Motion state for the styles that animate between frames, one per
    /// viewport: the player panel, the picker preview, and the fullscreen
    /// panel are three different sizes, and the stateful styles key their
    /// buffers on size. Sharing one state would make every frame look like a
    /// resize while two of them are on screen at once. `RefCell` because the
    /// renderer steps them during a `&App` draw, the same way `hit_map` is
    /// rebuilt each frame.
    pub viz_states: [std::cell::RefCell<crate::widgets::viz::VizState>; 3],
    /// Open style picker, with the style to restore if the user cancels.
    pub viz_style_picker: Option<VizStylePicker>,
    /// Colours in effect, resolved by the daemon. The TUI never reads a
    /// theme file — this arrives in the seed and in
    /// `ClientPreferencesChanged`.
    pub theme: spotuify_core::ThemeSpec,
    /// Open theme picker, with the theme to restore if the user cancels.
    pub theme_picker: Option<ThemePicker>,
    pub viz_last_frame_at: Option<Instant>,
    /// Phase 7 — daemon-supplied human-readable explanation when the
    /// active source is `None` (e.g. "switch to embedded backend",
    /// "install BlackHole on macOS"). Used by the bottom-panel viz
    /// status line.
    pub viz_hint: Option<String>,
    /// Phase 7 — legacy backend label reported by the daemon at the most recent
    /// `VizSourceChanged`. Used to phrase the TUI viz status hint
    /// correctly. `None` until the first source-change event.
    pub viz_backend_kind: Option<String>,
    pub diagnostics_report: Option<DoctorReport>,
    pub cache_status: Option<CacheStatus>,
    pub diagnostics_logs: Vec<String>,
    pub lyrics: Option<SyncedLyrics>,
    pub lyrics_track_uri: Option<String>,
    pub lyrics_failed_track_uri: Option<String>,
    pub lyrics_offset_ms: i64,
    pub lyrics_loading: bool,
    pub lyrics_error: Option<String>,
    /// Phase 13 (P13-L) — modal popup for destructive-action
    /// confirmation. Active modal blocks normal input until y/n.
    pub confirm_modal: Option<ConfirmModal>,
    pub playlist_picker: Option<PlaylistPickerModal>,
    pub device_picker: Option<DevicePickerModal>,
    pub audio_output_picker: Option<AudioOutputPickerModal>,
    pub reminder_picker: Option<ReminderPickerModal>,
    /// Interactive re-authentication modal. Opens automatically when
    /// the daemon emits `DaemonEvent::AuthError { kind: InvalidGrant }`.
    /// Key routing slots it right after the error modal so it blocks
    /// other input while a session-expired prompt is live.
    pub login_modal: Option<LoginModal>,
    /// Phase 12 (F16 scaffold): last 20 operations rendered in the
    /// Diagnostics overlay. Pass 2 (P12.6) populates this via
    /// `Request::OpsLog` and binds `u` to undo the selected row.
    pub operations: Vec<spotuify_protocol::Operation>,
    /// Selection cursor inside `operations`.
    pub operations_cursor: usize,
    pub pending_receipts: Vec<PendingReceiptState>,
    pub banner: Option<BannerState>,
    /// (inode, mtime) of our own binary captured at launch. Compared on
    /// the heartbeat to detect an in-place upgrade (`brew upgrade`/`cargo
    /// install`) so the live TUI can offer to restart the now-stale
    /// daemon. `None` when the binary couldn't be stat'd at startup.
    pub binary_fingerprint: Option<BinaryFingerprint>,
    /// Set once the binary on disk changes from `binary_fingerprint`.
    /// Drives the `UpdateAvailable` banner + the `R` restart key.
    pub update_available: bool,
    /// Shift+R asks the root binary (the process-lifecycle owner) to restart
    /// the daemon after the TUI has restored the terminal.
    pub restart_daemon_on_exit: bool,
    /// When Enter is pressed on an artist, we open a two-column view:
    /// albums on the left, tracks of the focused album on the right.
    pub artist_view: Option<ArtistViewState>,
    pub(crate) refresh_requested: bool,
    /// Last time we warned about each undecodable known event kind. A daemon
    /// emitting one broken kind emits it at that kind's natural rate (30 Hz for
    /// spectrum frames), and a log line per frame would bury the one thing the
    /// operator needs to see.
    pub(crate) undecodable_event_warned_at: std::collections::HashMap<String, Instant>,
    pub(crate) pending_g: bool,
    /// Per-frame click targets, recorded by renderers. RefCell because
    /// most renderers take `&App`; rendering and mouse handling are
    /// both on the event-loop thread, so borrows never overlap.
    pub(crate) hit_map: std::cell::RefCell<crate::hit::HitMap>,
}

#[derive(Clone, Debug)]
pub struct ArtistViewState {
    pub artist_uri: String,
    pub artist_name: String,
    pub albums: Vec<MediaItem>,
    pub album_selected: usize,
    pub album_tracks: Vec<MediaItem>,
    pub track_selected: usize,
    pub focus: ArtistViewSide,
    pub loading_albums: bool,
    pub loading_tracks: bool,
    pub error: Option<String>,
    /// When set, only show albums already in the library (saved). Toggled
    /// with `L`; a pure client-side filter over the daemon-tagged list.
    pub library_only: bool,
    /// Whether the user follows this artist. Seeded from the opening item's
    /// `in_library` flag (None = unknown); updated by daemon library events.
    pub is_followed: Option<bool>,
    /// When the view is opened by navigating from a track to its album, the
    /// album to auto-select once the discography loads (else the first album).
    pub pending_album_uri: Option<String>,
    /// The artist's Popular tracks, in Spotify's order, as the daemon
    /// returned them. Fetched alongside the albums; the album panes never
    /// wait on it.
    pub top_tracks: Vec<MediaItem>,
    pub top_selected: usize,
    pub top_tracks_state: TopTracksState,
}

/// Where the Popular list stands. `Unsupported` hides the pane entirely, so a
/// provider without top tracks gets the two-pane view unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopTracksState {
    Unsupported,
    Loading,
    Loaded,
    Failed(String),
}

impl ArtistViewState {
    /// Albums to display: filtered by the library toggle and ordered into
    /// discography sections (albums → singles → compilations → appears-on).
    /// `album_selected` indexes into this list.
    pub fn visible_albums(&self) -> Vec<&MediaItem> {
        let mut out: Vec<&MediaItem> = self
            .albums
            .iter()
            .filter(|album| !self.library_only || album.in_library == Some(true))
            .collect();
        // Stable sort preserves the provider's within-group ordering.
        out.sort_by_key(|album| album_group_rank(album.album_group.as_ref()));
        out
    }

    /// Whether the Popular pane can take focus: shown and non-empty.
    pub fn popular_focusable(&self) -> bool {
        self.top_tracks_state == TopTracksState::Loaded && !self.top_tracks.is_empty()
    }

    /// Next pane for Tab (`forward`) or Shift-Tab, in on-screen order:
    /// Popular (when it has tracks), Albums, Tracks.
    pub fn cycle_focus(&self, forward: bool) -> ArtistViewSide {
        let mut order = Vec::with_capacity(3);
        if self.popular_focusable() {
            order.push(ArtistViewSide::Popular);
        }
        order.extend([ArtistViewSide::Albums, ArtistViewSide::Tracks]);
        let current = order
            .iter()
            .position(|side| *side == self.focus)
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % order.len()
        } else {
            (current + order.len() - 1) % order.len()
        };
        order[next]
    }

    /// Count of visible albums that are in the library (for the mode badge).
    pub fn in_library_count(&self) -> usize {
        self.albums
            .iter()
            .filter(|album| album.in_library == Some(true))
            .count()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtistViewSide {
    Popular,
    Albums,
    Tracks,
}

/// Provider-neutral discography section order.
pub const ARTIST_ALBUM_GROUPS: &[(&str, &str)] = &[
    ("album", "Albums"),
    ("single", "Singles & EPs"),
    ("compilation", "Compilations"),
    ("appears_on", "Appears On"),
];

/// Sort rank for an `album_group`; unknown/None groups sink to the bottom.
pub fn album_group_rank(group: Option<&AlbumGroup>) -> usize {
    group
        .and_then(|group| {
            ARTIST_ALBUM_GROUPS
                .iter()
                .position(|(key, _)| *key == group.as_str())
        })
        .unwrap_or(ARTIST_ALBUM_GROUPS.len())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ArtworkSubject {
    pub uri: String,
    pub title: String,
    pub subtitle: String,
    pub detail: String,
    pub image_url: Option<String>,
    pub label: String,
}

impl ArtworkSubject {
    fn from_playlist(playlist: &Playlist, uri: String) -> Self {
        Self {
            uri,
            title: playlist.name.clone(),
            subtitle: playlist.owner.clone(),
            detail: format!("{} tracks", playlist.tracks_total),
            image_url: playlist.image_url.clone(),
            label: artwork_label(&playlist.name, "≣"),
        }
    }

    fn from_media_item(item: &MediaItem) -> Self {
        let detail = match item.kind {
            MediaKind::Album => {
                if item.context.is_empty() {
                    "album".to_string()
                } else {
                    format!("album · {}", item.context)
                }
            }
            MediaKind::Playlist => {
                if item.context.is_empty() {
                    "playlist".to_string()
                } else {
                    format!("playlist · {}", item.context)
                }
            }
            _ => item.context.clone(),
        };
        Self {
            uri: item.uri.clone(),
            title: item.name.clone(),
            subtitle: item.subtitle.clone(),
            detail,
            image_url: item.image_url.clone(),
            label: artwork_label(&item.name, kind_icon_fallback(&item.kind)),
        }
    }
}

fn artwork_label(name: &str, fallback: &str) -> String {
    name.chars().next().map_or_else(
        || fallback.to_string(),
        |c| c.to_ascii_uppercase().to_string(),
    )
}

fn kind_icon_fallback(kind: &MediaKind) -> &'static str {
    match kind {
        MediaKind::Album => "◉",
        MediaKind::Playlist => "≣",
        MediaKind::Artist => "A",
        MediaKind::Show => "S",
        MediaKind::Episode => "E",
        MediaKind::Track => "♪",
    }
}

struct LyricsSnapshot {
    track_uri: String,
    lyrics: Option<SyncedLyrics>,
    offset_ms: i64,
}

struct RefreshSnapshot {
    // Push-driven fields (playback / queue / devices / cover) intentionally
    // absent: those have a single event-driven writer per the architecture
    // contract — see `apply_daemon_event` and `apply_seed`. Refresh is now
    // poll-only ancillary state.
    playlists: Option<Vec<Playlist>>,
    library: Option<Vec<MediaItem>>,
    recent: Option<Vec<MediaItem>>,
    doctor: Option<DoctorReport>,
    cache_status: Option<CacheStatus>,
    logs: Option<Vec<String>>,
    operations: Option<Vec<spotuify_protocol::Operation>>,
    lyrics: Option<LyricsSnapshot>,
    lyrics_error: Option<String>,
    lyrics_error_track_uri: Option<String>,
    library_refresh_attempted: bool,
    errors: Vec<String>,
    elapsed_ms: u128,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RefreshRead {
    Playlists,
    Library,
    Recent,
    Doctor,
    CacheStatus,
    Logs,
    Operations,
}

impl RefreshRead {
    fn request(self) -> Request {
        match self {
            Self::Playlists => Request::PlaylistsList { provider: None },
            Self::Library => Request::LibraryList {
                offset: 0,
                limit: 100,
                provider: None,
            },
            Self::Recent => Request::RecentlyPlayed { provider: None },
            Self::Doctor => Request::GetDoctorReport,
            Self::CacheStatus => Request::CacheStatus,
            Self::Logs => Request::LogsTail { lines: 40 },
            Self::Operations => Request::OpsLog {
                limit: 20,
                since_ms: None,
                source: None,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RefreshPlan {
    library: bool,
    diagnostics: bool,
    lyrics: bool,
}

#[allow(clippy::large_enum_variant)]
enum AsyncResult {
    Refresh(Box<RefreshSnapshot>),
    Search {
        query: String,
        result: std::result::Result<Vec<MediaItem>, String>,
    },
    PlaylistTracks {
        playlist_id: String,
        playlist_name: String,
        expected_total: u64,
        result: std::result::Result<Vec<MediaItem>, String>,
    },
    PodcastEpisodes {
        show_uri: String,
        show_name: String,
        result: std::result::Result<Vec<MediaItem>, String>,
    },
    DevicesFetched {
        result: std::result::Result<Vec<Device>, String>,
    },
    ArtistAlbums {
        artist_uri: String,
        result: std::result::Result<Vec<MediaItem>, String>,
    },
    ArtistTopTracks {
        artist_uri: String,
        result: std::result::Result<Vec<MediaItem>, String>,
    },
    AlbumTracks {
        album_uri: String,
        result: std::result::Result<Vec<MediaItem>, String>,
    },
    Command(Box<std::result::Result<CommandResult, String>>),
    /// Outcome of a `SetVizStyle` commit. The TUI sets the style locally on
    /// Enter so the user sees what they picked immediately; if the daemon
    /// could not persist it (read-only config, full disk, daemon gone) this
    /// puts the old one back rather than leaving the client disagreeing with
    /// the daemon, the config file, and every other client.
    VizStyleCommitted {
        previous: String,
        result: std::result::Result<(), String>,
    },
    /// Outcome of a `SetVizEnabled` commit. The daemon persists this to the
    /// config file now, so it can fail and the TUI has already flipped the
    /// layout optimistically.
    ///
    /// Carries no "previous" snapshot on purpose. Unlike the pickers, which
    /// are modal and admit one commit at a time, `v` can be pressed twice
    /// before either answer lands — and two snapshots taken at opposite
    /// moments, restored in order, leave the TUI on the *first* toggle's
    /// starting value rather than the daemon's. Failure re-reads the daemon
    /// instead of trusting a snapshot.
    VizEnabledCommitted {
        result: std::result::Result<(), String>,
    },
    /// Outcome of a `SetVizSource` commit — see `VizEnabledCommitted`.
    VizSourceCommitted {
        result: std::result::Result<(), String>,
    },
    /// Visualizer state re-read from the daemon after a rejected write, so
    /// the TUI lands on what the daemon actually holds. Boxed: the largest
    /// `AsyncResult` variant sets the size of every message on this channel.
    VizStatusRefetched {
        diagnostics: Box<spotuify_protocol::VizDiagnostics>,
    },
    /// Outcome of a `SetTheme` commit — same contract as
    /// `VizStyleCommitted`: the colours already changed on Enter, so a
    /// failed write has to put the old ones back.
    ThemeCommitted {
        previous: Box<spotuify_core::ThemeSpec>,
        result: std::result::Result<(), String>,
    },
    /// The daemon's theme list, fetched when the picker opens. Held off the
    /// keypress so a slow directory read never blocks input.
    ThemesLoaded {
        result: std::result::Result<Vec<spotuify_core::ThemeSpec>, String>,
    },
    DaemonEvent(DaemonEvent),
    /// Listen-history sessions for the History screen.
    ListenHistory {
        result: std::result::Result<Vec<ListenSession>, String>,
    },
    /// Cover-art fetch result. URL is the version — `apply_async_result`
    /// accepts iff `self.current_art_url == Some(url)`. Stale fetches
    /// (track advanced before our fetch completed) self-discard.
    CoverFetched {
        url: String,
        image: image::DynamicImage,
    },
    SelectedArtFetched {
        url: String,
        image: image::DynamicImage,
    },
    /// Audio-output list for the Shift+O picker, enumerated off the
    /// event loop (CoreAudio device listing + config read can block).
    AudioOutputs {
        outputs: Vec<String>,
        current: Option<String>,
    },
    /// Issuance marker sent before the RPC task can complete.
    SeedStarted {
        generation: u64,
    },
    /// One-shot bootstrap or recovery seed for push-driven state.
    /// Issued on TUI startup, daemon-event reconnect, and
    /// `RecvError::Lagged`. `fetched_at` is the timestamp at which the
    /// seed RPC was issued; apply writes a field only when no newer
    /// event-driven write has happened since.
    Seed {
        /// Monotonic request order. An older request that completes after a
        /// newer one is discarded as a whole.
        generation: u64,
        playback: Option<Playback>,
        queue: Option<Queue>,
        devices: Option<Vec<Device>>,
        viz: Option<spotuify_protocol::VizDiagnostics>,
        /// Outer `None`: seed RPC failed / returned an unexpected shape, so
        /// preserve the last known catalogue. `Some(None)`: a successful
        /// legacy-daemon seed omitted the field, so clear stale capabilities.
        provider_catalog: Option<Option<ProviderCatalog>>,
        preferences: Option<spotuify_core::ClientPreferences>,
        provider_policies: Option<Vec<ProviderPolicyNotice>>,
        /// Recently-played items from the daemon's SQLite cache.
        /// Drives `app.last_played` so the player widget falls back
        /// to something meaningful at t≈0ms when no track is
        /// currently playing — without this the user stares at a
        /// blank widget until the next `SyncFinished` triggers a
        /// refresh (~3-13s depending on rate-limit state).
        recent: Option<Vec<MediaItem>>,
        fetched_at: Instant,
    },
    /// Result of the daemon-owned auth session polled by `LoginModal`.
    /// On success the daemon has already persisted and reloaded auth.
    LoginCompleted {
        attempt_id: LoginAttemptId,
        result: std::result::Result<(), String>,
    },
    /// Latest poll snapshot from the daemon-owned auth session.
    LoginSession {
        attempt_id: LoginAttemptId,
        session: AuthSessionData,
    },
    /// Fired by `tokio::time::sleep` when the cold-start grace timer
    /// elapses. The handler opens the LoginModal only if the
    /// auth-revoked condition still holds — if the daemon
    /// self-healed in the grace window, the modal stays closed.
    OpenLoginModalIfStillNeeded,
    /// Result of fetching reminder schedules + inbox notifications for the
    /// Notifications screen (on screen-open, connect, and `RemindersChanged`).
    RemindersLoaded {
        reminders: Vec<Reminder>,
        notifications: Vec<Notification>,
    },
    /// Result of fetching bookmarks (on screen-open and `BookmarksChanged`).
    BookmarksLoaded {
        bookmarks: Vec<Bookmark>,
    },
    /// Daemon-owned EQ curve (seeded on connect, refreshed on `EqChanged`).
    EqLoaded {
        settings: EqSettings,
        applied: bool,
        limiting: EqLimiting,
    },
    /// A background action finished and only has a toast to show.
    Notice {
        message: String,
        is_error: bool,
    },
}

/// Cell size assumed when the picker is built without querying the terminal.
/// `ratatui-image` uses the same pair for its own no-answer fallback: roughly
/// the 1:2 ratio a character cell has, which is all a non-pixel protocol needs.
const FALLBACK_FONT_SIZE: FontSize = FontSize {
    width: 10,
    height: 20,
};

/// How long tmux gets to answer before we give up on it, and how long any
/// `Picker` constructor gets to return. Generous for a local socket round-trip
/// and short enough that a wedged tmux server cannot stall the TUI's startup.
const TMUX_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// What tmux said about whether anyone can see this window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TmuxProbe {
    /// A client has this window on screen, so the terminal will answer a query.
    Visible,
    /// tmux answered and nobody is watching this window.
    NotVisible,
    /// tmux did not answer: no pane id to ask about, no binary, a wedged
    /// server, or a reply we could not read. Distinct from `NotVisible`
    /// because a non-answer also means every `Picker` constructor is a hazard
    /// — see [`build_picker`].
    Unknown,
}

/// Whether it is safe to ask the terminal what graphics protocol it speaks.
///
/// `Picker::from_query_stdio` writes the query and reads the reply on a
/// DETACHED thread. It gives up on its own timeout, but the thread stays
/// blocked in `io::stdin().read`. It then survives into the TUI's raw-mode
/// session, swallows the first keystroke that finally unblocks it, and runs
/// crossterm's `disable_raw_mode` on the way out — restoring the termios from
/// before the TUI started. The terminal ends up cooked and the TUI deaf to
/// every key after that.
///
/// `ratatui-image` 10 has no bounded variant that avoids this;
/// `from_query_stdio_with_options` only changes how long the *caller* waits,
/// not the thread's fate. So the only fix available is to not ask when the
/// answer is unlikely to come.
async fn terminal_query_is_safe() -> (bool, Option<TmuxProbe>) {
    let probe = if std::env::var_os("TMUX").is_some() {
        let pane = std::env::var("TMUX_PANE").ok();
        Some(tmux_window_visibility("tmux", pane.as_deref()).await)
    } else {
        None
    };
    let safe = query_is_safe(
        std::env::var("SPOTUIFY_NO_TERMINAL_QUERY").ok().as_deref(),
        io::stdin().is_terminal(),
        std::env::var("TERM").ok().as_deref(),
        probe,
    );
    (safe, probe)
}

/// The decision itself, taking the environment as arguments so it can be
/// tested without a terminal. `probe` is `None` outside tmux.
fn query_is_safe(
    opt_out: Option<&str>,
    stdin_is_tty: bool,
    term: Option<&str>,
    probe: Option<TmuxProbe>,
) -> bool {
    if opt_out.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true")) {
        return false;
    }
    // Nothing on the other end of stdin can answer, and the read never
    // returns the escape sequence the parser is waiting for.
    if !stdin_is_tty {
        return false;
    }
    // A tmux window nobody is looking at has no outer terminal to forward the
    // query to, so nothing answers — the case the visualizer gallery hits. A
    // window on someone's screen does, and that is how kitty-in-tmux gets
    // detected at all, so keep asking there. tmux sets `TERM=screen-*` by
    // default, so this has to come before the screen check below or every tmux
    // user loses album art.
    if let Some(probe) = probe {
        return probe == TmuxProbe::Visible;
    }
    // GNU screen has no graphics passthrough, so the query can only ever come
    // back "halfblocks" — there is nothing to win by asking.
    !term.is_some_and(|term| term.starts_with("screen"))
}

/// Ask tmux whether a client has this window on screen.
///
/// `#{session_attached}` is not enough: it counts clients attached to the
/// session including ones looking at a different window, so a TUI launched
/// with `send-keys` into a background window would still run the query with
/// nobody there to answer it. `#{window_active_clients}` counts only the
/// clients this window is actually on screen for.
///
/// `program` is the tmux binary to run; tests point it at a stand-in. Bounded
/// by [`TMUX_PROBE_TIMEOUT`] with `kill_on_drop`, so a wedged server costs a
/// deadline rather than the whole startup, and leaves no child behind.
async fn tmux_window_visibility(program: &str, pane: Option<&str>) -> TmuxProbe {
    let Some(pane) = pane.filter(|pane| is_tmux_pane_id(pane)) else {
        return TmuxProbe::Unknown;
    };
    let probe = tokio::process::Command::new(program)
        .args([
            "display-message",
            "-p",
            "-t",
            pane,
            "#{window_active_clients}",
        ])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(output)) = tokio::time::timeout(TMUX_PROBE_TIMEOUT, probe).await else {
        return TmuxProbe::Unknown;
    };
    if !output.status.success() {
        return TmuxProbe::Unknown;
    }
    match String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
    {
        Ok(0) => TmuxProbe::NotVisible,
        Ok(_) => TmuxProbe::Visible,
        Err(_) => TmuxProbe::Unknown,
    }
}

fn is_tmux_pane_id(value: &str) -> bool {
    value
        .strip_prefix('%')
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Where the picker's protocol guess comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PickerSource {
    /// Ask the terminal. The most accurate, and the only one that touches
    /// stdin — see [`query_is_safe`] for when that is allowed.
    Query,
    /// Read the outer terminal out of the environment. `from_fontsize` is
    /// deprecated in favour of the query, but it is the only constructor that
    /// still recovers an iTerm2/WezTerm protocol through tmux without stdin.
    Environment,
    /// Halfblocks, guessing nothing.
    Plain,
}

/// Pick where the protocol guess comes from.
///
/// The environment is only worth reading when tmux answered cleanly. A
/// [`TmuxProbe::Unknown`] means the tmux we would be reading through is not
/// talking to us, so its `TERM`/`ITERM_SESSION_ID` breadcrumbs describe a
/// session we cannot confirm — guess nothing rather than guess wrong.
fn picker_source(query_is_safe: bool, probe: Option<TmuxProbe>) -> PickerSource {
    if query_is_safe {
        return PickerSource::Query;
    }
    match probe {
        Some(TmuxProbe::Unknown) => PickerSource::Plain,
        _ => PickerSource::Environment,
    }
}

/// Build the image picker, bounded.
///
/// EVERY `ratatui-image` 10 constructor — `halfblocks()` included — calls
/// `detect_tmux_and_outer_protocol_from_env`, which runs
/// `tmux set -p allow-passthrough on` and `wait()`s on it with no timeout
/// whenever `TERM` names tmux. Measured against a stand-in tmux that never
/// exits, `Picker::halfblocks()` blocked for the full 30 s. So there is no
/// "safe" constructor to fall back to and the bound has to live here, around
/// whichever one we pick.
///
/// On timeout the blocking thread is left parked in `wait()`. That leak is
/// benign in a way the stdin-query one is not: it holds no terminal state, so
/// it cannot eat a keystroke or restore a stale termios.
async fn build_picker() -> Result<Picker> {
    let (query_is_safe, probe) = terminal_query_is_safe().await;
    let build = move || match picker_source(query_is_safe, probe) {
        PickerSource::Query => Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks()),
        PickerSource::Environment =>
        {
            #[allow(deprecated)]
            Picker::from_fontsize(FALLBACK_FONT_SIZE)
        }
        PickerSource::Plain => Picker::halfblocks(),
    };

    match tokio::time::timeout(TMUX_PROBE_TIMEOUT, tokio::task::spawn_blocking(build)).await {
        Ok(Ok(picker)) => Ok(picker),
        Ok(Err(err)) => Err(anyhow::anyhow!("failed to build the image picker: {err}")),
        Err(_) => anyhow::bail!(
            "tmux did not respond within {}ms while detecting terminal image support. \
             The tmux server looks wedged — `tmux kill-server`, or start spotuify outside tmux.",
            TMUX_PROBE_TIMEOUT.as_millis(),
        ),
    }
}

impl App {
    async fn new() -> Result<Self> {
        Ok(Self::with_picker(build_picker().await?))
    }

    fn with_picker(picker: Picker) -> Self {
        Self {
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
            picker,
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
            right_rail: RightRailMode::Lyrics,
            fullscreen_panel: None,
            // The daemon seed immediately replaces this compatibility
            // default with its persisted visualization state.
            viz_enabled: true,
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
            binary_fingerprint: current_binary_fingerprint(),
            update_available: false,
            restart_daemon_on_exit: false,
            artist_view: None,
            refresh_requested: false,
            undecodable_event_warned_at: std::collections::HashMap::new(),
            pending_g: false,
            hit_map: std::cell::RefCell::new(crate::hit::HitMap::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_fixture(screen: Screen) -> Self {
        let mut app = Self::with_picker(Picker::halfblocks());
        app.screen = screen;
        app.playback_known = true;
        app.right_rail = RightRailMode::Hidden;
        app.viz_enabled = false;
        app.binary_fingerprint = None;
        app
    }

    fn default_provider_id(&self) -> Option<ProviderId> {
        self.provider_catalog
            .as_ref()
            .and_then(|catalog| catalog.default_provider.clone())
    }

    fn search_route(&self) -> (spotuify_protocol::SearchSourceData, Option<ProviderId>) {
        let Some(catalog) = self.provider_catalog.as_ref() else {
            return (
                spotuify_protocol::SearchSourceData::legacy_default_remote(),
                None,
            );
        };
        let Some(default) = catalog.default_provider.as_ref() else {
            return (spotuify_protocol::SearchSourceData::Local, None);
        };
        let Some(descriptor) = catalog
            .providers
            .iter()
            .find(|provider| &provider.id == default)
        else {
            return (spotuify_protocol::SearchSourceData::Local, None);
        };
        if descriptor.capabilities.search.remote && !descriptor.capabilities.search.kinds.is_empty()
        {
            (
                spotuify_protocol::SearchSourceData::Remote(default.clone()),
                Some(default.clone()),
            )
        } else {
            (
                spotuify_protocol::SearchSourceData::Local,
                Some(default.clone()),
            )
        }
    }

    fn search_kind_supported(
        &self,
        source: &spotuify_protocol::SearchSourceData,
        kind: &MediaKind,
    ) -> bool {
        let spotuify_protocol::SearchSourceData::Remote(provider) = source else {
            return true;
        };
        let Some(catalog) = self.provider_catalog.as_ref() else {
            return true;
        };
        catalog
            .providers
            .iter()
            .find(|descriptor| &descriptor.id == provider)
            .is_some_and(|descriptor| descriptor.capabilities.search.kinds.contains(kind))
    }

    fn advertised_search_kinds(&self) -> Vec<MediaKind> {
        const ORDER: [MediaKind; 6] = [
            MediaKind::Track,
            MediaKind::Artist,
            MediaKind::Album,
            MediaKind::Playlist,
            MediaKind::Show,
            MediaKind::Episode,
        ];
        let Some(catalog) = self.provider_catalog.as_ref() else {
            return ORDER.to_vec();
        };
        let provider = match &self.search_source {
            spotuify_protocol::SearchSourceData::Local
            | spotuify_protocol::SearchSourceData::Hybrid => return ORDER.to_vec(),
            spotuify_protocol::SearchSourceData::Remote(provider) => provider,
        };
        let Some(descriptor) = catalog
            .providers
            .iter()
            .find(|descriptor| &descriptor.id == provider)
        else {
            return Vec::new();
        };
        ORDER
            .into_iter()
            .filter(|kind| descriptor.capabilities.search.kinds.contains(kind))
            .collect()
    }

    fn reconcile_search_kind_filter(&mut self) {
        if self
            .search_kind_filter
            .as_ref()
            .is_some_and(|selected| !self.advertised_search_kinds().contains(selected))
        {
            self.search_kind_filter = None;
            self.selected = 0;
        }
    }

    fn default_uri_scheme(&self) -> Option<UriScheme> {
        let Some(catalog) = self.provider_catalog.as_ref() else {
            // Released daemons do not send a provider catalog. Preserve their
            // one built-in resource namespace without baking a string into the
            // client.
            return Some(UriScheme::Spotify);
        };
        let default = catalog.default_provider.as_ref()?;
        catalog
            .providers
            .iter()
            .find(|provider| &provider.id == default)
            .map(|provider| provider.uri_scheme.clone())
    }

    fn playlist_resource_uri(&self, playlist_id: &str) -> Result<String, UriError> {
        match ResourceUri::parse(playlist_id) {
            Ok(resource) if resource.kind() == MediaKind::Playlist => Ok(resource.as_uri()),
            Ok(resource) => Err(UriError::UnexpectedKind {
                expected: MediaKind::Playlist,
                actual: resource.kind(),
            }),
            Err(UriError::InvalidShape) => ResourceUri::new(
                self.default_uri_scheme().ok_or_else(|| {
                    UriError::UnsupportedScheme("no default provider".to_string())
                })?,
                MediaKind::Playlist,
                playlist_id,
            )
            .map(|resource| resource.as_uri()),
            Err(error) => Err(error),
        }
    }

    fn provider_descriptor_for_resource(
        &self,
        uri: Option<&str>,
    ) -> Option<&spotuify_core::ProviderDescriptor> {
        let catalog = self.provider_catalog.as_ref()?;
        match uri {
            Some(uri) if !uri.starts_with("spotuify:") => {
                let resource = ResourceUri::parse(uri).ok()?;
                catalog
                    .providers
                    .iter()
                    .find(|provider| &provider.uri_scheme == resource.scheme())
            }
            Some(_) | None => {
                let default_id = catalog.default_provider.as_ref()?;
                catalog
                    .providers
                    .iter()
                    .find(|provider| &provider.id == default_id)
            }
        }
    }

    fn provider_allows_resource(
        &self,
        uri: Option<&str>,
        predicate: impl FnOnce(&ProviderCaps) -> bool,
    ) -> bool {
        if self.provider_catalog.is_none() {
            // Older daemons supplied no capability catalog. Preserve the
            // released client's optimistic behavior and let the daemon decide.
            return true;
        }
        self.provider_descriptor_for_resource(uri)
            .is_some_and(|provider| predicate(&provider.capabilities))
    }

    /// Top tracks need a daemon that advertises them. Unlike the other
    /// gates, a missing catalog means "no": a daemon too old to send one
    /// predates `artist-top-tracks`, and an unknown request would drop the
    /// connection rather than fail softly.
    fn supports_artist_top_tracks(&self, artist_uri: &str) -> bool {
        self.provider_catalog.is_some()
            && self.provider_allows_resource(Some(artist_uri), |caps| caps.extras.artist_top_tracks)
    }

    fn provider_allows(&self, predicate: impl FnOnce(&ProviderCaps) -> bool) -> bool {
        self.provider_allows_resource(None, predicate)
    }

    fn default_provider_allows_resources(
        &self,
        uris: &[String],
        predicate: impl FnOnce(&ProviderCaps) -> bool,
    ) -> bool {
        if self.provider_catalog.is_none() {
            return true;
        }
        let Some(provider) = self.provider_descriptor_for_resource(None) else {
            return false;
        };
        predicate(&provider.capabilities)
            && uris.iter().all(|uri| {
                ResourceUri::parse(uri)
                    .is_ok_and(|resource| resource.scheme() == &provider.uri_scheme)
            })
    }

    fn providers_allow_resources(
        &self,
        uris: &[String],
        predicate: impl Fn(&ProviderCaps) -> bool,
    ) -> bool {
        if self.provider_catalog.is_none() {
            return true;
        }
        if uris.is_empty() {
            return self.provider_allows(predicate);
        }
        uris.iter().all(|uri| {
            self.provider_descriptor_for_resource(Some(uri))
                .is_some_and(|provider| predicate(&provider.capabilities))
        })
    }

    fn active_transport_allows(&self, predicate: impl Fn(&ProviderCaps) -> bool) -> bool {
        if self.provider_catalog.is_none() {
            return true;
        }
        // The active transport provider is daemon-owned and is not yet carried
        // on the client seed. Playback item ownership is not authoritative:
        // queue mutations can switch providers before the item changes.
        self.provider_catalog.as_ref().is_some_and(|catalog| {
            catalog
                .providers
                .iter()
                .any(|provider| predicate(&provider.capabilities))
        })
    }

    fn resources_allow(
        &self,
        uris: &[String],
        predicate: impl Fn(&ProviderCaps, &ResourceUri) -> bool,
    ) -> bool {
        // An empty selection is a no-op, not a capability failure. The action's
        // runtime handler no-ops when nothing is selected; never surface
        // "not supported by <provider>" for an empty selection.
        if uris.is_empty() {
            return true;
        }
        if self.provider_catalog.is_none() {
            return true;
        }
        uris.iter().all(|uri| {
            let Ok(resource) = ResourceUri::parse(uri) else {
                return false;
            };
            self.provider_descriptor_for_resource(Some(uri))
                .is_some_and(|provider| predicate(&provider.capabilities, &resource))
        })
    }

    fn active_transport_unavailable_reason(
        &self,
        supports: impl Fn(&spotuify_core::TransportCaps) -> bool,
        unsupported_feature: &str,
    ) -> Option<String> {
        let catalog = self.provider_catalog.as_ref()?;
        if catalog.providers.iter().any(|provider| {
            provider
                .capabilities
                .transport
                .as_ref()
                .is_some_and(&supports)
        }) {
            return None;
        }
        let Some(provider) = self.provider_descriptor_for_resource(None) else {
            if catalog.default_provider.is_none() {
                return Some(format!(
                    "No provider is configured for {unsupported_feature}."
                ));
            }
            return Some(format!(
                "The selected provider is unavailable for {unsupported_feature}."
            ));
        };
        if provider
            .capabilities
            .transport
            .as_ref()
            .is_some_and(supports)
        {
            None
        } else {
            Some(format!(
                "{} does not support {unsupported_feature}.",
                provider.display_name
            ))
        }
    }

    pub(crate) fn queue_unavailable_reason(&self) -> Option<String> {
        self.active_transport_unavailable_reason(
            |transport| transport.queue_read,
            "playback queues",
        )
    }

    pub(crate) fn devices_unavailable_reason(&self) -> Option<String> {
        self.active_transport_unavailable_reason(|transport| transport.devices, "playback devices")
    }

    pub(crate) fn action_supported(&self, action: TuiAction) -> bool {
        use TuiAction as A;

        match action {
            // Tantivy remains useful when a provider has no remote search, or
            // when the registry is intentionally empty.
            A::OpenSearch | A::SubmitSearch => true,
            A::OpenLibrary => self.provider_allows(|caps| {
                caps.library.read_kinds.iter().any(|kind| {
                    matches!(
                        kind,
                        MediaKind::Track | MediaKind::Album | MediaKind::Artist
                    )
                })
            }),
            A::OpenPlaylists => self.provider_allows(|caps| caps.playlists.list),
            A::OpenPodcasts => self.provider_allows(|caps| {
                caps.library.read_kinds.contains(&MediaKind::Show) && caps.catalog.show_episodes
            }),
            A::OpenHistory => self.provider_allows(|caps| caps.catalog.recently_played),
            A::ToggleQueueRail if self.right_rail == RightRailMode::Queue => true,
            A::OpenQueue | A::ToggleQueueRail => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.queue_read)
            }),
            A::QueueSelection => {
                self.providers_allow_resources(&self.selected_queue_target_uris(), |caps| {
                    caps.transport
                        .as_ref()
                        .is_some_and(|transport| transport.queue_add)
                })
            }
            A::OpenDevicePicker => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.devices)
            }),
            A::PlayPause => self.active_transport_allows(|caps| {
                caps.transport.as_ref().is_some_and(|transport| {
                    if self.playback.is_playing {
                        transport.pause
                    } else if self.playback.item.is_some() {
                        transport.resume
                    } else {
                        transport.play
                    }
                })
            }),
            A::PlaySelected => {
                self.providers_allow_resources(&self.selected_play_target_uris(), |caps| {
                    caps.transport
                        .as_ref()
                        .is_some_and(|transport| transport.play)
                })
            }
            A::Next => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.next)
            }),
            A::Previous => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.previous)
            }),
            A::SeekBack | A::SeekForward => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.seek)
            }),
            A::VolumeUp | A::VolumeDown => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.volume)
            }),
            A::ToggleShuffle => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.shuffle)
            }),
            A::CycleRepeat => self.active_transport_allows(|caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.repeat)
            }),
            A::LikeSelection => {
                let mut uris = self.selected_target_uris();
                if uris.is_empty() {
                    uris.extend(self.playback.item.as_ref().map(|item| item.uri.clone()));
                }
                if uris.is_empty() {
                    self.provider_allows(|caps| {
                        !caps.library.save_kinds.is_empty() || !caps.library.follow_kinds.is_empty()
                    })
                } else {
                    self.resources_allow(&uris, |caps, resource| {
                        if resource.kind() == MediaKind::Artist {
                            caps.library.can_follow(&resource.kind())
                        } else {
                            caps.library.can_save(&resource.kind())
                        }
                    })
                }
            }
            A::UnsaveSelection => {
                let uris = self.selected_target_uris();
                self.resources_allow(&uris, |caps, resource| {
                    if resource.kind() == MediaKind::Artist {
                        caps.library.can_follow(&resource.kind())
                    } else {
                        caps.library.can_save(&resource.kind())
                    }
                })
            }
            A::AddSelectionToPlaylist => self
                .default_provider_allows_resources(&self.playlist_add_target_uris(), |caps| {
                    caps.playlists.add
                }),
            A::DeleteSelectedPlaylist => {
                let uri = self
                    .selected_playlist_target()
                    .and_then(|(playlist, _)| self.playlist_resource_uri(&playlist).ok());
                self.provider_allows_resource(uri.as_deref(), |caps| caps.playlists.unfollow)
            }
            A::OpenSelected => match self.screen {
                Screen::Playlists if self.playlist_selected == 0 => true,
                Screen::Playlists => {
                    let uri = self
                        .selected_playlist_target()
                        .and_then(|(playlist, _)| self.playlist_resource_uri(&playlist).ok());
                    self.provider_allows_resource(uri.as_deref(), |caps| caps.playlists.item_read)
                }
                Screen::Podcasts => {
                    let uri = self
                        .selected_podcast_show_uri
                        .as_deref()
                        .map(str::to_string)
                        .or_else(|| self.selected_item().map(|item| item.uri));
                    self.provider_allows_resource(uri.as_deref(), |caps| caps.catalog.show_episodes)
                }
                _ => true,
            },
            A::OpenSelectedArtist => {
                let uri = self.selected_item().map(|item| item.uri);
                self.provider_allows_resource(uri.as_deref(), |caps| caps.catalog.artist_albums)
            }
            A::OpenSelectedAlbum => {
                let uri = self.selected_item().map(|item| item.uri);
                self.provider_allows_resource(uri.as_deref(), |caps| caps.catalog.album_tracks)
            }
            _ => true,
        }
    }

    pub(crate) fn screen_supported(&self, screen: Screen) -> bool {
        self.action_supported(screen_action(screen))
    }

    fn unavailable_actions(&self) -> HashSet<TuiAction> {
        default_actions()
            .into_iter()
            .filter_map(|action| (!self.action_supported(action.id)).then_some(action.id))
            .collect()
    }

    fn unsupported_action_message(&self, action: TuiAction) -> String {
        // Name the provider that actually failed the check: for a resource-
        // scoped action, that's the owner of the selected resource (which may
        // be a non-default secondary provider), not the default provider.
        let target = self.blocking_action_target_uri(action);
        let provider = self
            .provider_descriptor_for_resource(target.as_deref())
            .map(|descriptor| descriptor.id.to_string())
            .or_else(|| self.default_provider_id().map(|id| id.to_string()))
            .unwrap_or_else(|| "selected provider".to_string());
        let label = crate::tui_actions::action_spec(action).map_or("Action", |spec| spec.label);
        format!("{label} is not supported by {provider}")
    }

    /// A representative selected-resource URI for the action, used to name the
    /// provider that blocked it. `None` for actions that route to the default
    /// provider (or have no selection), which resolves back to the default.
    fn blocking_action_target_uri(&self, action: TuiAction) -> Option<String> {
        use TuiAction as A;
        match action {
            A::QueueSelection => self.selected_queue_target_uris().into_iter().next(),
            A::PlaySelected => self.selected_play_target_uris().into_iter().next(),
            A::LikeSelection | A::UnsaveSelection => self.selected_target_uris().into_iter().next(),
            A::AddSelectionToPlaylist => self.playlist_add_target_uris().into_iter().next(),
            A::DeleteSelectedPlaylist => self
                .selected_playlist_target()
                .and_then(|(playlist, _)| self.playlist_resource_uri(&playlist).ok()),
            A::OpenSelectedArtist | A::OpenSelectedAlbum => {
                self.selected_item().map(|item| item.uri)
            }
            _ => None,
        }
    }

    fn search_event_matches_provider(&self, provider: &Option<ProviderId>) -> bool {
        self.search_provider
            .as_ref()
            .is_none_or(|expected| provider.as_ref() == Some(expected))
    }

    /// Recompute `search_results` from each pane's offset-keyed pages
    /// in deterministic order: kinds in render priority (Tracks first),
    /// pages within a kind in ascending offset order, items within a
    /// page in arrival order. URIs that appear in multiple pages /
    /// kinds resolve to the first occurrence, so a stable position is
    /// reserved as soon as the URI is first seen.
    ///
    /// Called whenever a `SearchPage` event updates a pane. Cost is
    /// O(N) in total search items, which is bounded by Spotify's
    /// `limit + offset ≤ 1000` wall (~6,000 items across all six
    /// kinds at most) — well below the threshold where a more clever
    /// incremental update would be worth the complexity.
    pub(crate) fn rebuild_search_results(&mut self) {
        use std::collections::HashSet;
        const RENDER_ORDER: [MediaKind; 6] = [
            MediaKind::Track,
            MediaKind::Artist,
            MediaKind::Album,
            MediaKind::Playlist,
            MediaKind::Show,
            MediaKind::Episode,
        ];
        let mut combined = Vec::with_capacity(self.search_results.len());
        let mut seen: HashSet<String> = HashSet::new();
        for kind in RENDER_ORDER {
            let Some(pane) = self.search_panes.get(&kind) else {
                continue;
            };
            for page in pane.pages.values() {
                for item in page {
                    if seen.insert(item.uri.clone()) {
                        combined.push(item.clone());
                    }
                }
            }
        }
        self.search_results = combined;
    }

    pub(crate) fn visible_items(&self) -> Vec<MediaItem> {
        if self.fullscreen_panel == Some(FullscreenPanel::Queue) {
            return if self.queue.session_active {
                self.queue.items.clone()
            } else {
                Vec::new()
            }
            .into_iter()
            .filter(|item| matches_filter(&self.list_filter_query, media_item_filter_text(item)))
            .collect();
        }
        let items: Vec<MediaItem> = match self.screen {
            Screen::Player if self.queue.session_active => self.queue.items.clone(),
            Screen::Player => Vec::new(),
            // History flattens its sessions (newest first) into a track list so
            // the standard selection / play / queue / go-to actions just work.
            Screen::History => self
                .history_sessions
                .iter()
                .flat_map(|session| session.tracks.iter().cloned())
                .collect(),
            Screen::Search => {
                // Client-side view refinement (the macOS search uses the
                // daemon's Request::Search sort/kinds; the TUI streams into
                // per-kind panes, so we refine the streamed set for display).
                let mut results = self.search_results.clone();
                if let Some(kind) = self.search_kind_filter.as_ref() {
                    results.retain(|item| &item.kind == kind);
                }
                match self.search_sort {
                    SearchSortData::Relevance => {}
                    SearchSortData::Name => results.sort_by_key(|item| item.name.to_lowercase()),
                    SearchSortData::Duration => results.sort_by_key(|item| item.duration_ms),
                    SearchSortData::Artist => {
                        results.sort_by_key(|item| item.subtitle.to_lowercase())
                    }
                    SearchSortData::Date => {
                        results.sort_by_key(|item| std::cmp::Reverse(item.release_date))
                    }
                }
                results
            }
            Screen::Library => self
                .library_items
                .iter()
                .filter(|item| !matches!(item.kind, MediaKind::Show | MediaKind::Episode))
                .cloned()
                .collect(),
            Screen::Podcasts if self.selected_podcast_show_uri.is_some() => {
                self.podcast_episodes.clone()
            }
            Screen::Podcasts => self
                .library_items
                .iter()
                .filter(|item| item.kind == MediaKind::Show)
                .cloned()
                .collect(),
            Screen::Playlists if self.is_liked_songs_open() => self.liked_songs_items(),
            Screen::Playlists if self.selected_playlist_id.is_some() => {
                self.playlist_tracks.clone()
            }
            _ => Vec::new(),
        };
        items
            .into_iter()
            .filter(|item| matches_filter(&self.list_filter_query, media_item_filter_text(item)))
            .collect()
    }

    /// The item under the cursor. `selected` indexes the FILTERED /
    /// SORTED visible list — never index the raw backing arrays with
    /// it (with a filter or sort active the raw index lands on a
    /// different item entirely).
    pub(crate) fn selected_visible_item(&self) -> Option<MediaItem> {
        self.visible_items().into_iter().nth(self.selected)
    }

    /// Cycle the search-results sort (client-side display order). Resets the
    /// cursor so the user lands at the top of the re-ordered list.
    pub(crate) fn cycle_search_sort(&mut self) {
        self.search_sort = match self.search_sort {
            SearchSortData::Relevance => SearchSortData::Name,
            SearchSortData::Name => SearchSortData::Duration,
            SearchSortData::Duration => SearchSortData::Artist,
            SearchSortData::Artist => SearchSortData::Date,
            SearchSortData::Date => SearchSortData::Relevance,
        };
        self.selected = 0;
        self.toast = info_toast!(format!("Sort: {}", search_sort_label(self.search_sort)));
    }

    /// Cycle the search type filter through All → each kind → All.
    pub(crate) fn cycle_search_kind_filter(&mut self) {
        let supported = self.advertised_search_kinds();
        self.search_kind_filter = match self.search_kind_filter.as_ref() {
            None => supported.first().cloned(),
            Some(selected) => supported
                .iter()
                .position(|kind| kind == selected)
                .and_then(|index| supported.get(index + 1).cloned()),
        };
        self.selected = 0;
        let label = self
            .search_kind_filter
            .as_ref()
            .map_or("All", |kind| kind.label());
        self.toast = info_toast!(format!("Filter: {label}"));
    }

    pub(crate) fn liked_songs_items(&self) -> Vec<MediaItem> {
        self.library_items
            .iter()
            .filter(|item| item.kind == MediaKind::Track)
            .cloned()
            .collect()
    }

    pub(crate) fn is_liked_songs_open(&self) -> bool {
        self.selected_playlist_id.as_deref() == Some(LIKED_SONGS_PLAYLIST_ID)
    }

    fn is_normal_playlist_open(&self) -> bool {
        self.screen == Screen::Playlists
            && self.selected_playlist_id.is_some()
            && !self.is_liked_songs_open()
    }

    pub(crate) fn visible_playlist_occurrences(&self) -> Vec<(usize, MediaItem)> {
        self.playlist_tracks
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                matches_filter(&self.list_filter_query, media_item_filter_text(item))
            })
            .map(|(position, item)| (position, item.clone()))
            .collect()
    }

    fn selected_playlist_occurrence_positions(&self) -> Vec<usize> {
        let Some(playlist_id) = self.selected_playlist_id.as_deref() else {
            return Vec::new();
        };
        if self.playlist_marks_playlist_id.as_deref() == Some(playlist_id)
            && !self.playlist_marked_positions.is_empty()
        {
            let mut positions = self
                .playlist_marked_positions
                .iter()
                .copied()
                .filter(|position| *position < self.playlist_tracks.len())
                .collect::<Vec<_>>();
            positions.sort_unstable();
            return positions;
        }
        self.visible_playlist_occurrences()
            .get(self.selected)
            .map(|(position, _)| vec![*position])
            .unwrap_or_default()
    }

    fn hidden_marked_playlist_occurrence_count(&self) -> usize {
        if self.playlist_marks_playlist_id != self.selected_playlist_id {
            return 0;
        }
        let visible_positions = self
            .visible_playlist_occurrences()
            .into_iter()
            .map(|(position, _)| position)
            .collect::<HashSet<_>>();
        self.playlist_marked_positions
            .iter()
            .filter(|position| {
                **position < self.playlist_tracks.len() && !visible_positions.contains(position)
            })
            .count()
    }

    fn selected_playlist_occurrence_refs(&self) -> Option<Vec<PlaylistItemOccurrenceRef>> {
        let mut grouped: Vec<(ResourceUri, Vec<u32>)> = Vec::new();
        for position in self.selected_playlist_occurrence_positions() {
            let item = self.playlist_tracks.get(position)?;
            let uri = ResourceUri::parse(&item.uri).ok()?;
            let position = u32::try_from(position).ok()?;
            if let Some((_, positions)) =
                grouped.iter_mut().find(|(candidate, _)| candidate == &uri)
            {
                positions.push(position);
            } else {
                grouped.push((uri, vec![position]));
            }
        }
        grouped
            .into_iter()
            .map(|(uri, positions)| PlaylistItemOccurrenceRef::new(uri, positions).ok())
            .collect()
    }

    fn selected_item(&self) -> Option<MediaItem> {
        self.visible_items().get(self.selected).cloned()
    }

    fn selected_playlist(&self) -> Option<Playlist> {
        let index = self.playlist_selected.checked_sub(1)?;
        self.filtered_playlists().get(index).cloned()
    }

    pub(crate) fn selected_artwork_subject(&self) -> Option<ArtworkSubject> {
        match self.screen {
            Screen::Playlists if self.selected_playlist_id.is_none() => {
                self.selected_playlist().and_then(|playlist| {
                    self.playlist_resource_uri(&playlist.id)
                        .ok()
                        .map(|uri| ArtworkSubject::from_playlist(&playlist, uri))
                })
            }
            Screen::Library | Screen::Podcasts | Screen::Search => {
                self.selected_item().and_then(|item| {
                    matches!(
                        item.kind,
                        MediaKind::Album
                            | MediaKind::Playlist
                            | MediaKind::Show
                            | MediaKind::Episode
                    )
                    .then(|| ArtworkSubject::from_media_item(&item))
                })
            }
            _ => None,
        }
    }

    pub(crate) fn current_action_context(&self) -> ActionContext {
        if let Some(panel) = self.fullscreen_panel {
            return match panel {
                FullscreenPanel::Queue => ActionContext::Queue,
                FullscreenPanel::Lyrics => ActionContext::Lyrics,
                FullscreenPanel::Diagnostics => ActionContext::Diagnostics,
                FullscreenPanel::Visualizer => ActionContext::Player,
            };
        }
        if self.screen == Screen::Podcasts && self.selected_podcast_show_uri.is_some() {
            return ActionContext::PodcastEpisodes;
        }
        self.screen.action_context(
            self.search_input_active || self.list_filter_active,
            self.selected_playlist_id.is_some(),
        )
    }

    pub(crate) fn selected_count(&self) -> usize {
        if self.is_normal_playlist_open() {
            if self.playlist_marks_playlist_id == self.selected_playlist_id {
                self.playlist_marked_positions.len()
            } else {
                0
            }
        } else {
            self.marked_uris.len()
        }
    }

    pub(crate) fn selected_target_uris(&self) -> Vec<String> {
        if self.is_normal_playlist_open()
            && self.playlist_marks_playlist_id == self.selected_playlist_id
            && !self.playlist_marked_positions.is_empty()
        {
            let mut positions = self
                .playlist_marked_positions
                .iter()
                .copied()
                .collect::<Vec<_>>();
            positions.sort_unstable();
            return positions
                .into_iter()
                .filter_map(|position| self.playlist_tracks.get(position))
                .map(|item| item.uri.clone())
                .collect();
        }
        let visible = self.visible_items();
        if !self.marked_uris.is_empty() {
            let mut uris = visible
                .iter()
                .filter(|item| self.marked_uris.contains(&item.uri))
                .map(|item| item.uri.clone())
                .collect::<Vec<_>>();
            if uris.is_empty() {
                uris = self.marked_uris.iter().cloned().collect();
                uris.sort();
            }
            return uris;
        }
        self.selected_item()
            .map(|item| vec![item.uri])
            .unwrap_or_default()
    }

    fn playlist_add_target_uris(&self) -> Vec<String> {
        let mut uris = self.selected_target_uris();
        if uris.is_empty() {
            uris.extend(self.playback.item.as_ref().map(|item| item.uri.clone()));
        }
        uris
    }

    pub(crate) fn requests_for_action(&self, action: TuiAction) -> Vec<Request> {
        match action {
            TuiAction::PlaySelected
                if self.screen == Screen::Playlists && self.selected_playlist_id.is_some() =>
            {
                let Some(item) = self.selected_item() else {
                    return Vec::new();
                };
                let context_uri = if self.is_liked_songs_open() {
                    LIKED_SONGS_CONTEXT.to_string()
                } else {
                    let Some(uri) = self
                        .selected_playlist_target()
                        .and_then(|(playlist, _)| self.playlist_resource_uri(&playlist).ok())
                    else {
                        return Vec::new();
                    };
                    uri
                };
                vec![Request::PlaybackCommand {
                    command: PlaybackCommand::PlayUri {
                        uri: item.uri,
                        context_uri: Some(context_uri),
                    },
                }]
            }
            TuiAction::QueueSelection => self
                .selected_queue_target_uris()
                .into_iter()
                .map(|uri| Request::QueueAdd { uri })
                .collect(),
            TuiAction::LikeSelection => self
                .selected_target_uris()
                .into_iter()
                .map(|uri| match ResourceUri::parse(&uri) {
                    Ok(resource) if resource.kind() == MediaKind::Artist => {
                        Request::ArtistFollow { artist: uri }
                    }
                    _ => Request::LibrarySave {
                        uri: Some(uri),
                        current: false,
                    },
                })
                .collect(),
            TuiAction::AddSelectionToPlaylist => {
                let Some((playlist, _)) = self.selected_playlist_target() else {
                    return Vec::new();
                };
                let uris = self.selected_target_uris();
                if uris.is_empty() {
                    Vec::new()
                } else {
                    vec![Request::PlaylistAddItems {
                        playlist,
                        uris,
                        provider: None,
                    }]
                }
            }
            TuiAction::DeleteSelectedPlaylist => self
                .selected_playlist_target()
                .map(|(playlist, _)| {
                    vec![Request::PlaylistUnfollow {
                        playlist,
                        provider: None,
                    }]
                })
                .unwrap_or_default(),
            TuiAction::UnsaveSelection => self
                .selected_target_uris()
                .into_iter()
                .map(|uri| match ResourceUri::parse(&uri) {
                    Ok(resource) if resource.kind() == MediaKind::Artist => {
                        Request::ArtistUnfollow { artist: uri }
                    }
                    _ => Request::LibraryUnsave { uri },
                })
                .collect(),
            TuiAction::RemindMe => {
                // TUI quick-schedule: remind about the selection in 1 day. Rich
                // scheduling (presets/recurrence/custom date) lives in the macOS
                // picker and the CLI `spotuify reminder create … --at`.
                let anchor_at_ms = chrono::Local::now().timestamp_millis() + 86_400_000;
                let tz = "UTC".to_string();
                self.selected_target_uris()
                    .into_iter()
                    .map(|uri| Request::ReminderCreate {
                        media_uri: uri,
                        anchor_at_ms,
                        recurrence: spotuify_core::Recurrence::None,
                        tz: tz.clone(),
                        message: None,
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    fn selected_queue_target_uris(&self) -> Vec<String> {
        if self.screen == Screen::Playlists && self.selected_playlist_id.is_none() {
            if self.playlist_selected == 0 {
                return self
                    .liked_songs_items()
                    .into_iter()
                    .map(|item| item.uri)
                    .collect();
            }
            return self
                .selected_playlist()
                .and_then(|playlist| self.playlist_resource_uri(&playlist.id).ok())
                .map(|uri| vec![uri])
                .unwrap_or_default();
        }
        self.selected_target_uris()
    }

    fn selected_play_target_uris(&self) -> Vec<String> {
        if self.screen == Screen::Playlists {
            if self.is_liked_songs_open() {
                return self
                    .selected_item()
                    .map(|item| vec![item.uri])
                    .unwrap_or_default();
            }
            if self.selected_playlist_id.is_none() {
                return self.selected_queue_target_uris();
            }
            return self
                .selected_playlist_target()
                .and_then(|(playlist, _)| self.playlist_resource_uri(&playlist).ok())
                .map(|uri| vec![uri])
                .unwrap_or_default();
        }
        self.selected_item()
            .map(|item| vec![item.uri])
            .unwrap_or_default()
    }

    fn selected_playlist_target(&self) -> Option<(String, String)> {
        if let Some(id) = &self.selected_playlist_id {
            if id == LIKED_SONGS_PLAYLIST_ID {
                return None;
            }
            return Some((
                id.clone(),
                self.selected_playlist_name
                    .clone()
                    .unwrap_or_else(|| "playlist".to_string()),
            ));
        }
        self.selected_playlist()
            .map(|playlist| (playlist.id, playlist.name))
    }

    pub(crate) fn filtered_playlists(&self) -> Vec<Playlist> {
        self.playlists
            .iter()
            .filter(|playlist| !self.inaccessible_playlist_ids.contains(&playlist.id))
            .filter(|playlist| {
                matches_filter(
                    &self.list_filter_query,
                    format!("{} {} {}", playlist.name, playlist.owner, playlist.id),
                )
            })
            .cloned()
            .collect()
    }

    pub(crate) fn filtered_devices(&self) -> Vec<Device> {
        let mut devices = self
            .devices
            .iter()
            .filter(|device| {
                matches_filter(
                    &self.list_filter_query,
                    format!("{} {}", device.name, device.kind),
                )
            })
            .cloned()
            .collect::<Vec<_>>();
        // Stable identity-based order: sorting on `is_active` would
        // make rows jump every time Spotify's active-device telemetry
        // flips during a poll. The active/restricted state is already
        // visible in the row, so it doesn't need to drive ordering.
        // Fall back to name then id for deterministic placement of
        // devices that share an id (shouldn't happen) or whose id is
        // missing in fake/test payloads.
        devices.sort_by(|a, b| {
            a.id.cmp(&b.id).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        });
        devices
    }

    pub(crate) fn filtered_diagnostics_logs(&self) -> Vec<String> {
        self.diagnostics_logs
            .iter()
            .filter(|line| matches_filter(&self.list_filter_query, (*line).clone()))
            .cloned()
            .collect()
    }

    fn clamp_selection(&mut self) {
        let len = self.active_len();
        if len == 0 {
            self.selected = 0;
            self.playlist_selected = 0;
            return;
        }
        if self.screen == Screen::Playlists && self.selected_playlist_id.is_none() {
            self.playlist_selected = self.playlist_selected.min(len - 1);
        } else {
            self.selected = self.selected.min(len - 1);
        }
    }

    fn active_len(&self) -> usize {
        if let Some(panel) = self.fullscreen_panel {
            return match panel {
                FullscreenPanel::Queue => self.visible_items().len(),
                FullscreenPanel::Lyrics | FullscreenPanel::Visualizer => 0,
                FullscreenPanel::Diagnostics => self.filtered_diagnostics_logs().len(),
            };
        }
        match self.screen {
            Screen::Player => self.visible_items().len(),
            Screen::Search | Screen::Library | Screen::Podcasts | Screen::History => {
                self.visible_items().len()
            }
            Screen::Playlists if self.selected_playlist_id.is_some() => self.visible_items().len(),
            Screen::Playlists => self.filtered_playlists().len() + 1,
            Screen::Notifications => self.notifications.len() + self.reminders.len(),
            Screen::Bookmarks => self.bookmarks.len(),
        }
    }

    fn active_selection(&self) -> usize {
        if self.screen == Screen::Playlists && self.selected_playlist_id.is_none() {
            self.playlist_selected
        } else {
            self.selected
        }
    }

    fn set_active_selection(&mut self, index: usize) {
        if self.screen == Screen::Playlists && self.selected_playlist_id.is_none() {
            self.playlist_selected = index;
        } else {
            self.selected = index;
        }
        // Cursor moved by an explicit user-input path (move_up/down,
        // page_up/down, jump_top/bottom, mouse click). On Search we
        // take that as a signal to stop auto-snapping to the
        // preferred kind on each streaming result page.
        if self.screen == Screen::Search {
            self.search_user_steered = true;
        }
        self.clamp_selection();
    }

    fn navigate_search_results(&mut self, next: impl FnOnce(usize, usize) -> usize) -> bool {
        if self.screen != Screen::Search
            || self.fullscreen_panel.is_some()
            || overlay_above_fullscreen_panel(self)
        {
            return false;
        }
        let items = self.visible_items();
        let Some(selected) = items.get(self.selected).or_else(|| items.first()) else {
            self.set_active_selection(0);
            return true;
        };
        // Only this kind is drawn. Keep list movement inside its visible
        // indices; Tab, g-kind and type-tab clicks change the active kind.
        let indices = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (item.kind == selected.kind).then_some(index))
            .collect::<Vec<_>>();
        let position = indices
            .iter()
            .position(|index| *index == self.selected)
            .unwrap_or(0);
        let index = indices[next(position, indices.len()).min(indices.len() - 1)];
        self.set_active_selection(index);
        true
    }

    fn move_down(&mut self) {
        if self.navigate_search_results(next_index) {
            return;
        }
        let next = next_index(self.active_selection(), self.active_len());
        self.set_active_selection(next);
    }

    fn move_up(&mut self) {
        if self.navigate_search_results(prev_index) {
            return;
        }
        let prev = prev_index(self.active_selection(), self.active_len());
        self.set_active_selection(prev);
    }

    fn move_top(&mut self) {
        if self.navigate_search_results(|_, _| 0) {
            return;
        }
        self.set_active_selection(0);
    }

    fn move_bottom(&mut self) {
        if self.navigate_search_results(|_, len| len.saturating_sub(1)) {
            return;
        }
        self.set_active_selection(self.active_len().saturating_sub(1));
    }

    fn page_down(&mut self) {
        if self.navigate_search_results(|position, len| {
            position.saturating_add(10).min(len.saturating_sub(1))
        }) {
            return;
        }
        let len = self.active_len();
        if len == 0 {
            return;
        }
        self.set_active_selection((self.active_selection() + 10).min(len - 1));
    }

    fn page_up(&mut self) {
        if self.navigate_search_results(|position, _| position.saturating_sub(10)) {
            return;
        }
        self.set_active_selection(self.active_selection().saturating_sub(10));
    }

    fn back(&mut self) {
        if self.screen == Screen::Playlists && self.selected_playlist_id.is_some() {
            self.clear_playlist_occurrence_marks();
            self.selected_playlist_id = None;
            self.selected_playlist_name = None;
            self.playlist_tracks.clear();
            self.selected = 0;
        } else if self.screen == Screen::Podcasts && self.selected_podcast_show_uri.is_some() {
            self.selected_podcast_show_uri = None;
            self.selected_podcast_show_name = None;
            self.podcast_episodes.clear();
            self.podcasts_loading = false;
            self.podcasts_error = None;
            self.selected = 0;
        }
    }

    fn clear_playlist_occurrence_marks(&mut self) {
        self.playlist_marked_positions.clear();
        self.playlist_marks_playlist_id = None;
        self.mark_anchor = None;
    }

    fn request_refresh(&mut self) {
        self.refresh_requested = true;
    }

    /// Record an undecodable event and report whether this build should react
    /// to it. Once per kind per minute: this is a bug on our side (an event
    /// field that forgot `#[serde(default)]`), so it has to reach the log, but
    /// a broken 30 Hz kind must neither drown the log nor drive 30 re-seeds a
    /// second. The re-seed is a safety net, not a live sync — one per kind per
    /// window recovers the same state a hundred would.
    fn note_undecodable_event(&mut self, kind: &str) -> bool {
        let now = Instant::now();
        let due = self
            .undecodable_event_warned_at
            .get(kind)
            .is_none_or(|last| now.duration_since(*last) >= UNDECODABLE_EVENT_WARN_INTERVAL);
        if !due {
            return false;
        }
        self.undecodable_event_warned_at
            .insert(kind.to_string(), now);
        tracing::warn!(
            target: "spotuify_tui::events",
            event = %kind,
            "daemon sent a known event this build could not decode; refreshing state"
        );
        true
    }

    /// Adopt the daemon's visualizer state wholesale. Shared by the seed and
    /// by the post-rejection re-read, so a recovery lands exactly where a
    /// fresh seed would put it.
    pub(crate) fn apply_viz_diagnostics(&mut self, viz: spotuify_protocol::VizDiagnostics) {
        self.viz_enabled = viz.enabled;
        self.viz_configured_source = viz.configured_source;
        self.viz_active_source = viz.active_source;
        self.viz_hint = viz.hint;
        self.viz_backend_kind = viz.backend_kind;
    }

    /// Adopt daemon-owned client preferences. Shared by the seed and by
    /// `DaemonEvent::ClientPreferencesChanged` so a live change lands exactly
    /// where a fresh seed would put it.
    pub(crate) fn apply_client_preferences(&mut self, prefs: spotuify_core::ClientPreferences) {
        if let Some(color_scheme) = prefs.viz_color_scheme {
            self.viz_color_scheme = color_scheme;
        }
        // An open picker is showing a preview the daemon has not been told
        // about. Painting the incoming value over it would yank the preview
        // out from under the user mid-scroll, so it lands on what Esc
        // restores instead — which is also the honest answer, since after
        // Esc the value in effect is whatever the daemon now holds.
        if let Some(style) = prefs.viz_style {
            match self.viz_style_picker.as_mut() {
                Some(picker) => {
                    picker.previous_style =
                        spotuify_protocol::normalize_viz_style(&style).to_string();
                }
                None => self.set_viz_style(&style),
            }
        }
        if let Some(theme) = prefs.theme {
            match self.theme_picker.as_mut() {
                Some(picker) => picker.previous = theme,
                None => self.theme = theme,
            }
        }
    }

    pub(crate) fn theme_picker_filtering(&self) -> bool {
        self.theme_picker
            .as_ref()
            .is_some_and(|picker| picker.filter_active)
    }

    /// Themes currently visible in the picker, narrowed by the `/` filter.
    pub(crate) fn theme_picker_rows(&self) -> Vec<&spotuify_core::ThemeSpec> {
        let Some(picker) = self.theme_picker.as_ref() else {
            return Vec::new();
        };
        let filter = picker.filter.trim().to_ascii_lowercase();
        picker
            .themes
            .iter()
            .filter(|theme| filter.is_empty() || theme.name.contains(&filter))
            .collect()
    }

    /// The highlighted theme, if the picker is open and has any rows.
    pub(crate) fn selected_theme_picker_row(&self) -> Option<&spotuify_core::ThemeSpec> {
        let picker = self.theme_picker.as_ref()?;
        self.theme_picker_rows().get(picker.selected).copied()
    }

    /// Adopt a renderer name, normalising anything unknown to `bars` so a
    /// newer daemon's style can never blank the panel.
    pub(crate) fn set_viz_style(&mut self, style: &str) {
        self.viz_style = spotuify_protocol::normalize_viz_style(style).to_string();
    }

    pub(crate) fn viz_style_enum(&self) -> crate::widgets::viz::VizStyle {
        crate::widgets::viz::VizStyle::from_name(&self.viz_style)
    }

    pub(crate) fn viz_state(
        &self,
        viewport: crate::widgets::viz::VizViewport,
    ) -> &std::cell::RefCell<crate::widgets::viz::VizState> {
        &self.viz_states[viewport.index()]
    }

    pub(crate) fn viz_style_picker_filtering(&self) -> bool {
        self.viz_style_picker
            .as_ref()
            .is_some_and(|picker| picker.filter_active)
    }

    /// Rows currently visible in the style picker: every renderer, then the
    /// analyzer sources, narrowed by the `/` filter.
    pub(crate) fn viz_picker_rows(&self) -> Vec<VizPickerRow> {
        use spotuify_protocol::VizSourceKindData;
        let filter = self
            .viz_style_picker
            .as_ref()
            .map(|picker| picker.filter.trim().to_ascii_lowercase())
            .unwrap_or_default();
        spotuify_protocol::VIZ_STYLES
            .iter()
            .map(|style| VizPickerRow::Style(style.name))
            .chain(
                [
                    VizSourceKindData::Auto,
                    VizSourceKindData::Sink,
                    VizSourceKindData::Loopback,
                    VizSourceKindData::None,
                ]
                .into_iter()
                .map(VizPickerRow::Source),
            )
            .filter(|row| filter.is_empty() || row.label().contains(&filter))
            .collect()
    }

    /// The highlighted picker row, if the picker is open and has any rows.
    pub(crate) fn selected_viz_picker_row(&self) -> Option<VizPickerRow> {
        let picker = self.viz_style_picker.as_ref()?;
        self.viz_picker_rows().get(picker.selected).copied()
    }

    /// When a daemon error indicates the OAuth refresh token was
    /// revoked, route the user straight into the in-TUI login flow
    /// instead of dropping them into the generic "Action failed"
    /// modal that ends with "run `spotuify login`". The user should
    /// never have to quit the TUI to recover. Returns `true` when
    /// the error was an auth-revoked variant and was consumed by the
    /// `LoginModal`; the caller should NOT also set `self.error` in
    /// that case.
    fn open_login_modal_if_auth_revoked(&mut self, error: &str) -> bool {
        if auth_error_kind_from_error(error).is_none() {
            return false;
        }
        if self.login_modal.is_none() {
            self.login_modal = Some(LoginModal {
                phase: LoginPhase::AwaitingConfirm,
                session: None,
                attempt_id: None,
                cancel: None,
            });
        }
        // Clear any latent error string so the generic modal does
        // not paint over the login modal on next render.
        self.error = None;
        true
    }

    fn apply_refresh(&mut self, snapshot: RefreshSnapshot) {
        let had_sync = self.last_sync.is_some();
        // Capture before we consume the snapshot's library field below.
        let library_arrived = snapshot.library.is_some();
        self.is_syncing = false;
        self.last_sync = Some(Instant::now());

        // NOTE: playback / queue / devices / cover are *not* applied
        // here. They each have a single authoritative writer:
        //   - `playback`  ← DaemonEvent::PlaybackChanged + Seed
        //   - `queue`     ← DaemonEvent::QueueChanged + Seed
        //   - `devices`   ← DaemonEvent::DevicesChanged + Seed
        //   - `cover` / `current_art_url`  ← derived from PlaybackChanged
        //     via spawn_cover_fetch → AsyncResult::CoverFetched
        // Refresh is now poll-only ancillary state (library/recent/
        // playlists/diagnostics/cache/lyrics/ops/logs).
        if let Some(playlists) = snapshot.playlists {
            self.playlists = playlists;
        }
        if let Some(library) = snapshot.library {
            // Library and Podcasts are separate screens backed by this
            // shared cache. Group kinds stably so each surface retains
            // the provider's relative ordering after it filters the Vec.
            self.library_items = group_library_items_by_surface(library);
        }
        if let Some(recent) = snapshot.recent {
            self.recent_items = recent.clone();
            if let Some(item) = recent.first() {
                self.last_played = Some(item.clone());
            }
            if self.search_results.is_empty() && self.search_query.is_empty() {
                self.search_results = recent;
            }
        }
        if let Some(doctor) = snapshot.doctor {
            self.diagnostics_report = Some(doctor);
        }
        if let Some(cache_status) = snapshot.cache_status {
            self.cache_status = Some(cache_status);
        }
        if let Some(logs) = snapshot.logs {
            self.diagnostics_logs = logs;
        }
        if let Some(operations) = snapshot.operations {
            self.operations = operations;
            if self.operations_cursor >= self.operations.len() {
                self.operations_cursor = self.operations.len().saturating_sub(1);
            }
        }
        if let Some(lyrics) = snapshot.lyrics {
            // Phase 6 — lyrics fetches are async; by the time the result
            // arrives the user may already be on a different track. Drop
            // the result if the lyrics URI no longer matches the active
            // playback URI, so the user never sees stale lyrics scrolling
            // against a different song's progress.
            let active_uri = self.playback.item.as_ref().map(|i| i.uri.as_str());
            if active_uri == Some(lyrics.track_uri.as_str()) {
                self.lyrics_track_uri = Some(lyrics.track_uri);
                self.lyrics_failed_track_uri = None;
                self.lyrics_offset_ms = lyrics.offset_ms;
                self.lyrics = lyrics.lyrics;
                self.lyrics_loading = false;
                self.lyrics_error = if self.lyrics.is_some() {
                    None
                } else {
                    Some("No lyrics found for this track".to_string())
                };
            } else {
                // The user changed tracks while this fetch was in flight.
                // Drop the stale result, but clear the loading flag and ask
                // for another refresh so the now-active track's lyrics get
                // fetched — otherwise `refresh_plan` (gated on
                // `!lyrics_loading`) never re-fetches and the spinner sticks
                // on "Fetching…" forever.
                self.lyrics_loading = false;
                self.refresh_requested = true;
                tracing::debug!(
                    target: "spotuify_tui::merge",
                    lyrics_uri = %lyrics.track_uri,
                    active_uri = active_uri.unwrap_or(""),
                    "tui_lyrics_stale_dropped"
                );
            }
        }
        if let Some(error) = snapshot.lyrics_error {
            self.lyrics_loading = false;
            self.lyrics_error = Some(error);
            if let Some(uri) = snapshot.lyrics_error_track_uri {
                let active_uri = self.playback.item.as_ref().map(|i| i.uri.as_str());
                if active_uri == Some(uri.as_str()) {
                    self.lyrics_failed_track_uri = Some(uri);
                }
            }
        }

        if snapshot.errors.is_empty() {
            if !had_sync {
                self.toast =
                    success_toast!(format!("Synced provider in {}ms", snapshot.elapsed_ms));
            }
        } else {
            let error = snapshot.errors.join("; ");
            tracing::warn!(error, "provider sync finished with errors");
            if !self.open_login_modal_if_auth_revoked(&error) {
                self.error = Some(error);
            }
        }
        // Only mark the library as freshly synced when items
        // actually came back. A timeout or transient error would
        // otherwise put the next attempt on a 15-minute cooldown
        // and the user gets stuck looking at "Fetching your library…"
        // forever.
        if snapshot.library_refresh_attempted && library_arrived {
            self.last_library_sync = Some(Instant::now());
        }
        self.clamp_selection();
    }

    fn tick_progress(&mut self) {
        let now = Instant::now();
        if self.playback.is_playing {
            let elapsed = now.duration_since(self.last_progress_tick).as_millis() as u64;
            self.playback.progress_ms = self.playback.progress_ms.saturating_add(elapsed);
            if let Some(item) = &self.playback.item {
                self.playback.progress_ms = self.playback.progress_ms.min(item.duration_ms);
            }
        }
        self.last_progress_tick = now;
    }

    /// Merge a freshly polled playback snapshot into local state.
    ///
    /// Spotify's `/me/player` reports a position that was true *at the
    /// moment Spotify processed the request*, not at the moment we
    /// receive the response. Overwriting our smoothly-ticking local
    /// progress with that stale value yanks the seek bar backwards by
    /// the round-trip latency every poll cycle.
    ///
    /// Strategy: only re-anchor `progress_ms` when an event the user
    /// would expect to cause a jump has occurred. Between such events,
    /// keep ticking from the last anchor — that's what makes the bar
    /// feel synced with the audio.
    fn merge_playback(&mut self, incoming: spotuify_core::Playback) {
        // First confirmed answer from the daemon (even an empty
        // playback) flips the spinner off. Without this, the
        // "Connecting…" state would persist for accounts where Spotify
        // is genuinely idle.
        self.playback_known = true;
        let current_uri = self.playback.item.as_ref().map(|i| i.uri.as_str());
        let incoming_uri = incoming.item.as_ref().map(|i| i.uri.as_str());
        let track_changed = current_uri != incoming_uri;
        let is_playing_changed = self.playback.is_playing != incoming.is_playing;
        let shuffle_changed = self.playback.shuffle != incoming.shuffle;
        let repeat_changed = self.playback.repeat != incoming.repeat;
        let device_changed = self.playback.device.as_ref().map(|d| d.id.clone())
            != incoming.device.as_ref().map(|d| d.id.clone());

        // Phase 6 — when the daemon labels the snapshot as
        // PlayerEvent or CommandResult, it's authoritative: trust
        // the progress completely (event-derived state always beats
        // the local extrapolation guess). Same-track drift > 1.5s
        // also re-anchors so remote-device seeks don't drift.
        let authoritative = matches!(
            incoming.source,
            Some(spotuify_core::PlaybackStateSource::PlayerEvent)
                | Some(spotuify_core::PlaybackStateSource::CommandResult)
        );
        let drift_ms = (incoming.progress_ms as i64 - self.playback.progress_ms as i64).abs();
        let drift_reanchor = !track_changed && drift_ms > 1500;
        if drift_reanchor || authoritative {
            tracing::debug!(
                target: "spotuify_tui::merge",
                drift_ms,
                source = ?incoming.source,
                "tui_progress_reanchored"
            );
        }

        // While a Next/Previous is in flight, ignore refreshes that
        // still report the OLD track. Once Spotify has transitioned
        // (or the window expires), normal merging resumes.
        //
        // Phase 6 exception: a PlayerEvent / CommandResult snapshot
        // bypasses the guard — those signals come from the source of
        // truth and should never be held back.
        let awaiting = self
            .awaiting_track_change_until
            .filter(|deadline| Instant::now() < *deadline)
            .is_some();
        if awaiting && incoming_uri != current_uri && !authoritative {
            // Pull in everything except the optimistic progress + item;
            // stale Web API polls often report the old track or no
            // active session while Spotify is still activating the new
            // Connect target.
            let preserved_progress = self.playback.progress_ms;
            let preserved_item = self.playback.item.clone();
            self.playback = incoming;
            self.playback.progress_ms = preserved_progress;
            self.playback.item = preserved_item;
            return;
        }
        // Track has changed (or the window expired) — clear the guard.
        if track_changed {
            self.awaiting_track_change_until = None;
        }

        // First-ever sync (no anchor yet, local progress is 0).
        let first_sync = self.last_sync.is_none() && self.playback.item.is_none();

        let must_resync = track_changed
            || is_playing_changed
            || shuffle_changed
            || repeat_changed
            || device_changed
            || first_sync
            || authoritative
            || drift_reanchor;

        if must_resync {
            self.playback = incoming;
            self.last_progress_tick = Instant::now();
        } else {
            // Pull in everything from the snapshot EXCEPT the stale
            // progress timestamp, so the bar keeps ticking smoothly.
            let preserved_progress = self.playback.progress_ms;
            self.playback = incoming;
            self.playback.progress_ms = preserved_progress;
            // Do not reset `last_progress_tick`: tick_progress already
            // advances real time since the last frame; leaving the
            // anchor alone keeps the rate accurate.
        }
    }

    #[cfg(test)]
    fn apply_async_result(&mut self, result: AsyncResult) {
        let (dummy_tx, _rx) = mpsc::unbounded_channel();
        self.apply_async_result_with(result, &dummy_tx);
    }

    fn apply_async_result_with(
        &mut self,
        result: AsyncResult,
        async_tx: &mpsc::UnboundedSender<AsyncResult>,
    ) {
        let should_sync_selected_art = !matches!(
            &result,
            AsyncResult::CoverFetched { .. }
                | AsyncResult::SelectedArtFetched { .. }
                | AsyncResult::LoginSession { .. }
                | AsyncResult::OpenLoginModalIfStillNeeded
        );
        match result {
            AsyncResult::Refresh(snapshot) => self.apply_refresh(*snapshot),
            AsyncResult::Search { query, result } => {
                if query != self.search_query {
                    tracing::debug!(query, current = %self.search_query, "dropping stale search result");
                    return;
                }
                // Under streaming-search the SearchStream ack arrives
                // here BEFORE any pages have streamed in. We only use
                // this path to surface daemon-side request failures
                // (timeout, connection refused). On success the actual
                // results land via DaemonEvent::SearchPage; is_searching
                // is cleared by DaemonEvent::SearchComplete.
                if let Err(error) = result {
                    self.is_searching = false;
                    if !self.open_login_modal_if_auth_revoked(&error) {
                        self.error = Some(error);
                    }
                    self.clamp_selection();
                }
            }
            AsyncResult::PlaylistTracks {
                playlist_id,
                playlist_name,
                expected_total,
                result,
            } => {
                self.action_in_flight = false;
                match result {
                    Ok(tracks) => {
                        // Raw positions belong to the loaded snapshot. Any reload
                        // can reorder rows, even when the playlist id is unchanged.
                        self.clear_playlist_occurrence_marks();
                        self.selected_playlist_id = Some(playlist_id);
                        self.selected_playlist_name = Some(playlist_name);
                        self.playlist_tracks = tracks;
                        self.selected = 0;
                        self.toast =
                            info_toast!(if self.playlist_tracks.is_empty() && expected_total > 0 {
                                "Loading tracks...".to_string()
                            } else {
                                format!("Loaded {} tracks", self.playlist_tracks.len())
                            });
                    }
                    Err(error) => {
                        if playlist_tracks_forbidden(&error) {
                            self.inaccessible_playlist_ids.insert(playlist_id);
                            self.toast = info_toast!(format!(
                                "Tracks for {playlist_name} are restricted by the provider for third-party apps"
                            ));
                        } else if !self.open_login_modal_if_auth_revoked(&error) {
                            self.error = Some(error);
                        }
                    }
                }
                self.clamp_selection();
            }
            AsyncResult::ThemesLoaded { result } => match result {
                Ok(themes) => open_theme_picker(self, themes),
                Err(error) => self.toast = error_toast!(format!("Themes: {error}")),
            },
            AsyncResult::ThemeCommitted { previous, result } => {
                if let Err(error) = result {
                    self.theme = *previous;
                    self.toast = error_toast!(format!("Theme: {error}"));
                }
            }
            AsyncResult::VizEnabledCommitted { result } => {
                if let Err(error) = result {
                    self.toast = error_toast!(format!("Could not set visualizer: {error}"));
                    request_viz_status(async_tx);
                }
            }
            AsyncResult::VizSourceCommitted { result } => {
                if let Err(error) = result {
                    self.toast = error_toast!(format!("Could not set visualizer source: {error}"));
                    request_viz_status(async_tx);
                }
            }
            AsyncResult::VizStatusRefetched { diagnostics } => {
                self.apply_viz_diagnostics(*diagnostics);
            }
            AsyncResult::VizStyleCommitted { previous, result } => {
                // Success needs no handling: `ClientPreferencesChanged` is
                // the confirmation, and it has already applied the value.
                if let Err(error) = result {
                    self.set_viz_style(&previous);
                    self.toast = error_toast!(format!("Could not set visualizer style: {error}"));
                }
            }
            AsyncResult::Command(result) => {
                self.action_in_flight = false;
                match *result {
                    Ok(result) => {
                        if let Some(playback) = result.playback {
                            let new_art_url =
                                playback.item.as_ref().and_then(|i| i.image_url.clone());
                            self.merge_playback(playback);
                            self.playback_updated_at = Some(Instant::now());
                            self.handle_art_url_change(new_art_url, async_tx);
                            self.request_lyrics_if_visible();
                        }
                        if let Some(queue) = result.queue {
                            self.apply_queue_snapshot(queue);
                        }
                        if let Some(devices) = result.devices {
                            self.devices = devices;
                        }
                        if let Some(message) = result.message {
                            self.toast = success_toast!(message);
                        }
                        if result.request_refresh {
                            self.request_refresh();
                        }
                    }
                    Err(error) => {
                        if !self.open_login_modal_if_auth_revoked(&error) {
                            self.error = Some(error);
                        }
                    }
                }
                self.clamp_selection();
            }
            AsyncResult::ArtistAlbums { artist_uri, result } => {
                let mut auto_load: Option<String> = None;
                if let Some(view) = self.artist_view.as_mut() {
                    if view.artist_uri != artist_uri {
                        return;
                    }
                    view.loading_albums = false;
                    match result {
                        Ok(items) => {
                            view.albums = items;
                            view.error = None;
                            // If we arrived here by navigating to a specific
                            // album, select it; otherwise the first album.
                            let target = view.pending_album_uri.take();
                            let (idx, uri) = {
                                let visible = view.visible_albums();
                                let idx = target
                                    .as_deref()
                                    .and_then(|t| visible.iter().position(|a| a.uri == t))
                                    .unwrap_or(0);
                                (idx, visible.get(idx).map(|a| a.uri.clone()))
                            };
                            view.album_selected = idx;
                            auto_load = uri;
                        }
                        Err(err) => view.error = Some(err),
                    }
                }
                if let Some(album_uri) = auto_load {
                    load_album_tracks(self, async_tx, album_uri);
                }
            }
            AsyncResult::ArtistTopTracks { artist_uri, result } => {
                let Some(view) = self.artist_view.as_mut() else {
                    return;
                };
                if view.artist_uri != artist_uri {
                    return;
                }
                // A failure stays inside the Popular pane: the album panes
                // (and `view.error`) belong to the discography request.
                match result {
                    Ok(items) => {
                        view.top_tracks = items;
                        view.top_selected = 0;
                        view.top_tracks_state = TopTracksState::Loaded;
                    }
                    Err(err) => {
                        view.top_tracks.clear();
                        view.top_tracks_state = TopTracksState::Failed(err);
                        if view.focus == ArtistViewSide::Popular {
                            view.focus = ArtistViewSide::Albums;
                        }
                    }
                }
            }
            AsyncResult::AlbumTracks { album_uri, result } => {
                if let Some(view) = self.artist_view.as_mut() {
                    let expected_uri = view
                        .visible_albums()
                        .get(view.album_selected)
                        .map(|a| a.uri.clone());
                    if expected_uri.as_deref() != Some(&album_uri) {
                        // Result is for a different album than the
                        // user has focused now; drop it.
                        return;
                    }
                    view.loading_tracks = false;
                    match result {
                        Ok(items) => {
                            view.album_tracks = items;
                            view.track_selected = 0;
                            view.error = None;
                        }
                        Err(err) => view.error = Some(err),
                    }
                }
            }
            AsyncResult::PodcastEpisodes {
                show_uri,
                show_name,
                result,
            } => {
                self.action_in_flight = false;
                if self.selected_podcast_show_uri.as_deref() != Some(show_uri.as_str()) {
                    return;
                }
                self.podcasts_loading = false;
                match result {
                    Ok(episodes) => {
                        self.selected_podcast_show_name = Some(show_name);
                        self.podcast_episodes = episodes;
                        self.podcasts_error = None;
                        self.selected = 0;
                    }
                    Err(error) => {
                        self.podcasts_error = Some(error.clone());
                        if !self.open_login_modal_if_auth_revoked(&error) {
                            self.error = Some(error);
                        }
                    }
                }
            }
            AsyncResult::DevicesFetched { result } => match result {
                Ok(devices) => {
                    self.devices = devices;
                    let len = self.filtered_devices().len();
                    if let Some(picker) = self.device_picker.as_mut() {
                        picker.selected = picker.selected.min(len.saturating_sub(1));
                    }
                }
                Err(error) => self.toast = error_toast!(error),
            },
            AsyncResult::ListenHistory { result } => {
                self.history_loading = false;
                match result {
                    Ok(sessions) => {
                        self.history_sessions = sessions;
                        self.history_error = None;
                        if self.screen == Screen::History {
                            self.selected = 0;
                            self.clamp_selection();
                        }
                    }
                    Err(err) => self.history_error = Some(err),
                }
            }
            AsyncResult::DaemonEvent(event) => self.apply_daemon_event(event, async_tx),
            AsyncResult::CoverFetched { url, image } => {
                if self.current_art_url.as_deref() == Some(url.as_str()) {
                    self.palette = if terminal_color_enabled() {
                        UiPalette::from_cover(&image).unwrap_or_default()
                    } else {
                        UiPalette::default()
                    };
                    self.cover = Some(self.picker.new_resize_protocol(image));
                } else {
                    tracing::debug!(
                        target: "spotuify_tui::merge",
                        stale_url = %url,
                        "tui_cover_stale_dropped"
                    );
                }
            }
            AsyncResult::SelectedArtFetched { url, image } => {
                if self.selected_art_url.as_deref() == Some(url.as_str()) {
                    self.selected_art_cover = Some(self.picker.new_resize_protocol(image));
                } else {
                    tracing::debug!(
                        target: "spotuify_tui::merge",
                        stale_url = %url,
                        "tui_selected_art_stale_dropped"
                    );
                }
            }
            AsyncResult::AudioOutputs {
                mut outputs,
                current,
            } => {
                outputs.insert(0, SYSTEM_AUDIO_OUTPUT_LABEL.to_string());
                let selected = current
                    .as_deref()
                    .and_then(|name| outputs.iter().position(|o| o == name))
                    .unwrap_or(0);
                self.audio_output_picker = Some(AudioOutputPickerModal { outputs, selected });
            }
            AsyncResult::SeedStarted { generation } => {
                self.latest_seed_requested_generation =
                    self.latest_seed_requested_generation.max(generation);
            }
            AsyncResult::Seed {
                generation,
                playback,
                queue,
                devices,
                viz,
                provider_catalog,
                preferences,
                provider_policies,
                recent,
                fetched_at,
            } => {
                self.apply_seed(
                    generation,
                    playback,
                    queue,
                    devices,
                    viz,
                    provider_catalog,
                    preferences,
                    provider_policies,
                    recent,
                    fetched_at,
                    async_tx,
                );
                // Bootstrap the reminders inbox so the Notifications badge/screen
                // is populated as soon as the client connects.
                spawn_load_reminders(async_tx);
            }
            AsyncResult::LoginCompleted { attempt_id, result } => {
                let current = self
                    .login_modal
                    .as_ref()
                    .is_some_and(|modal| modal.attempt_id == Some(attempt_id));
                if current {
                    match result {
                        Ok(()) => {
                            self.login_modal = None;
                            self.banner = None;
                            self.toast = success_toast!("Logged in to provider");
                        }
                        Err(message) => {
                            let cancelled = self.login_modal.as_ref().is_some_and(|modal| {
                                modal.phase == LoginPhase::Cancelling
                                    && message.contains("authentication cancelled")
                            });
                            if cancelled {
                                self.login_modal = None;
                                self.toast = info_toast!("Re-authentication cancelled".to_string());
                            } else if let Some(modal) = self.login_modal.as_mut() {
                                modal.phase = LoginPhase::Failed(message);
                            }
                        }
                    }
                }
            }
            AsyncResult::LoginSession {
                attempt_id,
                session,
            } => {
                if let Some(modal) = self
                    .login_modal
                    .as_mut()
                    .filter(|modal| modal.attempt_id == Some(attempt_id))
                {
                    modal.session = Some(session);
                }
            }
            AsyncResult::OpenLoginModalIfStillNeeded => {
                // Cold-start grace timer fired. Open the modal only
                // if the auth-revoked condition still holds — i.e. no
                // successful playback event has arrived since the
                // grace period started. Tracked via the
                // `auth_revoked_observed` flag set when the event
                // landed and cleared on any success signal.
                if self.auth_revoked_observed && self.login_modal.is_none() {
                    self.login_modal = Some(LoginModal {
                        phase: LoginPhase::AwaitingConfirm,
                        session: None,
                        attempt_id: None,
                        cancel: None,
                    });
                }
                self.pending_auth_modal_until = None;
            }
            AsyncResult::RemindersLoaded {
                reminders,
                notifications,
            } => {
                self.reminders = reminders;
                self.notifications = notifications;
                if self.screen == Screen::Notifications {
                    self.clamp_selection();
                }
            }
            AsyncResult::BookmarksLoaded { bookmarks } => {
                self.bookmarks = bookmarks;
                if self.screen == Screen::Bookmarks {
                    self.clamp_selection();
                }
            }
            AsyncResult::EqLoaded {
                settings,
                applied,
                limiting,
            } => {
                self.eq_pending = None;
                self.eq = settings;
                self.eq_applied = applied;
                self.eq_limiting = limiting;
            }
            AsyncResult::Notice { message, is_error } => {
                self.toast = if is_error {
                    error_toast!(message)
                } else {
                    info_toast!(message)
                };
            }
        }
        if should_sync_selected_art {
            self.sync_selected_artwork(async_tx);
        }
    }

    /// Apply a one-shot seed of push-driven state. Each field is
    /// written ONLY when no newer event-driven write has happened
    /// since `fetched_at` — events are authoritative, seed is just a
    /// bootstrap/recovery path.
    fn provider_policy_error(provider: &ProviderId, reason: &str) -> String {
        format!(
            "Local playback unavailable for provider `{provider}` — {reason}. Browse and remote control still work."
        )
    }

    fn next_visible_provider_policy(&self) -> Option<ProviderPolicyNotice> {
        self.active_provider_policies
            .iter()
            .map(|(provider, reason)| ProviderPolicyNotice {
                provider: provider.clone(),
                reason: reason.clone(),
            })
            .find(|notice| !self.dismissed_provider_policies.contains(notice))
    }

    fn show_provider_policy(&mut self, provider: ProviderId, reason: String) {
        if let Some(previous) = self
            .active_provider_policies
            .insert(provider.clone(), reason.clone())
        {
            if previous != reason {
                self.dismissed_provider_policies
                    .remove(&ProviderPolicyNotice {
                        provider: provider.clone(),
                        reason: previous,
                    });
            }
        }
        let notice = ProviderPolicyNotice {
            provider: provider.clone(),
            reason: reason.clone(),
        };
        if !self.dismissed_provider_policies.contains(&notice) {
            self.error = Some(Self::provider_policy_error(&provider, &reason));
        }
    }

    fn clear_provider_policy(&mut self, provider: ProviderId, reason: String) {
        if self.active_provider_policies.get(&provider) != Some(&reason) {
            return;
        }
        self.active_provider_policies.remove(&provider);
        self.dismissed_provider_policies
            .remove(&ProviderPolicyNotice {
                provider: provider.clone(),
                reason: reason.clone(),
            });
        if self.error.as_deref() == Some(Self::provider_policy_error(&provider, &reason).as_str()) {
            self.error = self
                .next_visible_provider_policy()
                .map(|notice| Self::provider_policy_error(&notice.provider, &notice.reason));
        }
    }

    fn reconcile_provider_policies(&mut self, policies: Vec<ProviderPolicyNotice>) {
        let previous = std::mem::take(&mut self.active_provider_policies);
        let incoming = policies
            .into_iter()
            .map(|notice| (notice.provider, notice.reason))
            .collect::<std::collections::BTreeMap<_, _>>();
        let displayed_previous = self.error.as_deref().is_some_and(|error| {
            previous.iter().any(|(provider, reason)| {
                error == Self::provider_policy_error(provider, reason).as_str()
            })
        });
        for (provider, reason) in &previous {
            if incoming.get(provider) != Some(reason) {
                self.dismissed_provider_policies
                    .remove(&ProviderPolicyNotice {
                        provider: provider.clone(),
                        reason: reason.clone(),
                    });
            }
        }
        self.active_provider_policies = incoming;
        if displayed_previous || self.error.is_none() {
            self.error = self
                .next_visible_provider_policy()
                .map(|notice| Self::provider_policy_error(&notice.provider, &notice.reason));
        }
    }

    fn dismiss_provider_policy_error(&mut self) {
        let Some(error) = self.error.as_deref() else {
            return;
        };
        if let Some((provider, reason)) =
            self.active_provider_policies
                .iter()
                .find(|(provider, reason)| {
                    error == Self::provider_policy_error(provider, reason).as_str()
                })
        {
            self.dismissed_provider_policies
                .insert(ProviderPolicyNotice {
                    provider: provider.clone(),
                    reason: reason.clone(),
                });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_seed(
        &mut self,
        generation: u64,
        playback: Option<Playback>,
        queue: Option<Queue>,
        devices: Option<Vec<Device>>,
        viz: Option<spotuify_protocol::VizDiagnostics>,
        provider_catalog: Option<Option<ProviderCatalog>>,
        preferences: Option<spotuify_core::ClientPreferences>,
        provider_policies: Option<Vec<ProviderPolicyNotice>>,
        recent: Option<Vec<MediaItem>>,
        fetched_at: Instant,
        async_tx: &mpsc::UnboundedSender<AsyncResult>,
    ) {
        if generation < self.latest_seed_requested_generation
            || generation <= self.latest_seed_generation
        {
            return;
        }
        self.latest_seed_requested_generation =
            self.latest_seed_requested_generation.max(generation);
        self.latest_seed_generation = generation;
        if let Some(pb) = playback {
            let stale = self.playback_updated_at.is_some_and(|t| t >= fetched_at);
            if !stale {
                let new_art_url = pb.item.as_ref().and_then(|i| i.image_url.clone());
                self.merge_playback(pb);
                self.playback_updated_at = Some(Instant::now());
                self.handle_art_url_change(new_art_url, async_tx);
                self.request_lyrics_if_visible();
            }
        }
        if let Some(q) = queue {
            let stale = self.queue_updated_at.is_some_and(|t| t >= fetched_at);
            if !stale && self.apply_queue_snapshot(q) {
                self.queue_updated_at = Some(Instant::now());
            }
        }
        if let Some(d) = devices {
            let stale = self.devices_updated_at.is_some_and(|t| t >= fetched_at);
            if !stale {
                self.devices = d;
                self.devices_updated_at = Some(Instant::now());
            }
        }
        if let Some(viz) = viz {
            self.apply_viz_diagnostics(viz);
        }
        if let Some(catalog) = provider_catalog {
            self.provider_catalog = catalog;
            self.reconcile_search_kind_filter();
        }
        if let Some(prefs) = preferences {
            self.apply_client_preferences(prefs);
        }
        if let Some(provider_policies) = provider_policies {
            let stale = self
                .provider_policy_updated_at
                .is_some_and(|updated_at| updated_at >= fetched_at);
            if !stale {
                self.reconcile_provider_policies(provider_policies);
            }
        }
        // Recently-played has no event-driven writer in the TUI yet
        // (refresh-only), so a None last_played is always a candidate
        // for the seed to fill. If the user has played anything ever,
        // `recent[0]` is what the player widget falls back to when no
        // track is currently playing.
        if let Some(items) = recent {
            self.recent_items = items.clone();
            if let Some(first) = items.first() {
                self.last_played = Some(first.clone());
            }
            if self.search_results.is_empty() && self.search_query.is_empty() {
                self.search_results = items;
            }
        }
    }

    /// Compare a new track's image URL against `self.current_art_url`.
    /// On change: clear the displayed cover immediately (no stale
    /// image in-frame) and spawn the dedicated cover-art fetch. The
    /// fetch result lands later as `AsyncResult::CoverFetched`, gated
    /// by URL match so out-of-order resolution self-discards.
    fn handle_art_url_change(
        &mut self,
        new_url: Option<String>,
        async_tx: &mpsc::UnboundedSender<AsyncResult>,
    ) {
        if new_url.as_deref() == self.current_art_url.as_deref() {
            return;
        }
        self.current_art_url = new_url.clone();
        self.cover = None;
        self.palette = UiPalette::default();
        if let Some(url) = new_url {
            spawn_cover_fetch(url, async_tx.clone());
        }
    }

    fn sync_selected_artwork(&mut self, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
        let new_url = self
            .selected_artwork_subject()
            .and_then(|subject| subject.image_url);
        if new_url.as_deref() == self.selected_art_url.as_deref() {
            return;
        }
        self.selected_art_url = new_url.clone();
        self.selected_art_cover = None;
        if let Some(url) = new_url {
            spawn_selected_art_fetch(url, async_tx.clone());
        }
    }

    fn apply_daemon_event(
        &mut self,
        event: DaemonEvent,
        async_tx: &mpsc::UnboundedSender<AsyncResult>,
    ) {
        match event {
            // Forward-compat: a newer daemon emitted an event this build
            // can't decode. Ignoring it is the whole point; the tag is logged
            // so `spotuify logs tail` shows what we dropped.
            DaemonEvent::Unknown {
                event,
                reason: UnknownReason::UnknownTag,
                ..
            } => {
                // A newer daemon told us about something this build predates.
                // Ignoring it is the whole point of the fallback.
                tracing::debug!(
                    target: "spotuify_tui::events",
                    event = %event,
                    "ignoring an event kind this build predates"
                );
            }
            DaemonEvent::Unknown {
                event,
                reason: UnknownReason::UndecodableKnownTag,
                ..
            } => {
                // A kind we DO handle arrived in a shape we couldn't read, so
                // whatever it was telling us — a lag reseed, an auth failure, a
                // playback change — is lost. Refresh: the same reaction we have
                // to any other "our view may be stale" signal, and the only safe
                // one when we can't see what we missed.
                if self.note_undecodable_event(&event) {
                    self.request_refresh();
                }
            }
            DaemonEvent::ShutdownRequested => {
                self.error = Some("Daemon is shutting down".to_string());
            }
            DaemonEvent::PlaybackChanged { action, playback } => {
                // Phase 3 — daemon embeds the fresh `Playback` snapshot
                // so we apply locally without a `PlaybackGet` round-trip.
                // Event is the sole authoritative writer for `self.playback`;
                // refresh no longer touches it. Cover-art fetch is spawned
                // here so it's keyed on the actual track change, not on a
                // periodic poll's stale snapshot.
                if let Some(pb) = playback {
                    // Arm the stale-poll guard on an optimistic track
                    // change: until Spotify actually transitions, web
                    // polls still report the OLD track and would snap
                    // the display back. (The guard's setter was lost in
                    // the daemon-optimistic refactor — `merge_playback`
                    // checked a deadline nothing ever armed.)
                    let incoming_uri = pb.item.as_ref().map(|i| i.uri.as_str());
                    let current_uri = self.playback.item.as_ref().map(|i| i.uri.as_str());
                    if action.starts_with("optimistic-")
                        && incoming_uri.is_some()
                        && incoming_uri != current_uri
                    {
                        self.awaiting_track_change_until =
                            Some(Instant::now() + Duration::from_secs(3));
                    }
                    let new_art_url = pb.item.as_ref().and_then(|i| i.image_url.clone());
                    self.merge_playback(pb);
                    self.playback_updated_at = Some(Instant::now());
                    self.handle_art_url_change(new_art_url, async_tx);
                    self.request_lyrics_if_visible();
                }
                // Toast only on real user-facing actions (Pause,
                // Play, Next, Previous, Seek, Toggle, transfer…).
                // Skip the daemon-internal events that fire on the
                // 3s background cadence — `synced`, `snapshot`, and
                // `optimistic-*` would otherwise spam the toast row
                // every cycle and the user can't tell anything ever
                // actually changed.
                if !is_background_event_action(&action) {
                    self.toast = success_toast!(format!("Playback updated: {action}"));
                }
                // A successful playback event means the daemon's
                // auth latch has self-healed. Clear the cold-start
                // grace flag so the deferred modal opener skips.
                self.auth_revoked_observed = false;
            }
            DaemonEvent::QueueChanged {
                action,
                uris,
                queue,
            } => {
                if let Some(q) = queue {
                    if self.apply_queue_snapshot(q) {
                        self.queue_updated_at = Some(Instant::now());
                    }
                }
                if !is_background_event_action(&action) {
                    self.toast = success_toast!(format!("Queue updated: {} item(s)", uris.len()));
                }
            }
            DaemonEvent::DevicesChanged { devices, .. } => {
                if let Some(d) = devices {
                    self.devices = d;
                    self.devices_updated_at = Some(Instant::now());
                }
            }
            DaemonEvent::EventStreamLagged { skipped } => {
                // Daemon told us the broadcast buffer overflowed and we
                // missed `skipped` events. Push-driven state may be
                // stale; re-seed to recover. The seed apply path's
                // tie-breaker guarantees we don't clobber any newer
                // events that arrive between the lag and the seed result.
                tracing::warn!(skipped, "event stream lagged; reseeding push state");
                spawn_seed(async_tx.clone());
            }
            DaemonEvent::PlaylistsChanged {
                action, playlist, ..
            } => {
                if action == "tracks-inaccessible" {
                    if let Some(id) = playlist {
                        self.inaccessible_playlist_ids.insert(id);
                    }
                } else if action == "tracks-refreshed" {
                    if let Some(id) = playlist.as_deref() {
                        if self.selected_playlist_id.as_deref() == Some(id) {
                            if let Some(playlist) =
                                self.playlists.iter().find(|playlist| playlist.id == id)
                            {
                                spawn_playlist_tracks_request(
                                    async_tx.clone(),
                                    playlist.id.clone(),
                                    playlist.name.clone(),
                                    playlist.tracks_total,
                                );
                            }
                        }
                    }
                }
                self.request_refresh();
            }
            DaemonEvent::LibraryChanged { action, uris, .. } => {
                if let Some(view) = self.artist_view.as_mut() {
                    if uris.contains(&view.artist_uri) {
                        match action.as_str() {
                            "artist-follow" => view.is_followed = Some(true),
                            "artist-unfollow" => view.is_followed = Some(false),
                            _ => {}
                        }
                    }
                }
                self.request_refresh();
            }
            DaemonEvent::SearchUpdated { .. }
            | DaemonEvent::SyncFinished { .. }
            | DaemonEvent::MutationFinished { .. } => self.request_refresh(),
            DaemonEvent::SearchPage {
                query,
                kind,
                offset,
                version,
                items,
                provider,
            } => {
                if query != self.search_query
                    || version != self.search_version
                    || !self.search_event_matches_provider(&provider)
                {
                    tracing::debug!(
                        query,
                        version,
                        current_query = %self.search_query,
                        current_version = self.search_version,
                        "dropping stale search-page event"
                    );
                    return;
                }
                let arrived = items.len();
                // Remember which item the cursor is on so a rebuild
                // can put it back even if the visible list reorders
                // (rare in steady-state, but possible if an earlier-
                // offset page lands after a later one).
                let selected_uri = self.selected_visible_item().map(|i| i.uri);

                let pane = self.search_panes.entry(kind).or_default();
                pane.loading = false;
                pane.error = None;
                // Empty page is the canonical exhaustion signal — Spotify's
                // `total` field is unreliable. We also flip exhausted when
                // we've paginated past the limit+offset≤1000 wall (the
                // daemon converts that 400 into an empty page).
                if arrived == 0 {
                    pane.exhausted = true;
                } else {
                    // Advance the offset cursor so the next scroll-trigger
                    // requests the page after this one. Use max() because
                    // the initial fanout fires offsets [0,10,20] in parallel
                    // and events can arrive out of order.
                    pane.next_offset = pane.next_offset.max(offset + arrived as u32);
                }
                // Key the page by its Spotify offset, NOT by arrival
                // order. Rebuilding from offset-sorted pages gives a
                // stable list that only ever grows downwards — no
                // reshuffling when offset=20 arrives before offset=10.
                pane.pages.insert(offset, items);

                self.rebuild_search_results();

                // Anchor the cursor on the highest-priority non-empty
                // kind until the user steers. Once steered, preserve
                // the URI under the cursor across rebuilds so the
                // user's selection follows the same item even if its
                // index shifted.
                let visible = self.visible_items();
                if !self.search_user_steered {
                    if let Some(idx) = preferred_search_index(&visible) {
                        self.selected = idx;
                    }
                } else if let Some(uri) = selected_uri {
                    if let Some(idx) = visible.iter().position(|i| i.uri == uri) {
                        self.selected = idx;
                    }
                }
            }
            DaemonEvent::SearchComplete {
                query,
                version,
                provider,
            } => {
                if query != self.search_query
                    || version != self.search_version
                    || !self.search_event_matches_provider(&provider)
                {
                    return;
                }
                self.is_searching = false;
                let local = matches!(
                    &self.search_source,
                    spotuify_protocol::SearchSourceData::Local
                );
                for pane in self.search_panes.values_mut() {
                    pane.loading = false;
                    if local {
                        pane.exhausted = true;
                    }
                }
                let pane_error = self.search_panes.values().any(|pane| pane.error.is_some());
                if !pane_error {
                    self.toast = info_toast!(format!("{} results", self.search_results.len()));
                }
            }
            DaemonEvent::SearchFailed {
                query,
                version,
                kind,
                offset: _,
                message,
                provider,
            } => {
                if query != self.search_query
                    || version != self.search_version
                    || !self.search_event_matches_provider(&provider)
                {
                    return;
                }
                if let Some(kind) = kind {
                    let pane = self.search_panes.entry(kind).or_default();
                    pane.loading = false;
                    pane.error = Some(message.clone());
                } else {
                    self.is_searching = false;
                    for pane in self.search_panes.values_mut() {
                        pane.loading = false;
                        pane.error = Some(message.clone());
                    }
                }
                self.toast = error_toast!(format!("Search failed: {message}"));
            }
            DaemonEvent::SyncStarted { .. } => {
                // Background polling is invisible to the user — the
                // 3s active cadence would spam a "Syncing recent..."
                // toast every cycle and never clear. Subscribers
                // already see the *real* news as `PlaybackChanged` /
                // `QueueChanged` events when state actually changes.
                // The `is_syncing` flag still flips so any explicit
                // user-initiated `spotuify sync` UI can render its
                // own progress indicator.
                self.is_syncing = true;
            }
            DaemonEvent::RateLimited {
                retry_after_secs,
                scope,
                ..
            } => {
                self.banner = Some(BannerState::RateLimited {
                    retry_after_secs,
                    scope: scope.clone(),
                });
                self.toast = info_toast!(format!(
                    "Rate limited on {scope}; retrying in {retry_after_secs}s"
                ));
            }
            DaemonEvent::AuthError { kind, .. } => {
                self.banner = Some(BannerState::Auth { kind });
                // For unauthenticated/revoked auth, auto-open
                // the interactive re-login modal so the user can fix
                // it with one keypress. Softer cases (`ScopeReauthRequired`)
                // stay banner-only — that one means the existing token
                // works but is missing newer scopes, and the user can
                // still navigate read-only until they re-auth.
                if matches!(
                    kind,
                    spotuify_protocol::AuthErrorKind::InvalidGrant
                        | spotuify_protocol::AuthErrorKind::NotLoggedIn
                ) && self.login_modal.is_none()
                {
                    self.auth_revoked_observed = true;
                    let in_cold_start = self.started_at.elapsed() < Duration::from_secs(5);
                    // Only defer when we actually have a tokio runtime
                    // to schedule the wake-up on. Unit tests construct
                    // an `App` without a runtime; falling back to the
                    // immediate-open path keeps them green and is the
                    // correct behaviour outside cold start anyway.
                    let can_defer = tokio::runtime::Handle::try_current().is_ok();
                    if in_cold_start && can_defer && self.pending_auth_modal_until.is_none() {
                        // Cold-start grace window: defer the modal by
                        // ~3.5s. If the daemon self-heals
                        // (auth_revoked latch clears + a success
                        // event arrives) during the grace window, the
                        // deferred handler suppresses the modal.
                        const GRACE: Duration = Duration::from_millis(3500);
                        let when = Instant::now() + GRACE;
                        self.pending_auth_modal_until = Some(when);
                        let tx = async_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(GRACE).await;
                            let _ = tx.send(AsyncResult::OpenLoginModalIfStillNeeded);
                        });
                    } else {
                        self.login_modal = Some(LoginModal {
                            phase: LoginPhase::AwaitingConfirm,
                            session: None,
                            attempt_id: None,
                            cancel: None,
                        });
                    }
                }
                self.toast = error_toast!("Authentication needs attention; run `spotuify login`");
            }
            DaemonEvent::AuthMigrationRecommended { can_login_dev_app } => {
                // Banner-only, dismissible (mirrors the softer
                // ScopeReauthRequired handling — the user is logged in and
                // can keep working; this just nudges them off the
                // rate-limited first-party path). Never a modal.
                self.banner = Some(BannerState::AuthMigration { can_login_dev_app });
            }
            DaemonEvent::MutationAccepted { receipt_id, action } => {
                if !self
                    .pending_receipts
                    .iter()
                    .any(|receipt| receipt.receipt_id == receipt_id)
                {
                    self.pending_receipts.push(PendingReceiptState {
                        receipt_id,
                        action: action.clone(),
                    });
                }
                self.toast = info_toast!(format!("{action} pending ({receipt_id})"));
            }
            DaemonEvent::MutationFinalized {
                receipt_id,
                status,
                message,
            } => {
                self.pending_receipts
                    .retain(|receipt| receipt.receipt_id != receipt_id);
                self.toast = Some(format_mutation_toast(status, &message));
                self.request_refresh();
            }
            DaemonEvent::SchemaCompat {
                endpoint,
                missing_keys,
            } => {
                // The compat layer already normalised the payload —
                // there is nothing for the user to do, so don't show
                // them a banner with a raw URL + query string. Log it
                // for diagnostics only; the Diagnostics overlay surfaces
                // the same info via the recent-events log if needed.
                tracing::warn!(
                    endpoint,
                    ?missing_keys,
                    "Provider payload missing fields; compatibility applied"
                );
            }
            // Phase 9 — player backend lifecycle. Wire-level surfacing only;
            // richer banners (premium upsell, reconnect prompt) land with
            // the player banner work in a follow-up sub-phase.
            DaemonEvent::PlayerReady { name, .. } => {
                self.toast = success_toast!(format!("Player ready: {name}"));
            }
            DaemonEvent::PlayerDegraded { reason } => {
                self.toast = error_toast!(format!("Player degraded: {reason}"));
            }
            DaemonEvent::ProviderPolicy { provider, reason } => {
                self.provider_policy_updated_at = Some(Instant::now());
                self.show_provider_policy(provider, reason);
            }
            DaemonEvent::ProviderPolicyCleared { provider, reason } => {
                self.provider_policy_updated_at = Some(Instant::now());
                self.clear_provider_policy(provider, reason);
            }
            DaemonEvent::PremiumRequired => {
                self.toast = error_toast!(
                    "Provider account tier does not permit local playback".to_string()
                );
            }
            DaemonEvent::SessionDisconnected { reason: _ } => {
                tracing::debug!("player session disconnected");
                self.toast = info_toast!("Session disconnected. Reconnecting…".to_string());
            }
            DaemonEvent::PlayerFailed { reason, restarts } => {
                self.error = Some(format!(
                    "Player backend failed after {restarts} restart(s): {reason}. Run `spotuify reconnect`."
                ));
            }
            // Phase 10 — listen qualified. Surface a transient toast;
            // analytics tooling reads from the listen_facts table.
            DaemonEvent::ListenQualified { track_uri, .. } => {
                self.toast = info_toast!(format!("Listen qualified: {track_uri}"));
            }
            DaemonEvent::AnalyticsImportProgress { phase, .. } => {
                if matches!(phase.as_str(), "completed" | "failed") {
                    self.request_refresh();
                }
            }
            // Phase 12 — ops log lifecycle. Foundation pass: refresh the
            // Diagnostics overlay if it's open; feature pass (F16/P12.6)
            // adds the dedicated operations panel.
            DaemonEvent::OperationRecorded { kind, .. } => {
                self.toast = info_toast!(format!("Op recorded: {}", kind.label()));
                self.request_refresh();
            }
            DaemonEvent::OperationUndone { success, .. } => {
                self.toast = Some(if success {
                    Toast::success("Operation undone")
                } else {
                    Toast::error("Operation undo failed")
                });
                self.request_refresh();
            }
            // Phase 13 — daemon told us the config was reloaded; pull
            // a fresh diagnostics report so the TUI shows the new state.
            DaemonEvent::ConfigReloaded => {
                self.toast = success_toast!("Config reloaded");
                self.request_refresh();
            }
            // A preference changed on disk. The event carries the whole new
            // set, so there is nothing to refetch and nothing to announce —
            // the user sees the change itself.
            DaemonEvent::ClientPreferencesChanged { preferences } => {
                self.apply_client_preferences(preferences);
            }
            // Phase 17 — real-time spectrum frame. Update the cached bands +
            // peak so the next render pulls them. We never request a screen
            // refresh here: SpectrumFrame fires at 30 Hz; relying on the
            // existing tick to repaint keeps CPU bounded.
            DaemonEvent::SpectrumFrame {
                bands,
                peak,
                waveform,
                ..
            } => {
                // bands is always length 12 per protocol contract; defensively
                // copy at most 12 to handle a future-compatible variant.
                let mut next = [0.0_f32; 12];
                for (i, b) in bands.iter().take(12).enumerate() {
                    next[i] = *b;
                }
                self.spectrum_bands = next;
                self.spectrum_waveform = waveform;
                self.spectrum_peak = peak;
                for state in &self.viz_states {
                    state.borrow_mut().on_spectrum_frame();
                }
                self.viz_last_frame_at = Some(Instant::now());
            }
            DaemonEvent::VizSourceChanged {
                active,
                configured,
                hint,
                backend_kind,
            } => {
                self.viz_active_source = active;
                self.viz_configured_source = configured;
                self.viz_hint = hint;
                self.viz_backend_kind = backend_kind;
            }
            DaemonEvent::ReminderDue { notification } => {
                self.toast = info_toast!(format!("⏰ Reminder: {}", notification.name));
                self.notifications.insert(0, notification);
                // Pull the authoritative inbox + schedules (a recurring reminder
                // just advanced its next-due).
                spawn_load_reminders(async_tx);
            }
            DaemonEvent::RemindersChanged { .. } => {
                spawn_load_reminders(async_tx);
            }
            DaemonEvent::BookmarksChanged { .. } => {
                spawn_load_bookmarks(async_tx);
            }
            // The daemon owns the curve and the event carries it, so there
            // is nothing to re-fetch.
            DaemonEvent::EqChanged { settings, applied } => {
                self.eq_pending = None;
                self.eq = settings;
                self.eq_applied = applied;
            }
            DaemonEvent::UpdateAvailable {
                latest_version,
                release_url,
                upgrade,
            } => {
                // Prefer the upgrade command (terminal-friendly); fall back to a
                // download URL for DMG/manual installs.
                let action = upgrade
                    .command
                    .clone()
                    .map(|cmd| format!("run: {cmd}"))
                    .or_else(|| {
                        upgrade
                            .url
                            .clone()
                            .or(release_url)
                            .map(|url| format!("download: {url}"))
                    })
                    .unwrap_or_else(|| "see the releases page".to_string());
                self.banner = Some(BannerState::UpgradeAvailable {
                    latest_version,
                    action,
                });
            }
        }
    }

    /// Preserve the last actionable queue across Spotify's brief
    /// no-session window after transport. A populated/live snapshot still
    /// replaces it immediately; a cold client with no queue still accepts a
    /// genuinely empty inactive snapshot.
    fn apply_queue_snapshot(&mut self, queue: Queue) -> bool {
        let recently_active = self
            .queue_updated_at
            .is_some_and(|updated| updated.elapsed() < TRANSIENT_QUEUE_INACTIVE_GRACE);
        let transient_empty = recently_active
            && !queue.session_active
            && queue.currently_playing.is_none()
            && queue.items.is_empty()
            && !self.queue.items.is_empty();
        if transient_empty {
            tracing::debug!(
                target: "spotuify_tui::merge",
                "tui_queue_transient_empty_dropped"
            );
            return false;
        }
        self.queue = queue;
        true
    }
}

fn auth_error_kind_from_error(error: &str) -> Option<spotuify_protocol::AuthErrorKind> {
    let lower = error.to_lowercase();
    if lower.contains("not logged in")
        || lower.contains("run `spotuify login`")
        || lower.contains("login required")
    {
        return Some(spotuify_protocol::AuthErrorKind::NotLoggedIn);
    }
    if lower.contains("auth revoked")
        || lower.contains("re-login required")
        || lower.contains("invalid_grant")
    {
        return Some(spotuify_protocol::AuthErrorKind::InvalidGrant);
    }
    None
}

impl App {
    fn request_lyrics_if_visible(&mut self) {
        let lyrics_visible = self.fullscreen_panel == Some(FullscreenPanel::Lyrics)
            || self.right_rail == RightRailMode::Lyrics;
        if !lyrics_visible {
            return;
        }
        let active_uri = self.playback.item.as_ref().map(|item| item.uri.as_str());
        if active_uri.is_some()
            && active_uri != self.lyrics_track_uri.as_deref()
            && active_uri != self.lyrics_failed_track_uri.as_deref()
        {
            self.lyrics_error = None;
            self.request_refresh();
        }
    }
}

pub async fn run_tui() -> Result<TuiExit> {
    let mut app = App::new().await?;
    let mut terminal = setup_terminal().context("failed to set up terminal")?;
    let loop_result = run_loop(&mut terminal, &mut app).await;
    let restore_result = restore_terminal(&mut terminal).context("failed to restore terminal");
    restore_result?;
    loop_result?;
    Ok(if app.restart_daemon_on_exit {
        // The Shift+R toast can never render (the TUI exits at once); surface
        // the restart notice on stdout after the terminal is restored.
        println!("Restarting daemon to apply update…");
        TuiExit::RestartDaemon
    } else {
        TuiExit::Quit
    })
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let mut events = EventStream::new();
    let (focus_tx, focus_rx) = watch::channel(true);
    // Phase 8 — TUI is event-driven. The daemon's PlaybackChanged event
    // now carries the full Playback snapshot (Phase 3), and the daemon's
    // PlaybackClock extrapolates progress locally on each PlaybackGet, so
    // we no longer need a periodic poll to keep the UI fresh.
    //
    // We still need a safety net for a daemon that has died silently with
    // no events: a 30s heartbeat probe fires one PlaybackGet to catch the
    // edge case. The local 250ms progress tick is pure extrapolation, no
    // IPC, so it stays.
    let mut heartbeat = time::interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut progress = time::interval(Duration::from_millis(250));
    let mut sigint = std::pin::pin!(tokio::signal::ctrl_c());
    let (async_tx, mut async_rx) = mpsc::unbounded_channel();
    spawn_daemon_event_listener(async_tx.clone(), focus_rx);
    let mut refresh_in_flight = false;
    // Escape hatch: if the daemon hasn't confirmed playback state
    // within 3s, fall back to the "Ready when you are" empty CTA so
    // the spinner can't lock the UI forever on a degraded daemon.
    let mut connecting_timeout = std::pin::pin!(tokio::time::sleep(Duration::from_secs(3)));
    let mut connecting_timeout_fired = false;

    loop {
        if app.refresh_requested && !refresh_in_flight {
            app.refresh_requested = false;
            spawn_refresh(app, async_tx.clone(), &mut refresh_in_flight);
        }

        terminal.draw(|frame| ui::render(frame, app))?;

        tokio::select! {
            result = &mut sigint => {
                if let Err(err) = result {
                    tracing::warn!(error = %err, "failed to listen for Ctrl+C");
                }
                break;
            }
            _ = progress.tick() => app.tick_progress(),
            _ = heartbeat.tick() => {
                // Detect an in-place upgrade (brew/cargo) so we can offer
                // to restart the now-stale daemon without the user having
                // to quit and relaunch.
                if !app.update_available
                    && binary_changed(app.binary_fingerprint, current_binary_fingerprint())
                {
                    app.update_available = true;
                }
                app.request_refresh();
            }
            _ = &mut connecting_timeout, if !connecting_timeout_fired => {
                connecting_timeout_fired = true;
                if !app.playback_known {
                    app.playback_known = true;
                }
            }
            result = async_rx.recv() => {
                if let Some(result) = result {
                    if matches!(result, AsyncResult::Refresh(_)) {
                        refresh_in_flight = false;
                    }
                    app.apply_async_result_with(result, &async_tx);
                }
            }
            event = events.next() => {
                let Some(event) = event else { break; };
                match event.context("failed to read terminal event")? {
                    Event::Key(key)
                        if key.kind == KeyEventKind::Press
                            && handle_key(app, key, &async_tx)? =>
                    {
                        break;
                    }
                    Event::Mouse(mouse)
                        if handle_mouse(app, terminal.size()?.into(), mouse, &async_tx)? =>
                    {
                        break;
                    }
                    Event::Key(_) | Event::Mouse(_) => {}
                    // Phase 17 — throttle the viz FFT broadcast rate down to
                    // 1 Hz when the terminal loses focus so background
                    // terminals don't burn CPU.
                    Event::FocusGained => {
                        focus_tx.send_replace(true);
                    }
                    Event::FocusLost => {
                        focus_tx.send_replace(false);
                    }
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn spawn_daemon_event_listener(
    async_tx: mpsc::UnboundedSender<AsyncResult>,
    mut focus: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        while !async_tx.is_closed() {
            let mut client =
                match IpcClient::connect_with_source(spotuify_protocol::OperationSource::Tui).await
                {
                    Ok(client) => client,
                    Err(err) => {
                        tracing::debug!(error = %err, "daemon event stream connect failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };

            // Daemon (re)connected — push-state may have advanced
            // since our last subscription, so re-seed before letting
            // events drive the UI. Seed result lands as
            // AsyncResult::Seed and applies under the tie-breaker.
            spawn_seed(async_tx.clone());
            spawn_load_eq(&async_tx);

            let result: Result<()> = async {
                client.subscribe_events().await?;
                loop {
                    let focused = *focus.borrow_and_update();
                    client.request(Request::SetVizFocus { focused }).await?;
                    loop {
                        tokio::select! {
                            changed = focus.changed() => {
                                if changed.is_err() { return Ok(()); }
                                break;
                            }
                            event = client.next_event() => {
                                if async_tx.send(AsyncResult::DaemonEvent(event?)).is_err() {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
            .await;
            match result {
                Ok(()) => return,
                Err(err) => {
                    tracing::debug!(error = %err, "daemon event stream stopped");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
}

fn spawn_refresh(
    app: &mut App,
    async_tx: mpsc::UnboundedSender<AsyncResult>,
    refresh_in_flight: &mut bool,
) {
    *refresh_in_flight = true;
    app.is_syncing = true;
    // Pass the current track URI so the lyrics lane (the only piece
    // of refresh that still cares about playback identity) knows what
    // to fetch. `self.playback` is event-authoritative; reading it
    // here is safe.
    let track_uri = app.playback.item.as_ref().map(|item| item.uri.clone());
    let plan = refresh_plan(app);
    if plan.lyrics {
        app.lyrics_loading = true;
        app.lyrics_error = None;
    }
    tokio::spawn(async move {
        let snapshot = match time::timeout(
            TUI_REFRESH_TIMEOUT,
            fetch_refresh(
                track_uri.clone(),
                plan.library,
                plan.diagnostics,
                plan.lyrics,
            ),
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(_) => RefreshSnapshot {
                playlists: None,
                library: None,
                recent: None,
                doctor: None,
                cache_status: None,
                logs: None,
                operations: None,
                lyrics: None,
                lyrics_error: plan.lyrics.then(|| {
                    format!(
                        "lyrics refresh timed out after {}s",
                        TUI_REFRESH_TIMEOUT.as_secs()
                    )
                }),
                lyrics_error_track_uri: track_uri,
                library_refresh_attempted: plan.library,
                errors: vec![format!(
                    "refresh timed out after {}s",
                    TUI_REFRESH_TIMEOUT.as_secs()
                )],
                elapsed_ms: TUI_REFRESH_TIMEOUT.as_millis(),
            },
        };
        let _ = async_tx.send(AsyncResult::Refresh(Box::new(snapshot)));
    });
}

fn refresh_plan(app: &App) -> RefreshPlan {
    // Pre-fetch lyrics whenever the playing track has changed since
    // the last cached lyrics so opening the lyrics rail / overlay is
    // instant + already synced to the active line. Subsequent
    // refreshes for the same track hit the daemon's lyrics cache.
    let playback_uri = app.playback.item.as_ref().map(|i| i.uri.as_str());
    let cached_uri = app.lyrics_track_uri.as_deref();
    let failed_uri = app.lyrics_failed_track_uri.as_deref();
    let lyrics_visible = app.fullscreen_panel == Some(FullscreenPanel::Lyrics)
        || app.right_rail == RightRailMode::Lyrics;
    let need_lyrics_fetch = lyrics_visible
        && !app.lyrics_loading
        && playback_uri.is_some()
        && playback_uri != cached_uri
        && playback_uri != failed_uri;
    let library_visible = matches!(
        app.screen,
        Screen::Library | Screen::Playlists | Screen::Podcasts
    );
    RefreshPlan {
        library: library_visible
            && app
                .last_library_sync
                .is_none_or(|last_sync| last_sync.elapsed() >= TUI_LIBRARY_REFRESH_INTERVAL),
        diagnostics: app.fullscreen_panel == Some(FullscreenPanel::Diagnostics),
        lyrics: need_lyrics_fetch,
    }
}

async fn fetch_refresh(
    track_uri: Option<String>,
    refresh_library: bool,
    include_diagnostics: bool,
    include_lyrics: bool,
) -> RefreshSnapshot {
    let started = Instant::now();
    let errors: Vec<String> = Vec::new();

    let mut reads: Vec<RefreshRead> = Vec::new();
    if refresh_library {
        reads.extend([
            RefreshRead::Playlists,
            RefreshRead::Library,
            RefreshRead::Recent,
        ]);
    }
    if include_diagnostics {
        reads.extend([
            RefreshRead::Doctor,
            RefreshRead::CacheStatus,
            RefreshRead::Logs,
            RefreshRead::Operations,
        ]);
    }

    let results = futures::stream::iter(reads)
        .map(|read| async move {
            (
                read,
                request_data_without_daemon_start(read.request()).await,
            )
        })
        .buffer_unordered(TUI_REFRESH_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

    let mut playlists = None;
    let mut library = None;
    let mut recent = None;
    let mut doctor = None;
    let mut cache_status = None;
    let mut logs = None;
    let mut operations = None;

    for (read, result) in results {
        match read {
            RefreshRead::Playlists => match result {
                Ok(ResponseData::Playlists { playlists: value }) => playlists = Some(value),
                Ok(_) => tracing::warn!("unexpected playlists response"),
                Err(err) => tracing::warn!(error = %err, "failed to fetch playlists"),
            },
            RefreshRead::Library => match result {
                Ok(ResponseData::MediaItems { items }) => library = Some(items),
                Ok(_) => tracing::warn!("unexpected library response"),
                Err(err) => tracing::warn!(error = %err, "failed to fetch cached library"),
            },
            RefreshRead::Recent => match result {
                Ok(ResponseData::MediaItems { items }) => recent = Some(items),
                Ok(_) => tracing::warn!("unexpected recently played response"),
                Err(err) => tracing::warn!(error = %err, "failed to fetch recently played"),
            },
            RefreshRead::Doctor => match result {
                Ok(ResponseData::DoctorReport { report }) => doctor = Some(report),
                Ok(_) => tracing::warn!("unexpected doctor response"),
                Err(err) => tracing::warn!(error = %err, "failed to fetch doctor report"),
            },
            RefreshRead::CacheStatus => match result {
                Ok(ResponseData::CacheStatus { status }) => cache_status = Some(status),
                Ok(_) => tracing::warn!("unexpected cache status response"),
                Err(err) => tracing::warn!(error = %err, "failed to fetch cache status"),
            },
            RefreshRead::Logs => match result {
                Ok(ResponseData::Logs { lines }) => logs = Some(lines),
                Ok(_) => tracing::warn!("unexpected logs response"),
                Err(err) => tracing::warn!(error = %err, "failed to fetch logs"),
            },
            RefreshRead::Operations => match result {
                Ok(ResponseData::Operations { ops }) => operations = Some(ops),
                Ok(_) => tracing::warn!("unexpected ops_log response"),
                Err(err) => tracing::warn!(error = %err, "failed to fetch operations"),
            },
        }
    }

    let (lyrics, lyrics_error, lyrics_error_track_uri) =
        fetch_refresh_lyrics(include_lyrics, track_uri, false).await;

    tracing::debug!(
        elapsed_ms = started.elapsed().as_millis(),
        "Provider refresh finished"
    );
    RefreshSnapshot {
        playlists,
        library,
        recent,
        doctor,
        cache_status,
        logs,
        operations,
        lyrics,
        lyrics_error,
        lyrics_error_track_uri,
        library_refresh_attempted: refresh_library,
        errors,
        elapsed_ms: started.elapsed().as_millis(),
    }
}

async fn fetch_refresh_lyrics(
    include_lyrics: bool,
    track_uri: Option<String>,
    force_refresh: bool,
) -> (Option<LyricsSnapshot>, Option<String>, Option<String>) {
    if !include_lyrics {
        return (None, None, None);
    }

    let Some(track_uri) = track_uri else {
        return (None, Some("No active track for lyrics".to_string()), None);
    };

    match request_data_without_daemon_start(Request::LyricsGet {
        track_uri: Some(track_uri.clone()),
        force_refresh,
    })
    .await
    {
        Ok(ResponseData::Lyrics { lyrics, offset_ms }) => (
            Some(LyricsSnapshot {
                track_uri,
                lyrics,
                offset_ms,
            }),
            None,
            None,
        ),
        Ok(_) => (
            None,
            Some("unexpected lyrics response".to_string()),
            Some(track_uri),
        ),
        Err(err) => (None, Some(short_error(err)), Some(track_uri)),
    }
}

fn request_force_lyrics(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let track_uri = app.playback.item.as_ref().map(|item| item.uri.clone());
    if track_uri.is_none() {
        app.lyrics_error = Some("No active track for lyrics".to_string());
        return;
    }
    app.lyrics_loading = true;
    app.lyrics_error = None;
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let (lyrics, lyrics_error, lyrics_error_track_uri) =
            fetch_refresh_lyrics(true, track_uri, true).await;
        let _ = async_tx.send(AsyncResult::Refresh(Box::new(RefreshSnapshot {
            playlists: None,
            library: None,
            recent: None,
            doctor: None,
            cache_status: None,
            logs: None,
            operations: None,
            lyrics,
            lyrics_error,
            lyrics_error_track_uri,
            library_refresh_attempted: false,
            errors: Vec::new(),
            elapsed_ms: started.elapsed().as_millis(),
        })));
    });
}

fn request_force_media(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    request_force_cover(app, async_tx);
    request_force_lyrics(app, async_tx);
}

fn request_force_cover(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let Some(url) = app
        .playback
        .item
        .as_ref()
        .and_then(|item| item.image_url.clone())
    else {
        return;
    };
    app.current_art_url = Some(url.clone());
    app.cover = None;
    app.palette = UiPalette::default();
    spawn_cover_fetch(url, async_tx.clone());
}

/// Fire a single cover-art fetch for `url`, decode the response, and
/// post the result as `AsyncResult::CoverFetched`. The URL itself is
/// the version: when the result arrives, `apply_async_result_with`
/// accepts the image iff `app.current_art_url == Some(url)`. Stale
/// fetches (track advanced past the URL while we were in flight) drop
/// silently on arrival.
///
/// Failures are logged and swallowed — cover just stays cleared.
fn terminal_color_enabled() -> bool {
    crate::widgets::terminal::color_enabled()
}

fn spawn_cover_fetch(url: String, async_tx: mpsc::UnboundedSender<AsyncResult>) {
    // Unit tests exercise the event-arm bookkeeping without a tokio
    // runtime; production always runs under tokio::main. Skip the
    // background fetch when there's no runtime to spawn into.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        match request_data_without_daemon_start(Request::CoverArt { url: url.clone() })
            .await
            .and_then(|data| match data {
                ResponseData::CoverArt { path, .. } => {
                    image::open(&path).with_context(|| format!("failed to decode cover art {path}"))
                }
                _ => anyhow::bail!("unexpected cover-art response"),
            }) {
            Ok(image) => {
                let _ = async_tx.send(AsyncResult::CoverFetched { url, image });
            }
            Err(err) => {
                tracing::warn!(error = %err, url = %url, "cover-art fetch failed");
            }
        }
    });
}

fn spawn_selected_art_fetch(url: String, async_tx: mpsc::UnboundedSender<AsyncResult>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        match request_data_without_daemon_start(Request::CoverArt { url: url.clone() })
            .await
            .and_then(|data| match data {
                ResponseData::CoverArt { path, .. } => {
                    image::open(&path).with_context(|| format!("failed to decode cover art {path}"))
                }
                _ => anyhow::bail!("unexpected selected artwork response"),
            }) {
            Ok(image) => {
                let _ = async_tx.send(AsyncResult::SelectedArtFetched { url, image });
            }
            Err(err) => {
                tracing::warn!(error = %err, url = %url, "selected artwork fetch failed");
            }
        }
    });
}

/// One-shot seed of push-driven state (playback / queue / devices).
/// Issued on TUI startup, after a daemon event-stream reconnect, and
/// when the broadcast subscription returns `RecvError::Lagged`.
///
/// Uses the cached-only `ClientSeed` request: startup seeding must not
/// trigger Spotify reads. The daemon's warm/sync loops own live refreshes
/// so opening the TUI doesn't spend provider budget before playback.
fn spawn_seed(async_tx: mpsc::UnboundedSender<AsyncResult>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let generation = NEXT_SEED_GENERATION.fetch_add(1, Ordering::Relaxed);
    if async_tx
        .send(AsyncResult::SeedStarted { generation })
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        let fetched_at = Instant::now();
        let seed = match request_data_without_daemon_start(Request::ClientSeed).await {
            Ok(ResponseData::ClientSeed {
                playback,
                queue,
                devices,
                recent,
                viz,
                provider_catalog,
                preferences,
                provider_policies,
            }) => (
                Some(playback),
                Some(queue),
                Some(devices),
                Some(recent),
                Some(viz),
                Some(provider_catalog),
                preferences,
                Some(provider_policies),
            ),
            Ok(other) => {
                tracing::debug!(?other, "seed: unexpected ClientSeed response");
                (None, None, None, None, None, None, None, None)
            }
            Err(err) => {
                if let Some(kind) = auth_error_kind_from_error(&err.to_string()) {
                    let _ = async_tx.send(AsyncResult::DaemonEvent(DaemonEvent::AuthError {
                        kind,
                        provider: None,
                    }));
                }
                tracing::debug!(error = %err, "seed: ClientSeed failed");
                (None, None, None, None, None, None, None, None)
            }
        };
        let _ = async_tx.send(AsyncResult::Seed {
            generation,
            playback: seed.0,
            queue: seed.1,
            devices: seed.2,
            recent: seed.3,
            viz: seed.4,
            provider_catalog: seed.5,
            preferences: seed.6,
            provider_policies: seed.7,
            fetched_at,
        });
    });
}

/// Start and poll a daemon-owned authentication session. The TUI never
/// owns the callback listener or credentials; it only renders snapshots.
fn spawn_login_flow(
    attempt_id: LoginAttemptId,
    async_tx: mpsc::UnboundedSender<AsyncResult>,
    mut cancel: watch::Receiver<bool>,
) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        let result = (async {
            let mut client =
                IpcClient::connect_with_source(spotuify_protocol::OperationSource::Tui).await?;
            let mut session = auth_session_response(
                client
                    .request(Request::AuthStart {
                        provider: None,
                        method: None,
                    })
                    .await?,
            )?;
            let mut cancel_requested = false;
            loop {
                let _ = async_tx.send(AsyncResult::LoginSession {
                    attempt_id,
                    session: session.clone(),
                });
                if !cancel_requested && *cancel.borrow() {
                    session = auth_session_response(
                        client
                            .request(Request::AuthCancel {
                                session_id: session.session_id,
                            })
                            .await?,
                    )?;
                    cancel_requested = true;
                }
                match &session.state {
                    AuthSessionState::Authorized => return Ok::<(), anyhow::Error>(()),
                    AuthSessionState::Failed { message } => anyhow::bail!(message.clone()),
                    AuthSessionState::Cancelled => anyhow::bail!("authentication cancelled"),
                    AuthSessionState::Starting
                    | AuthSessionState::AwaitingUser { .. }
                    | AuthSessionState::Waiting { .. } => {}
                }
                tokio::select! {
                    changed = cancel.changed(), if !cancel_requested => {
                        if changed.is_err() || *cancel.borrow() {
                            session = auth_session_response(
                                client.request(Request::AuthCancel {
                                    session_id: session.session_id,
                                }).await?,
                            )?;
                            cancel_requested = true;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                session = auth_session_response(
                    client
                        .request(Request::AuthPoll {
                            session_id: session.session_id,
                        })
                        .await?,
                )?;
            }
        })
        .await;
        let _ = async_tx.send(AsyncResult::LoginCompleted {
            attempt_id,
            result: result.map_err(short_error),
        });
    });
}

fn auth_session_response(response: Response) -> Result<AuthSessionData> {
    match response {
        Response::Ok {
            data: ResponseData::AuthSession { session },
        } => Ok(session),
        Response::Error { message, .. } => anyhow::bail!(message),
        other => anyhow::bail!("unexpected authentication response: {other:?}"),
    }
}

/// Platform fingerprint of our own executable, or `None` if it can't
/// be stat'd. Used to detect an in-place upgrade while the TUI is open.
#[cfg(unix)]
type BinaryFingerprint = (u64, i64);

#[cfg(not(unix))]
type BinaryFingerprint = (u64, Option<std::time::SystemTime>);

#[cfg(unix)]
fn current_binary_fingerprint() -> Option<BinaryFingerprint> {
    use std::os::unix::fs::MetadataExt;
    let exe = std::env::current_exe().ok()?;
    let meta = std::fs::metadata(&exe).ok()?;
    Some((meta.ino(), meta.mtime()))
}

#[cfg(not(unix))]
fn current_binary_fingerprint() -> Option<BinaryFingerprint> {
    let exe = std::env::current_exe().ok()?;
    let meta = std::fs::metadata(&exe).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// True when the executable on disk differs from the launch fingerprint:
/// replaced in place (inode/mtime change) or removed (`brew` cleanup of
/// the old Cellar). Unknown start fingerprint → can't tell → false.
fn binary_changed(start: Option<BinaryFingerprint>, now: Option<BinaryFingerprint>) -> bool {
    match (start, now) {
        (Some(start), Some(now)) => start != now,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Restart the (now-stale) daemon so it picks up the freshly-installed
/// binary. Fire-and-forget; the daemon's event stream re-seeds the TUI.
/// Enumerate audio outputs + read the configured device off the event
/// loop, then open the picker via `AsyncResult::AudioOutputs`.
fn spawn_audio_output_picker(async_tx: mpsc::UnboundedSender<AsyncResult>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        match request_data(Request::ListAudioOutputs).await {
            Ok(ResponseData::AudioOutputs { outputs, selected }) => {
                let _ = async_tx.send(AsyncResult::AudioOutputs {
                    outputs,
                    current: selected,
                });
            }
            Ok(_) => {
                let _ = async_tx.send(AsyncResult::Command(Box::new(Err(
                    "unexpected audio-output response".to_string(),
                ))));
            }
            Err(error) => {
                let _ = async_tx.send(AsyncResult::Command(Box::new(Err(short_error(error)))));
            }
        }
    });
}

fn handle_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) -> Result<bool> {
    if matches!(key.code, KeyCode::Char('c')) && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Ok(true);
    }

    if app.error.is_some() {
        if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
            app.dismiss_provider_policy_error();
            app.error = None;
        }
        return Ok(false);
    }

    // The fullscreen panel is a screen, not a modal: anything opened on top of
    // it owns the keyboard, so Esc must reach that overlay first and close it.
    if app.fullscreen_panel.is_some()
        && matches!(key.code, KeyCode::Esc)
        && !overlay_above_fullscreen_panel(app)
    {
        app.fullscreen_panel = None;
        return Ok(false);
    }

    // Auth-revoked re-login modal sits right under the error modal in
    // routing precedence. It blocks all other input because the user
    // can't usefully do anything until they re-authenticate.
    if app.login_modal.is_some() {
        handle_login_modal_key(app, key, async_tx);
        return Ok(false);
    }

    // Phase 13 (P13-L) — confirmation modal: only y/n/Esc allowed.
    if app.confirm_modal.is_some() {
        match (key.code, key.modifiers) {
            (KeyCode::Char('y') | KeyCode::Char('Y'), _) => {
                if let Some(modal) = app.confirm_modal.take() {
                    return match modal.on_confirm {
                        ConfirmAction::Tui(action) => apply_tui_action(app, action, async_tx),
                        ConfirmAction::PlaylistRemoveOccurrences {
                            playlist,
                            items,
                            message,
                        } => {
                            app.clear_playlist_occurrence_marks();
                            requests_then_refresh(
                                app,
                                async_tx,
                                vec![Request::PlaylistRemoveOccurrences {
                                    playlist,
                                    items,
                                    provider: None,
                                }],
                                message,
                            );
                            Ok(false)
                        }
                    };
                }
            }
            (KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc, _) => {
                app.confirm_modal = None;
            }
            _ => {}
        }
        return Ok(false);
    }

    if app.playlist_picker.is_some() {
        handle_playlist_picker_key(app, key, async_tx);
        return Ok(false);
    }

    if app.device_picker.is_some() {
        handle_device_picker_key(app, key, async_tx);
        return Ok(false);
    }

    if app.viz_style_picker.is_some() {
        handle_viz_style_picker_key(app, key, async_tx);
        return Ok(false);
    }

    if app.theme_picker.is_some() {
        handle_theme_picker_key(app, key, async_tx);
        return Ok(false);
    }

    if app.audio_output_picker.is_some() {
        handle_audio_output_picker_key(app, key, async_tx);
        return Ok(false);
    }

    if app.reminder_picker.is_some() {
        handle_reminder_picker_key(app, key, async_tx);
        return Ok(false);
    }

    if app.bookmark_note.is_some() {
        handle_bookmark_note_key(app, key, async_tx);
        return Ok(false);
    }

    if app.eq_overlay.is_some() {
        handle_eq_overlay_key(app, key, async_tx);
        return Ok(false);
    }

    if app.command_palette.visible {
        if let Some(action) = handle_palette_key(app, key) {
            return apply_tui_action(app, action, async_tx);
        }
        return Ok(false);
    }

    if app.artist_view.is_some() {
        handle_artist_view_key(app, key, async_tx);
        app.sync_selected_artwork(async_tx);
        return Ok(false);
    }

    // The fullscreen visualizer has nothing to navigate, so `q` closes it
    // rather than quitting the TUI. Deliberately below every modal and
    // overlay guard: anything opened on top of it still gets the key first.
    if app.fullscreen_panel == Some(FullscreenPanel::Visualizer)
        && matches!(key.code, KeyCode::Char('q'))
    {
        app.fullscreen_panel = None;
        return Ok(false);
    }

    // Text input MUST outrank every single-character global intercept
    // below ('R' restart, 'O' output picker, Delete confirm, the
    // notifications action keys): typing "Oasis" in the search box used
    // to open the audio-output picker and typing "Daily" into the
    // playlist filter popped a delete-playlist confirm.
    if app.search_input_active || app.list_filter_active {
        handle_text_input(app, key, async_tx);
        app.sync_selected_artwork(async_tx);
        return Ok(false);
    }

    // Notifications screen: contextual action keys (Enter play, s snooze,
    // d dismiss, x cancel) act on the selected inbox notification or scheduled
    // reminder. Nav keys (j/k, digits, Esc) fall through to the generic map.
    if app.screen == Screen::Notifications && handle_notifications_key(app, key, async_tx) {
        return Ok(false);
    }

    // Bookmarks screen: Enter plays from the saved position, e edits the
    // note, x deletes. Nav keys fall through to the generic map.
    if app.screen == Screen::Bookmarks && handle_bookmarks_key(app, key, async_tx) {
        return Ok(false);
    }

    // Process lifecycle belongs to the root binary. Exit with an explicit
    // restart intent; the root restores/restarts/relaunches safely.
    if app.update_available && matches!(key.code, KeyCode::Char('R')) {
        app.restart_daemon_on_exit = true;
        app.update_available = false;
        // No toast here: the TUI exits immediately, so it would never render.
        // `run_tui` prints the restart notice to stdout after terminal restore.
        return Ok(true);
    }

    // Shift+O opens the local audio-output picker (which Mac speaker the
    // embedded player renders to). Uppercase + contextual-free so it
    // doesn't clash with lowercase per-page keys. Device enumeration is
    // spawned off the event loop — CoreAudio listing can block.
    if matches!(key.code, KeyCode::Char('O')) {
        spawn_audio_output_picker(async_tx.clone());
        return Ok(false);
    }

    // Delete: destructive remove on the current screen, behind a confirm
    // modal. `D` is reserved globally for the device picker.
    if matches!(key.code, KeyCode::Delete) {
        if let Some(modal) = delete_confirm_for_screen(app) {
            app.confirm_modal = Some(modal);
            return Ok(false);
        }
    }

    if app.show_help {
        handle_help_key(app, key);
        return Ok(false);
    }

    if let Some(action) = action_from_key(app, key) {
        return apply_tui_action(app, action, async_tx);
    }
    Ok(false)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MouseOutcome {
    Action(TuiAction),
    Seek(u64),
    Select(usize),
    /// Absolute volume from a click on the transport's volume bar.
    Volume(u8),
}

fn handle_mouse(
    app: &mut App,
    area: Rect,
    mouse: MouseEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) -> Result<bool> {
    let Some(outcome) = mouse_outcome(app, area, mouse) else {
        return Ok(false);
    };
    match outcome {
        MouseOutcome::Action(action) => apply_tui_action(app, action, async_tx),
        MouseOutcome::Seek(position_ms) => {
            if !app.action_supported(TuiAction::SeekForward) {
                app.toast = info_toast!(app.unsupported_action_message(TuiAction::SeekForward));
                return Ok(false);
            }
            command_then_refresh_transport(app, async_tx, CommandKind::Seek { position_ms });
            Ok(false)
        }
        MouseOutcome::Select(index) => {
            app.set_active_selection(index);
            app.sync_selected_artwork(async_tx);
            Ok(false)
        }
        MouseOutcome::Volume(percent) => {
            if !app.action_supported(TuiAction::VolumeUp) {
                app.toast = info_toast!(app.unsupported_action_message(TuiAction::VolumeUp));
                return Ok(false);
            }
            command_then_refresh_transport(
                app,
                async_tx,
                CommandKind::Volume {
                    volume_percent: percent,
                },
            );
            Ok(false)
        }
    }
}

/// True while any modal/overlay owns the screen. The mouse path must
/// honor the same gates as the keyboard path — without this, clicks
/// kept seeking, switching tabs, and firing transport actions (and the
/// scroll wheel kept changing volume) UNDERNEATH an open delete-confirm
/// or login modal.
/// `true` when a modal or picker is stacked on top of the fullscreen panel.
/// Deliberately excludes `fullscreen_panel` itself — this answers "is
/// something else in front of it", which is what decides who gets Esc.
fn overlay_above_fullscreen_panel(app: &App) -> bool {
    app.error.is_some()
        || app.login_modal.is_some()
        || app.confirm_modal.is_some()
        || app.playlist_picker.is_some()
        || app.device_picker.is_some()
        || app.viz_style_picker.is_some()
        || app.theme_picker.is_some()
        || app.audio_output_picker.is_some()
        || app.reminder_picker.is_some()
        || app.bookmark_note.is_some()
        || app.eq_overlay.is_some()
        || app.artist_view.is_some()
        || app.command_palette.visible
        || app.show_help
}

fn modal_blocks_input(app: &App) -> bool {
    app.fullscreen_panel.is_some() || overlay_above_fullscreen_panel(app)
}

fn mouse_outcome(app: &App, area: Rect, mouse: MouseEvent) -> Option<MouseOutcome> {
    if modal_blocks_input(app) {
        return None;
    }
    if let Some(outcome) = mouse_player_outcome(app, area, mouse) {
        return Some(outcome);
    }
    if !matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
        return None;
    }
    if let Some(action) = mouse_tab_action(app, area, mouse.column, mouse.row) {
        return Some(MouseOutcome::Action(action));
    }
    let (main, rail) = body_content_areas(area, app.right_rail);
    if rail.is_some_and(|rail| rect_contains(rail, mouse.column, mouse.row)) {
        return mouse_rail_outcome(app, app.right_rail, mouse.column, mouse.row);
    }
    mouse_row_selection(app, main, mouse.column, mouse.row).map(MouseOutcome::Select)
}

fn mouse_player_outcome(app: &App, area: Rect, mouse: MouseEvent) -> Option<MouseOutcome> {
    let player = bottom_player_area(area);
    if !rect_contains(player, mouse.column, mouse.row) {
        return None;
    }

    match mouse.kind {
        MouseEventKind::ScrollUp => return Some(MouseOutcome::Action(TuiAction::VolumeUp)),
        MouseEventKind::ScrollDown => return Some(MouseOutcome::Action(TuiAction::VolumeDown)),
        MouseEventKind::Down(MouseButton::Left) => {}
        _ => return None,
    }

    // Row-aware transport hit-testing: the right column of the player
    // hosts three rows of buttons (primary / toggles / volume). Without
    // this, every click in that column collapsed to PlayPause.
    if let Some(outcome) = mouse_transport_outcome(app, player, mouse.column, mouse.row) {
        return Some(outcome);
    }
    mouse_seek_position(app, player, mouse.column, mouse.row).map(MouseOutcome::Seek)
}

fn mouse_transport_outcome(app: &App, player: Rect, column: u16, row: u16) -> Option<MouseOutcome> {
    let inner = rect_inner(
        player,
        Margin {
            horizontal: 1,
            vertical: 1,
        },
    );
    // Same layout call as `render_now_playing`, so the transport rect
    // and chip widths track the responsive collapse exactly.
    let layout = ui::now_playing_layout(inner);
    let transport = layout.transport;
    if transport.width == 0 || !rect_contains(transport, column, row) {
        return None;
    }
    // Strip transport's 1-cell horizontal margin so columns match the
    // layout in `render_transport`.
    let local_col = column.saturating_sub(transport.x.saturating_add(1));
    let usable_width = transport.width.saturating_sub(2);
    if local_col >= usable_width {
        return None;
    }
    let compact = layout.compact_transport;
    let local_row = row.saturating_sub(transport.y);
    match local_row {
        // Primary buttons row — prev / play / next. Ranges come from
        // the same helper that lays out the rendered chips (the old
        // equal-thirds split fired PlayPause for clicks on ⏭).
        2 => {
            let [prev, play, next] = ui::transport_primary_ranges(compact);
            if prev.contains(&local_col) {
                Some(MouseOutcome::Action(TuiAction::Previous))
            } else if play.contains(&local_col) {
                Some(MouseOutcome::Action(TuiAction::PlayPause))
            } else if next.contains(&local_col) {
                Some(MouseOutcome::Action(TuiAction::Next))
            } else {
                None
            }
        }
        // Toggles row — shuffle, repeat, like. Ranges come from the
        // same helper `render_transport` uses for its chip labels, so
        // clicks land on the chip the user sees in either layout.
        4 => {
            let liked = app.playback.item.as_ref().is_some_and(|i| {
                app.marked_uris.contains(&i.uri)
                    || app.library_items.iter().any(|saved| saved.uri == i.uri)
            });
            let [shuffle, repeat, like] = ui::transport_toggle_ranges(
                app.playback.repeat.label(),
                app.playback.shuffle,
                liked,
                compact,
            );
            if shuffle.contains(&local_col) {
                Some(MouseOutcome::Action(TuiAction::ToggleShuffle))
            } else if repeat.contains(&local_col) {
                Some(MouseOutcome::Action(TuiAction::CycleRepeat))
            } else if like.contains(&local_col) {
                Some(MouseOutcome::Action(TuiAction::LikeSelection))
            } else {
                None
            }
        }
        // Volume row — click-to-set on the rendered bar.
        6 => {
            let bar = ui::transport_volume_bar_range(compact);
            if !bar.contains(&local_col) {
                return None;
            }
            let width = bar.end.saturating_sub(bar.start).max(1);
            let filled = local_col.saturating_sub(bar.start) + 1;
            let percent = (u32::from(filled) * 100 / u32::from(width)).min(100) as u8;
            Some(MouseOutcome::Volume(percent))
        }
        _ => None,
    }
}

fn mouse_tab_action(app: &App, area: Rect, column: u16, row: u16) -> Option<TuiAction> {
    let tabs = body_tabs_area(area);
    if !rect_contains(tabs, column, row) || tabs.width == 0 {
        return None;
    }
    // Same layout call as `render_body`, so clicks land on the tab the
    // user sees regardless of which responsive mode is active.
    let selected = Screen::ALL
        .iter()
        .position(|screen| *screen == app.screen)
        .unwrap_or(0);
    let (_, ranges) = ui::tab_strip_layout(selected, tabs.width);
    let relative = column.saturating_sub(tabs.x);
    ranges
        .iter()
        .find(|(_, range)| range.contains(&relative))
        .and_then(|(index, _)| Screen::ALL.get(*index))
        .copied()
        .map(screen_action)
}

fn mouse_rail_outcome(
    app: &App,
    mode: RightRailMode,
    column: u16,
    row: u16,
) -> Option<MouseOutcome> {
    // Targets come from the renderer: the hide chip rect is where the
    // "Q hide" text is actually drawn (the old hotspot was the
    // rightmost 10 columns while the text sat on the left).
    use crate::hit::HitTarget;
    let target = app.hit_map.borrow().target_at(column, row)?;
    let action = match (target, mode) {
        (HitTarget::RailToggle, RightRailMode::Queue) => TuiAction::ToggleQueueRail,
        (HitTarget::RailToggle, RightRailMode::Lyrics) => TuiAction::ToggleLyricsRail,
        (HitTarget::RailToggle, RightRailMode::Hints) => TuiAction::ToggleHintsRail,
        (HitTarget::RailFullscreen, RightRailMode::Queue | RightRailMode::Lyrics) => {
            TuiAction::ToggleRailFullscreen
        }
        _ => return None,
    };
    Some(MouseOutcome::Action(action))
}

fn mouse_row_selection(app: &App, area: Rect, column: u16, row: u16) -> Option<usize> {
    if !rect_contains(area, column, row) {
        return None;
    }
    // Diagnostics' log pane keeps its custom mapping (variable-height
    // wrapped lines). Every other screen resolves through the hit map
    // the renderers populated THIS frame — exact rows, exact scroll
    // offsets, exact column splits, because the renderer registered
    // what it drew. (The old per-screen math here assumed 1-line rows
    // against 2-line rendered lists and ignored scrolling: clicks
    // selected the wrong row on most screens.)
    if app.fullscreen_panel == Some(FullscreenPanel::Diagnostics) {
        return diagnostics_log_index(app, area, column, row);
    }
    match app.hit_map.borrow().target_at(column, row) {
        Some(crate::hit::HitTarget::Row { index }) => Some(index),
        _ => None,
    }
}

fn diagnostics_log_index(app: &App, area: Rect, column: u16, row: u16) -> Option<usize> {
    let columns = split_percent(area, 45);
    let right = columns.1;
    if !rect_contains(right, column, row) {
        return None;
    }
    let lines = app.filtered_diagnostics_logs();
    list_index_from_row(right, 8, row, lines.len(), 1)
}

fn list_index_from_row(
    area: Rect,
    top_offset: u16,
    row: u16,
    len: usize,
    row_height: u16,
) -> Option<usize> {
    let list = content_list_area(area, top_offset);
    if !rect_contains(list, list.x, row) || row <= list.y {
        return None;
    }
    let index = (row.saturating_sub(list.y + 1) / row_height.max(1)) as usize;
    (index < len).then_some(index)
}

fn mouse_seek_position(app: &App, player: Rect, column: u16, row: u16) -> Option<u64> {
    let item = app.playback.item.as_ref().or(app.last_played.as_ref())?;
    let progress = player_progress_area(player);
    if !rect_contains(progress, column, row) || progress.width == 0 {
        return None;
    }
    let relative = column.saturating_sub(progress.x).min(progress.width);
    let ratio = relative as f64 / progress.width as f64;
    Some((item.duration_ms as f64 * ratio).round() as u64)
}

fn bottom_player_area(area: Rect) -> Rect {
    // Same solver the renderer uses — at tiny heights the chrome
    // shrinks and fixed offsets drifted off the drawn player.
    ui::root_chrome_layout(area)[1]
}

fn player_progress_area(player: Rect) -> Rect {
    let inner = rect_inner(
        player,
        Margin {
            horizontal: 1,
            vertical: 1,
        },
    );
    // The progress gauge lives in the track panel; when the responsive
    // layout drops that panel there is nothing to click (zero width).
    // `track_gauge_rect` is the SAME geometry the renderer draws the
    // gauge with — row and x-origin included.
    match ui::now_playing_layout(inner).track {
        Some(track) => ui::track_gauge_rect(track),
        None => Rect::new(inner.x, inner.y, 0, 0),
    }
}

fn body_tabs_area(area: Rect) -> Rect {
    let body = ui::root_chrome_layout(area)[0];
    // Horizontal margin 2 = the body block's LEFT/RIGHT border plus its
    // 1-cell inner margin, so columns here line up with `render_body`'s
    // tab strip exactly (the strip's ranges are relative to this x).
    let inner = rect_inner(
        body,
        Margin {
            horizontal: 2,
            vertical: 0,
        },
    );
    // Only the strip row itself (rows[1] of the body stack) — the
    // padding rows above/below are not tab hotspots.
    Rect::new(
        inner.x,
        inner.y.saturating_add(1),
        inner.width,
        1.min(inner.height),
    )
}

fn body_content_areas(area: Rect, rail: RightRailMode) -> (Rect, Option<Rect>) {
    let body = ui::root_chrome_layout(area)[0];
    let inner = rect_inner(
        body,
        Margin {
            horizontal: 2,
            vertical: 0,
        },
    );
    // Content sits below the 3-row tab band (pad, strip, pad) — the
    // body stack `render_body` lays out.
    let content = Rect::new(
        inner.x,
        inner.y.saturating_add(3),
        inner.width,
        inner.height.saturating_sub(3),
    );
    if rail == RightRailMode::Hidden || content.width < 96 {
        return (content, None);
    }
    let rail_width = 38.min(content.width);
    let main = Rect::new(
        content.x,
        content.y,
        content.width.saturating_sub(rail_width),
        content.height,
    );
    let rail = Rect::new(
        content.x.saturating_add(main.width),
        content.y,
        rail_width,
        content.height,
    );
    (main, Some(rail))
}

fn content_list_area(area: Rect, top_offset: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(top_offset),
        area.width,
        area.height.saturating_sub(top_offset),
    )
}

fn split_percent(area: Rect, left_percent: u16) -> (Rect, Rect) {
    let left_width = (area.width as u32 * left_percent as u32 / 100) as u16;
    (
        Rect::new(area.x, area.y, left_width, area.height),
        Rect::new(
            area.x.saturating_add(left_width),
            area.y,
            area.width.saturating_sub(left_width),
            area.height,
        ),
    )
}

/// Group the shared library cache by its two consuming surfaces.
/// All music kinds retain their relative order and come first; Show /
/// Episode retain their relative order and come last. Each screen then
/// filters this Vec without disturbing the provider's order.
pub(crate) fn group_library_items_by_surface(items: Vec<MediaItem>) -> Vec<MediaItem> {
    let (music, podcasts): (Vec<_>, Vec<_>) = items
        .into_iter()
        .partition(|item| !matches!(item.kind, MediaKind::Show | MediaKind::Episode));
    music.into_iter().chain(podcasts).collect()
}

/// Pick the index in `items` that the cursor should snap to when a
/// search hasn't yet been steered by the user. Priority order matches
/// `search_groups` and is also what `g t/r/b/p/s/e` would jump to:
/// Tracks first, then Artists, Albums, Playlists, Shows, Episodes.
/// Returns `None` only when `items` is empty.
pub(crate) fn preferred_search_index(items: &[MediaItem]) -> Option<usize> {
    const PRIORITY: [MediaKind; 6] = [
        MediaKind::Track,
        MediaKind::Artist,
        MediaKind::Album,
        MediaKind::Playlist,
        MediaKind::Show,
        MediaKind::Episode,
    ];
    PRIORITY
        .iter()
        .find_map(|kind| items.iter().position(|item| item.kind == *kind))
}

fn rect_inner(area: Rect, margin: Margin) -> Rect {
    let horizontal = margin.horizontal.saturating_mul(2);
    let vertical = margin.vertical.saturating_mul(2);
    Rect::new(
        area.x.saturating_add(margin.horizontal),
        area.y.saturating_add(margin.vertical),
        area.width.saturating_sub(horizontal),
        area.height.saturating_sub(vertical),
    )
}

fn rect_contains(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x
        && column < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}

fn handle_text_input(app: &mut App, key: KeyEvent, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    if app.search_input_active {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => app.search_input_active = false,
            (KeyCode::Enter, _) => {
                app.search_input_active = false;
                start_search(app, async_tx);
            }
            (KeyCode::Backspace, _) => {
                app.search_query.pop();
            }
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                app.search_query.push(c);
            }
            _ => {}
        }
        return;
    }

    match (key.code, key.modifiers) {
        (KeyCode::Esc | KeyCode::Enter, _) => app.list_filter_active = false,
        (KeyCode::Backspace, _) => {
            app.list_filter_query.pop();
            app.set_active_selection(0);
        }
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            app.list_filter_query.push(c);
            app.set_active_selection(0);
        }
        _ => {}
    }
}

fn handle_artist_view_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let Some(view) = app.artist_view.as_mut() else {
        return;
    };
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) | (KeyCode::Char('q'), _) | (KeyCode::Char('b'), KeyModifiers::NONE) => {
            app.artist_view = None;
        }
        (KeyCode::Tab, _) | (KeyCode::Char('l'), KeyModifiers::NONE) => {
            view.focus = view.cycle_focus(true);
        }
        (KeyCode::BackTab, _) | (KeyCode::Char('h'), KeyModifiers::NONE) => {
            view.focus = view.cycle_focus(false);
        }
        (KeyCode::Char('L'), _) => {
            // Toggle the in-library filter. Selection resets to the first
            // visible album; no refetch — the daemon already tagged each one.
            view.library_only = !view.library_only;
            view.album_selected = 0;
            let mode = if view.library_only { "library" } else { "all" };
            let next_uri = view.visible_albums().first().map(|a| a.uri.clone());
            if let Some(album_uri) = next_uri {
                load_album_tracks(app, async_tx, album_uri);
            } else if let Some(view) = app.artist_view.as_mut() {
                view.album_tracks.clear();
                view.track_selected = 0;
            }
            app.toast = info_toast!(format!("Showing {mode} releases"));
        }
        (KeyCode::Char('F'), _) => {
            let uri = view.artist_uri.clone();
            let name = view.artist_name.clone();
            let was_following = view.is_followed == Some(true);
            let request = if was_following {
                Request::ArtistUnfollow { artist: uri }
            } else {
                Request::ArtistFollow { artist: uri }
            };
            let message = if was_following {
                format!("Unfollowed {name}")
            } else {
                format!("Followed {name}")
            };
            requests_then_refresh(app, async_tx, vec![request], message);
        }
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => match view.focus {
            ArtistViewSide::Popular => {
                if !view.top_tracks.is_empty() {
                    let last = view.top_tracks.len() - 1;
                    view.top_selected = view.top_selected.saturating_add(1).min(last);
                }
            }
            ArtistViewSide::Albums => {
                let visible = view.visible_albums();
                if !visible.is_empty() {
                    let last = visible.len() - 1;
                    let next = view.album_selected.saturating_add(1).min(last);
                    let next_uri = (next != view.album_selected).then(|| visible[next].uri.clone());
                    drop(visible);
                    if let Some(album_uri) = next_uri {
                        view.album_selected = next;
                        load_album_tracks(app, async_tx, album_uri);
                    }
                }
            }
            ArtistViewSide::Tracks => {
                if !view.album_tracks.is_empty() {
                    let last = view.album_tracks.len() - 1;
                    view.track_selected = view.track_selected.saturating_add(1).min(last);
                }
            }
        },
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => match view.focus {
            ArtistViewSide::Popular => {
                view.top_selected = view.top_selected.saturating_sub(1);
            }
            ArtistViewSide::Albums => {
                if view.album_selected > 0 {
                    let prev = view.album_selected - 1;
                    let prev_uri = view.visible_albums().get(prev).map(|a| a.uri.clone());
                    if let Some(album_uri) = prev_uri {
                        view.album_selected = prev;
                        load_album_tracks(app, async_tx, album_uri);
                    }
                }
            }
            ArtistViewSide::Tracks => {
                view.track_selected = view.track_selected.saturating_sub(1);
            }
        },
        (KeyCode::Enter, _) => match view.focus {
            ArtistViewSide::Popular => {
                if let Some(track) = view.top_tracks.get(view.top_selected).cloned() {
                    let name = track.name.clone();
                    command_then_refresh(app, async_tx, CommandKind::PlayItem { item: track });
                    app.toast = info_toast!(format!("Playing {name}"));
                    app.artist_view = None;
                }
            }
            ArtistViewSide::Albums => {
                let album = view
                    .visible_albums()
                    .get(view.album_selected)
                    .map(|album| (*album).clone());
                if let Some(album) = album {
                    let name = album.name.clone();
                    command_then_refresh(app, async_tx, CommandKind::PlayItem { item: album });
                    app.toast = info_toast!(format!("Playing album {name}"));
                    app.artist_view = None;
                }
            }
            ArtistViewSide::Tracks => {
                if let Some(track) = view.album_tracks.get(view.track_selected).cloned() {
                    let name = track.name.clone();
                    command_then_refresh(app, async_tx, CommandKind::PlayItem { item: track });
                    app.toast = info_toast!(format!("Playing {name}"));
                    app.artist_view = None;
                }
            }
        },
        (KeyCode::Char('e'), KeyModifiers::NONE)
            if matches!(view.focus, ArtistViewSide::Tracks | ArtistViewSide::Popular) =>
        {
            let track = if view.focus == ArtistViewSide::Popular {
                view.top_tracks.get(view.top_selected).cloned()
            } else {
                view.album_tracks.get(view.track_selected).cloned()
            };
            if let Some(track) = track {
                let name = track.name.clone();
                command_then_refresh(app, async_tx, CommandKind::QueueItem { item: track });
                app.toast = info_toast!(format!("Queued {name}"));
            }
        }
        _ => {}
    }
}

fn handle_playlist_picker_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) | (KeyCode::Char('q'), _) => {
            app.playlist_picker = None;
            app.toast = info_toast!("Canceled playlist add".to_string());
        }
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            move_playlist_picker(app, 1);
        }
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
            move_playlist_picker(app, -1);
        }
        (KeyCode::Char(' '), KeyModifiers::NONE) => toggle_playlist_picker_selection(app),
        (KeyCode::Enter, _) | (KeyCode::Char('a'), KeyModifiers::NONE) => {
            let requests = playlist_picker_requests(app);
            app.playlist_picker = None;
            let count = requests.len();
            if count == 0 {
                app.toast = info_toast!("No playlist selected".to_string());
            } else {
                requests_then_refresh(
                    app,
                    async_tx,
                    requests,
                    format!("Added item(s) to {count} playlist(s)"),
                );
            }
        }
        _ => {}
    }
}

fn move_playlist_picker(app: &mut App, delta: isize) {
    let len = app.filtered_playlists().len();
    let Some(picker) = app.playlist_picker.as_mut() else {
        return;
    };
    if len == 0 {
        picker.selected = 0;
        return;
    }
    let selected = picker.selected.min(len - 1);
    picker.selected = if delta < 0 {
        selected.saturating_sub(delta.unsigned_abs())
    } else {
        (selected + delta as usize).min(len - 1)
    };
}

fn toggle_playlist_picker_selection(app: &mut App) {
    let playlists = app.filtered_playlists();
    let Some(picker) = app.playlist_picker.as_mut() else {
        return;
    };
    let Some(playlist) = playlists.get(picker.selected) else {
        return;
    };
    if !picker.selected_playlist_ids.insert(playlist.id.clone()) {
        picker.selected_playlist_ids.remove(&playlist.id);
    }
}

/// Key handling for the auth re-login modal. State machine:
/// - `AwaitingConfirm`: Enter → kick off OAuth + transition to `InProgress`. Esc → dismiss.
/// - `InProgress`: ignore Enter; Esc → cancel the daemon session and dismiss.
/// - `Failed`: Enter → retry. Esc → dismiss.
fn handle_login_modal_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let Some(modal) = app.login_modal.as_mut() else {
        return;
    };
    match (modal.phase.clone(), key.code) {
        (LoginPhase::AwaitingConfirm, KeyCode::Enter) => {
            modal.phase = LoginPhase::InProgress;
            let attempt_id = next_login_attempt_id();
            modal.attempt_id = Some(attempt_id);
            let (cancel, cancel_rx) = watch::channel(false);
            modal.cancel = Some(cancel);
            spawn_login_flow(attempt_id, async_tx.clone(), cancel_rx);
        }
        (LoginPhase::AwaitingConfirm, KeyCode::Esc) => {
            app.login_modal = None;
            app.toast = info_toast!("Re-authentication dismissed".to_string());
        }
        (LoginPhase::InProgress, KeyCode::Esc) => {
            if let Some(cancel) = modal.cancel.as_ref() {
                let _ = cancel.send(true);
            }
            modal.phase = LoginPhase::Cancelling;
            app.toast = info_toast!("Cancelling re-authentication…".to_string());
        }
        (LoginPhase::Cancelling, _) => {}
        (LoginPhase::Failed(_), KeyCode::Enter) => {
            modal.phase = LoginPhase::InProgress;
            modal.session = None;
            let attempt_id = next_login_attempt_id();
            modal.attempt_id = Some(attempt_id);
            let (cancel, cancel_rx) = watch::channel(false);
            modal.cancel = Some(cancel);
            spawn_login_flow(attempt_id, async_tx.clone(), cancel_rx);
        }
        (LoginPhase::Failed(_), KeyCode::Esc) => {
            app.login_modal = None;
        }
        _ => {}
    }
}

fn handle_device_picker_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    if app.devices_unavailable_reason().is_some() {
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
            app.device_picker = None;
            app.list_filter_active = false;
            app.list_filter_query.clear();
            app.toast = info_toast!("Closed device picker".to_string());
        }
        return;
    }

    if app.list_filter_active {
        handle_text_input(app, key, async_tx);
        let len = app.filtered_devices().len();
        if let Some(picker) = app.device_picker.as_mut() {
            picker.selected = picker.selected.min(len.saturating_sub(1));
        }
        return;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) | (KeyCode::Char('q'), _) => {
            app.device_picker = None;
            app.list_filter_query.clear();
            app.toast = info_toast!("Canceled device pick".to_string());
        }
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            move_device_picker(app, 1);
        }
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
            move_device_picker(app, -1);
        }
        (KeyCode::Enter, _) | (KeyCode::Char('x'), KeyModifiers::NONE) => {
            transfer_device_picker_selection(app, async_tx);
        }
        (KeyCode::Char('+') | KeyCode::Char('='), KeyModifiers::NONE) => {
            adjust_device_picker_volume(app, async_tx, 5);
        }
        (KeyCode::Char('-'), KeyModifiers::NONE) => {
            adjust_device_picker_volume(app, async_tx, -5);
        }
        (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
            app.list_filter_active = true;
        }
        (KeyCode::Char('u'), KeyModifiers::NONE) => {
            spawn_device_picker_refresh(async_tx.clone());
            app.toast = info_toast!("Refreshing devices…".to_string());
        }
        (KeyCode::Char('O'), _) => {
            app.device_picker = None;
            app.list_filter_query.clear();
            spawn_audio_output_picker(async_tx.clone());
        }
        _ => {}
    }
}

fn handle_audio_output_picker_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) | (KeyCode::Char('q'), _) => {
            app.audio_output_picker = None;
        }
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            move_audio_output_picker(app, 1);
        }
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
            move_audio_output_picker(app, -1);
        }
        (KeyCode::Enter, _) => apply_audio_output_picker_selection(app, async_tx),
        _ => {}
    }
}

fn move_audio_output_picker(app: &mut App, delta: isize) {
    let Some(picker) = app.audio_output_picker.as_mut() else {
        return;
    };
    let len = picker.outputs.len();
    if len == 0 {
        return;
    }
    picker.selected = (picker.selected as isize + delta).rem_euclid(len as isize) as usize;
}

fn apply_audio_output_picker_selection(
    app: &mut App,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let Some(picker) = app.audio_output_picker.take() else {
        return;
    };
    let Some(name) = picker.outputs.get(picker.selected).cloned() else {
        return;
    };
    let value = audio_output_config_value(&name);
    // The daemon owns both the live rebind and persisted preference. Clients
    // never edit provider config directly.
    let device = (!value.is_empty()).then(|| value.to_string());
    let async_tx_inner = async_tx.clone();
    tokio::spawn(async move {
        let outcome = match request_data(Request::SetAudioOutput { device }).await {
            Ok(ResponseData::Ack { message }) => Ok(CommandResult {
                message: Some(message),
                request_refresh: true,
                ..Default::default()
            }),
            Ok(_) => Err("unexpected response to set-audio-output".to_string()),
            Err(err) => Err(short_error(err)),
        };
        let _ = async_tx_inner.send(AsyncResult::Command(Box::new(outcome)));
    });
    app.toast = info_toast!(format!(
        "Audio output → {}…",
        audio_output_toast_label(&name)
    ));
}

fn audio_output_config_value(selection: &str) -> &str {
    if selection == SYSTEM_AUDIO_OUTPUT_LABEL {
        ""
    } else {
        selection
    }
}

fn audio_output_toast_label(selection: &str) -> &str {
    if selection == SYSTEM_AUDIO_OUTPUT_LABEL {
        "system default"
    } else {
        selection
    }
}

fn move_device_picker(app: &mut App, delta: isize) {
    let len = app.filtered_devices().len();
    let Some(picker) = app.device_picker.as_mut() else {
        return;
    };
    if len == 0 {
        picker.selected = 0;
        return;
    }
    let selected = picker.selected.min(len - 1);
    picker.selected = if delta < 0 {
        selected.saturating_sub(delta.unsigned_abs())
    } else {
        (selected + delta as usize).min(len - 1)
    };
}

fn handle_help_key(app: &mut App, key: KeyEvent) {
    match (key.code, key.modifiers) {
        (KeyCode::Esc | KeyCode::Enter, _) | (KeyCode::Char('?'), _) | (KeyCode::Char('q'), _) => {
            app.show_help = false;
            app.help_query.clear();
        }
        (KeyCode::Backspace, _) => {
            app.help_query.pop();
        }
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => app.help_query.push(c),
        _ => {}
    }
}

fn handle_palette_key(app: &mut App, key: KeyEvent) -> Option<TuiAction> {
    match (key.code, key.modifiers) {
        (KeyCode::Enter, _) => app.command_palette.confirm(),
        (KeyCode::Esc, _) => {
            app.command_palette.close();
            None
        }
        (KeyCode::Backspace, _) => {
            app.command_palette.on_backspace();
            None
        }
        (KeyCode::Down, _) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
            app.command_palette.select_next();
            None
        }
        (KeyCode::Up, _) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
            app.command_palette.select_prev();
            None
        }
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            app.command_palette.on_char(c);
            None
        }
        _ => None,
    }
}

fn search_sort_label(sort: SearchSortData) -> &'static str {
    match sort {
        SearchSortData::Relevance => "Relevance",
        SearchSortData::Name => "Name",
        SearchSortData::Duration => "Duration",
        SearchSortData::Artist => "Artist",
        SearchSortData::Date => "Date",
    }
}

fn action_from_key(app: &mut App, key: KeyEvent) -> Option<TuiAction> {
    if app.pending_g {
        app.pending_g = false;
        if matches!(
            (key.code, key.modifiers),
            (KeyCode::Char('g'), KeyModifiers::NONE)
        ) {
            return Some(TuiAction::JumpTop);
        }
        // `g` + kind letter jumps the cursor to the first item of
        // that kind on the Search screen. The visual focus follows
        // the cursor (focused_card_block highlights the panel
        // containing the selected item), so one keystroke after
        // `g` lands the user on the panel they want.
        if app.screen == Screen::Search {
            let kind = match (key.code, key.modifiers) {
                (KeyCode::Char('t'), KeyModifiers::NONE) => Some(MediaKind::Track),
                (KeyCode::Char('r'), KeyModifiers::NONE) => Some(MediaKind::Artist),
                (KeyCode::Char('b'), KeyModifiers::NONE) => Some(MediaKind::Album),
                (KeyCode::Char('p'), KeyModifiers::NONE) => Some(MediaKind::Playlist),
                (KeyCode::Char('s'), KeyModifiers::NONE) => Some(MediaKind::Show),
                (KeyCode::Char('e'), KeyModifiers::NONE) => Some(MediaKind::Episode),
                _ => None,
            };
            if let Some(target_kind) = kind {
                if let Some(idx) = app
                    .visible_items()
                    .iter()
                    .position(|item| item.kind == target_kind)
                {
                    app.selected = idx;
                    // Explicit pane pick — same intent as moving the
                    // cursor manually. Stop auto-snapping back to the
                    // preferred kind on the next streamed page.
                    app.search_user_steered = true;
                    return None;
                }
                app.toast = info_toast!(format!(
                    "No {} results",
                    target_kind.label().to_ascii_lowercase()
                ));
                return None;
            }
        }
    }

    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), KeyModifiers::NONE) => Some(TuiAction::Quit),
        (KeyCode::Char('?'), _) => Some(TuiAction::Help),
        (KeyCode::Char('p'), KeyModifiers::CONTROL) => Some(TuiAction::OpenCommandPalette),
        (KeyCode::Char('1'), KeyModifiers::NONE) => Some(TuiAction::OpenPlayer),
        (KeyCode::Char('2'), KeyModifiers::NONE) => Some(TuiAction::OpenSearch),
        (KeyCode::Char('3'), KeyModifiers::NONE) => Some(TuiAction::OpenLibrary),
        (KeyCode::Char('4'), KeyModifiers::NONE) => Some(TuiAction::OpenPlaylists),
        (KeyCode::Char('5'), KeyModifiers::NONE) => Some(TuiAction::OpenPodcasts),
        (KeyCode::Char('6'), KeyModifiers::NONE) => Some(TuiAction::OpenHistory),
        (KeyCode::Char('7'), KeyModifiers::NONE) => Some(TuiAction::OpenNotifications),
        (KeyCode::Char('8'), KeyModifiers::NONE) => Some(TuiAction::OpenBookmarks),
        (KeyCode::Char('B'), _) => Some(TuiAction::BookmarkNow),
        (KeyCode::Char(']'), KeyModifiers::NONE) => Some(TuiAction::SpeedUp),
        (KeyCode::Char('['), KeyModifiers::NONE) => Some(TuiAction::SpeedDown),
        // `e` is queue-selection and `v`/`V` are the visualizer, so the EQ
        // takes `E` (editor) and Ctrl-e (cycle preset).
        (KeyCode::Char('E'), _) => Some(TuiAction::OpenEqualizer),
        (KeyCode::Char('e'), KeyModifiers::CONTROL) => Some(TuiAction::CycleEqPreset),
        (KeyCode::Char('q'), KeyModifiers::ALT) => Some(TuiAction::OpenQueue),
        (KeyCode::Char('D'), _) => Some(TuiAction::OpenDevicePicker),
        (KeyCode::Char('Q'), _) => Some(TuiAction::ToggleQueueRail),
        (KeyCode::Char('L'), _) => Some(TuiAction::ToggleLyricsRail),
        (KeyCode::Char('H'), _) => Some(TuiAction::ToggleHintsRail),
        (KeyCode::Char('F'), _) => Some(TuiAction::ToggleRailFullscreen),
        // On Search, Tab cycles between the 6 result panels in place
        // of switching the global tab — the user is mid-search and
        // doesn't want to jump out. BackTab cycles the other way.
        // Everywhere else Tab still rotates tabs.
        (KeyCode::Tab, _) if app.screen == Screen::Search => {
            cycle_search_panel(app, 1);
            None
        }
        (KeyCode::BackTab, _) if app.screen == Screen::Search => {
            cycle_search_panel(app, -1);
            None
        }
        (KeyCode::Tab, _) => Some(adjacent_supported_screen_action(app, 1)),
        (KeyCode::BackTab, _) => Some(adjacent_supported_screen_action(app, -1)),
        (KeyCode::Esc, _) if app.selected_count() > 0 => Some(TuiAction::ClearMarks),
        (KeyCode::Esc, _) => Some(TuiAction::Back),
        (KeyCode::Char('/'), KeyModifiers::NONE) => Some(TuiAction::StartSearchInput),
        (KeyCode::Char('f'), KeyModifiers::CONTROL) => Some(TuiAction::StartListFilter),
        (KeyCode::Char('j') | KeyCode::Down, _) => Some(TuiAction::MoveDown),
        (KeyCode::Char('k') | KeyCode::Up, _) => Some(TuiAction::MoveUp),
        (KeyCode::PageDown, _) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
            Some(TuiAction::PageDown)
        }
        (KeyCode::PageUp, _) | (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
            Some(TuiAction::PageUp)
        }
        (KeyCode::Char('g'), KeyModifiers::NONE) => {
            app.pending_g = true;
            None
        }
        (KeyCode::Home, _) if app.screen == Screen::Search && app.fullscreen_panel.is_none() => {
            Some(TuiAction::JumpTop)
        }
        (KeyCode::End, _) if app.screen == Screen::Search && app.fullscreen_panel.is_none() => {
            Some(TuiAction::JumpBottom)
        }
        (KeyCode::Char('G'), _) => Some(TuiAction::JumpBottom),
        (KeyCode::Enter, _)
            if (app.screen == Screen::Playlists && app.selected_playlist_id.is_none())
                || (app.screen == Screen::Podcasts && app.selected_podcast_show_uri.is_none()) =>
        {
            Some(TuiAction::OpenSelected)
        }
        (KeyCode::Enter, _) => Some(TuiAction::PlaySelected),
        (KeyCode::Char(' '), KeyModifiers::NONE) => Some(TuiAction::PlayPause),
        (KeyCode::Char('n'), KeyModifiers::NONE) => Some(TuiAction::Next),
        (KeyCode::Char('p'), KeyModifiers::NONE) => Some(TuiAction::Previous),
        (KeyCode::Left, _) | (KeyCode::Char('<'), _) => Some(TuiAction::SeekBack),
        (KeyCode::Right, _) | (KeyCode::Char('>'), _) => Some(TuiAction::SeekForward),
        (KeyCode::Char('+') | KeyCode::Char('='), KeyModifiers::NONE) => Some(TuiAction::VolumeUp),
        (KeyCode::Char('-'), KeyModifiers::NONE) => Some(TuiAction::VolumeDown),
        (KeyCode::Char('s'), KeyModifiers::NONE) => Some(TuiAction::ToggleShuffle),
        (KeyCode::Char('r'), KeyModifiers::NONE) => Some(TuiAction::CycleRepeat),
        (KeyCode::Char('e'), KeyModifiers::NONE) => Some(TuiAction::QueueSelection),
        (KeyCode::Char('a'), KeyModifiers::NONE) | (KeyCode::Char('A'), _) => {
            Some(TuiAction::AddSelectionToPlaylist)
        }
        // Search-screen result refinements (client-side): cycle sort / type
        // filter. Only when results are focused — typing handles letters first.
        (KeyCode::Char('S'), _) if app.screen == Screen::Search => {
            app.cycle_search_sort();
            None
        }
        (KeyCode::Char('T'), _) if app.screen == Screen::Search => {
            app.cycle_search_kind_filter();
            None
        }
        (KeyCode::Char('l'), KeyModifiers::NONE) => Some(TuiAction::LikeSelection),
        (KeyCode::Char('o'), KeyModifiers::NONE) => Some(TuiAction::OpenSelectedArtist),
        (KeyCode::Char('O'), _) => Some(TuiAction::OpenSelectedAlbum),
        (KeyCode::Char('R'), _) => Some(TuiAction::RemindMe),
        (KeyCode::Char('U'), _) => Some(TuiAction::RefreshMedia),
        (KeyCode::Char('u'), KeyModifiers::NONE) => {
            // Contextual: on Diagnostics, `u` undoes the last reversible
            // op (the safety-net key); everywhere else it refreshes.
            if app.fullscreen_panel == Some(FullscreenPanel::Diagnostics) {
                Some(TuiAction::UndoLastOperation)
            } else {
                Some(TuiAction::Refresh)
            }
        }
        (KeyCode::Char('b'), KeyModifiers::NONE) => Some(TuiAction::Back),
        (KeyCode::Char('m'), KeyModifiers::NONE) => Some(TuiAction::ToggleMark),
        (KeyCode::Char('M'), _) => Some(TuiAction::MarkRange),
        (KeyCode::Char('z'), KeyModifiers::NONE) => Some(TuiAction::TogglePlayerMode),
        // Phase 17 — visualizer keybindings. `v` toggles enable, `V` opens
        // the fullscreen visualizer, ctrl+v opens the style picker.
        (KeyCode::Char('v'), KeyModifiers::NONE) => Some(TuiAction::ToggleViz),
        (KeyCode::Char('v'), KeyModifiers::CONTROL) => Some(TuiAction::OpenVizStylePicker),
        (KeyCode::Char('t'), KeyModifiers::NONE) => Some(TuiAction::OpenThemePicker),
        (KeyCode::Char('V'), _) => Some(TuiAction::ToggleVizFullscreen),
        _ => None,
    }
}

fn apply_tui_action(
    app: &mut App,
    action: TuiAction,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) -> Result<bool> {
    if !app.action_supported(action) {
        app.toast = info_toast!(app.unsupported_action_message(action));
        return Ok(false);
    }
    match action {
        TuiAction::Quit => return Ok(true),
        TuiAction::Help => app.show_help = !app.show_help,
        TuiAction::OpenCommandPalette => {
            let context = app.current_action_context();
            let selected_count = app.selected_count();
            let unavailable = app.unavailable_actions();
            app.command_palette
                .open_with_unavailable(context, selected_count, unavailable);
        }
        TuiAction::OpenPlayer
        | TuiAction::OpenSearch
        | TuiAction::OpenLibrary
        | TuiAction::OpenPlaylists
        | TuiAction::OpenPodcasts => {
            apply_screen_switch(app, action);
        }
        TuiAction::OpenQueue => {
            app.fullscreen_panel = Some(FullscreenPanel::Queue);
            app.selected = 0;
            app.request_refresh();
        }
        TuiAction::OpenDevicePicker => open_device_picker(app, async_tx),
        TuiAction::OpenDiagnostics => {
            app.fullscreen_panel = Some(FullscreenPanel::Diagnostics);
            app.selected = 0;
            app.request_refresh();
        }
        TuiAction::OpenLyrics => {
            app.fullscreen_panel = Some(FullscreenPanel::Lyrics);
            app.selected = 0;
            app.request_lyrics_if_visible();
        }
        TuiAction::OpenNotifications => {
            switch_screen(app, Screen::Notifications);
            spawn_load_reminders(async_tx);
        }
        TuiAction::OpenBookmarks => {
            switch_screen(app, Screen::Bookmarks);
            spawn_load_bookmarks(async_tx);
        }
        TuiAction::BookmarkNow => bookmark_now(app, async_tx),
        TuiAction::SpeedUp => spawn_adjust_podcast_speed(async_tx, true),
        TuiAction::SpeedDown => spawn_adjust_podcast_speed(async_tx, false),
        TuiAction::CycleEqPreset => {
            let next = app.eq_edit_base().next_preset();
            app.send_eq(async_tx, next);
        }
        TuiAction::OpenEqualizer => {
            app.eq_overlay = Some(EqOverlay::default());
            spawn_load_eq(async_tx);
        }
        TuiAction::OpenHistory => {
            switch_screen(app, Screen::History);
            app.history_loading = true;
            app.history_error = None;
            spawn_load_history(async_tx);
        }
        TuiAction::MoveDown => {
            app.move_down();
            maybe_trigger_search_page(app, async_tx);
        }
        TuiAction::MoveUp => app.move_up(),
        TuiAction::PageDown => {
            app.page_down();
            maybe_trigger_search_page(app, async_tx);
        }
        TuiAction::PageUp => app.page_up(),
        TuiAction::JumpTop => app.move_top(),
        TuiAction::JumpBottom => {
            app.move_bottom();
            maybe_trigger_search_page(app, async_tx);
        }
        TuiAction::Back => app.back(),
        TuiAction::Refresh => {
            if app.fullscreen_panel == Some(FullscreenPanel::Lyrics)
                || app.right_rail == RightRailMode::Lyrics
            {
                app.lyrics_failed_track_uri = None;
                app.lyrics_error = None;
                app.lyrics_loading = false;
                request_force_lyrics(app, async_tx);
            }
            app.request_refresh();
        }
        TuiAction::RefreshMedia => request_force_media(app, async_tx),
        TuiAction::StartSearchInput => {
            app.screen = Screen::Search;
            app.search_input_active = true;
            app.list_filter_active = false;
        }
        TuiAction::StartListFilter => {
            app.list_filter_active = true;
            app.search_input_active = false;
            app.set_active_selection(0);
        }
        TuiAction::SubmitSearch => start_search(app, async_tx),
        TuiAction::CancelInput => {
            app.search_input_active = false;
            app.list_filter_active = false;
        }
        TuiAction::PlayPause if player_space_should_play_selected(app) => {
            activate_selected(app, async_tx);
        }
        TuiAction::PlayPause => {
            command_then_refresh_transport(
                app,
                async_tx,
                // Let the daemon decide from its playback clock/local
                // transport state. The TUI view can be stale, and Space
                // should not force a Spotify GET before toggling.
                CommandKind::TogglePlayback,
            )
        }
        TuiAction::Next => command_then_refresh_transport(app, async_tx, CommandKind::Next),
        TuiAction::Previous => command_then_refresh_transport(app, async_tx, CommandKind::Previous),
        TuiAction::SeekBack => {
            let position = app.playback.progress_ms.saturating_sub(15_000);
            command_then_refresh_transport(
                app,
                async_tx,
                CommandKind::Seek {
                    position_ms: position,
                },
            );
        }
        TuiAction::SeekForward => {
            let position = app.playback.progress_ms.saturating_add(15_000);
            command_then_refresh_transport(
                app,
                async_tx,
                CommandKind::Seek {
                    position_ms: position,
                },
            );
        }
        TuiAction::VolumeUp => adjust_volume(app, async_tx, 5),
        TuiAction::VolumeDown => adjust_volume(app, async_tx, -5),
        TuiAction::ToggleShuffle => command_then_refresh_transport(
            app,
            async_tx,
            CommandKind::Shuffle {
                state: !app.playback.shuffle,
            },
        ),
        TuiAction::CycleRepeat => {
            let next = match app.playback.repeat {
                RepeatMode::Off => RepeatMode::Context,
                RepeatMode::Context => RepeatMode::Track,
                RepeatMode::Track => RepeatMode::Off,
            };
            command_then_refresh_transport(app, async_tx, CommandKind::Repeat { state: next });
        }
        TuiAction::OpenSelected => open_selected(app, async_tx),
        TuiAction::OpenSelectedArtist => open_selected_artist(app, async_tx),
        TuiAction::OpenSelectedAlbum => open_selected_album(app, async_tx),
        TuiAction::PlaySelected => activate_selected(app, async_tx),
        TuiAction::QueueSelection => queue_selection(app, async_tx),
        TuiAction::LikeSelection => like_selection(app, async_tx),
        TuiAction::RemindMe => remind_selection(app, async_tx),
        TuiAction::AddSelectionToPlaylist => add_selection_to_playlist(app, async_tx),
        TuiAction::DeleteSelectedPlaylist => delete_selected_playlist(app, async_tx),
        TuiAction::UnsaveSelection => unsave_selection(app, async_tx),
        TuiAction::ToggleMark => toggle_mark_selected(app),
        TuiAction::MarkRange => mark_range(app),
        TuiAction::ClearMarks => clear_marks(app),
        TuiAction::TogglePlayerMode => app.player_large = !app.player_large,
        TuiAction::ToggleQueueRail => toggle_right_rail(app, RightRailMode::Queue),
        TuiAction::ToggleLyricsRail => toggle_right_rail(app, RightRailMode::Lyrics),
        TuiAction::ToggleHintsRail => toggle_right_rail(app, RightRailMode::Hints),
        TuiAction::ToggleRailFullscreen => toggle_rail_fullscreen(app),
        TuiAction::UndoLastOperation => undo_last_operation(app, async_tx),
        TuiAction::ToggleViz => toggle_viz(app, async_tx),
        TuiAction::ToggleVizFullscreen => toggle_viz_fullscreen(app),
        TuiAction::OpenVizStylePicker => open_viz_style_picker(app),
        TuiAction::OpenThemePicker => request_themes(async_tx),
    }
    app.sync_selected_artwork(async_tx);
    Ok(false)
}

fn toggle_right_rail(app: &mut App, mode: RightRailMode) {
    app.right_rail = if app.right_rail == mode {
        RightRailMode::Hidden
    } else {
        mode
    };

    match app.right_rail {
        RightRailMode::Queue => app.request_refresh(),
        RightRailMode::Lyrics => app.request_lyrics_if_visible(),
        RightRailMode::Hidden | RightRailMode::Hints => {}
    }
}

fn toggle_rail_fullscreen(app: &mut App) {
    if app.fullscreen_panel.take().is_some() {
        return;
    }
    app.fullscreen_panel = match app.right_rail {
        RightRailMode::Queue => Some(FullscreenPanel::Queue),
        RightRailMode::Lyrics => Some(FullscreenPanel::Lyrics),
        RightRailMode::Hidden | RightRailMode::Hints => {
            app.toast = info_toast!("Open the queue or lyrics rail before expanding".to_string());
            None
        }
    };
}

/// Phase 17 — toggle visualizer enabled/disabled. Optimistic UI: flip the
/// local flag immediately so the layout updates this frame, then report the
/// daemon's answer. The daemon persists this to the config file, so the
/// request can fail and the optimistic flip has to be undone.
fn toggle_viz(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    app.viz_enabled = !app.viz_enabled;
    let enabled = app.viz_enabled;
    if enabled {
        app.toast = info_toast!("Visualizer enabled".to_string());
    } else {
        app.toast = info_toast!("Visualizer disabled".to_string());
        // Clear the cached frame so the next render shows silence.
        app.spectrum_bands = [0.0; 12];
        app.spectrum_peak = 0.0;
    }
    spawn_viz_commit(
        async_tx,
        spotuify_protocol::Request::SetVizEnabled { enabled },
        "set-viz-enabled",
        |result| AsyncResult::VizEnabledCommitted { result },
    );
}

/// Open (or close) the whole-terminal visualizer.
fn toggle_viz_fullscreen(app: &mut App) {
    if app.fullscreen_panel == Some(FullscreenPanel::Visualizer) {
        app.fullscreen_panel = None;
        return;
    }
    app.fullscreen_panel = Some(FullscreenPanel::Visualizer);
    if !app.viz_enabled {
        app.toast = info_toast!("Visualizer is off — press v to enable".to_string());
    }
}

/// Ask the daemon for the theme list. The picker opens when the answer
/// lands (`AsyncResult::ThemesLoaded`) so a slow themes directory can never
/// wedge the keypress that requested it.
fn request_themes(async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = match request_data(spotuify_protocol::Request::ThemesList).await {
            Ok(ResponseData::Themes { themes, .. }) => Ok(themes),
            Ok(_) => Err("unexpected response to themes-list".to_string()),
            Err(err) => Err(short_error(err)),
        };
        let _ = async_tx.send(AsyncResult::ThemesLoaded { result });
    });
}

/// Open the theme picker on the active theme. Moving the selection previews
/// a theme locally; Enter commits it through the daemon, Esc restores.
fn open_theme_picker(app: &mut App, mut themes: Vec<spotuify_core::ThemeSpec>) {
    if themes.is_empty() {
        app.toast = info_toast!("No themes available");
        return;
    }
    // The applied theme is not always pickable: delete its file and the
    // daemon keeps painting it while it drops out of the list. Show it
    // anyway, first and selected, so the picker opens on what is actually
    // on screen.
    let mut orphaned = None;
    let selected = match themes.iter().position(|theme| theme.name == app.theme.name) {
        Some(index) => index,
        None => {
            orphaned = Some(app.theme.name.clone());
            themes.insert(0, app.theme.clone());
            0
        }
    };
    app.theme_picker = Some(ThemePicker {
        themes,
        selected,
        previous: app.theme.clone(),
        filter: String::new(),
        filter_active: false,
        orphaned,
    });
}

fn handle_theme_picker_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let filtering = app.theme_picker_filtering();
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => cancel_theme_picker(app),
        (KeyCode::Char('q'), KeyModifiers::NONE) if !filtering => cancel_theme_picker(app),
        (KeyCode::Enter, _) => commit_theme_picker(app, async_tx),
        (KeyCode::Down, _) => move_theme_picker(app, 1),
        (KeyCode::Up, _) => move_theme_picker(app, -1),
        (KeyCode::Char('j'), KeyModifiers::NONE) if !filtering => move_theme_picker(app, 1),
        (KeyCode::Char('k'), KeyModifiers::NONE) if !filtering => move_theme_picker(app, -1),
        (KeyCode::Char('/'), KeyModifiers::NONE) if !filtering => {
            if let Some(picker) = app.theme_picker.as_mut() {
                picker.filter_active = true;
            }
        }
        (KeyCode::Backspace, _) if filtering => edit_theme_filter(app, None),
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) if filtering => {
            edit_theme_filter(app, Some(c));
        }
        _ => {}
    }
}

/// Close the picker and put back the theme it opened with. The daemon was
/// never told about the previews, so there is nothing to undo remotely.
fn cancel_theme_picker(app: &mut App) {
    if let Some(picker) = app.theme_picker.take() {
        app.theme = picker.previous;
    }
}

/// Push `typed` onto the filter, or pop when it is `None`, then re-preview:
/// narrowing the list changes what row 0 is.
fn edit_theme_filter(app: &mut App, typed: Option<char>) {
    if let Some(picker) = app.theme_picker.as_mut() {
        match typed {
            Some(c) => picker.filter.push(c),
            None => {
                picker.filter.pop();
            }
        }
        picker.selected = 0;
    }
    preview_selected_theme(app);
}

fn move_theme_picker(app: &mut App, delta: isize) {
    let len = app.theme_picker_rows().len();
    if len == 0 {
        return;
    }
    if let Some(picker) = app.theme_picker.as_mut() {
        picker.selected = (picker.selected as isize + delta).rem_euclid(len as isize) as usize;
    }
    preview_selected_theme(app);
}

/// Paint the highlighted theme immediately. Preview is client-local: it is
/// transient view state, so it never reaches the daemon or the config file
/// until the user commits with Enter.
fn preview_selected_theme(app: &mut App) {
    if let Some(theme) = app.selected_theme_picker_row().cloned() {
        app.theme = theme;
    }
}

fn commit_theme_picker(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let Some(theme) = app.selected_theme_picker_row().cloned() else {
        return;
    };
    // A selected row means the picker is open, so this cannot be `None`.
    let Some(picker) = app.theme_picker.take() else {
        return;
    };
    // The orphan row is only listed because it is *already* applied — its
    // file is gone, so the daemon would reject `SetTheme` for it and the
    // user would get an "unknown theme" error for pressing Enter on the
    // theme they are looking at. Keeping it is a no-op.
    if picker.orphaned.as_deref() == Some(theme.name.as_str()) {
        return;
    }
    let previous = picker.previous;
    let name = theme.name.clone();
    app.theme = theme;
    app.toast = info_toast!(format!("Theme: {name}"));
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = match request_data(spotuify_protocol::Request::SetTheme { name }).await {
            Ok(ResponseData::Ack { .. }) => Ok(()),
            Ok(_) => Err("unexpected response to set-theme".to_string()),
            Err(err) => Err(short_error(err)),
        };
        let _ = async_tx.send(AsyncResult::ThemeCommitted {
            previous: Box::new(previous),
            result,
        });
    });
}

/// Open the style picker. Moving the selection previews a style locally;
/// Enter commits it through the daemon, Esc restores what was there before.
fn open_viz_style_picker(app: &mut App) {
    let selected = app
        .viz_picker_rows()
        .iter()
        .position(|row| matches!(row, VizPickerRow::Style(style) if *style == app.viz_style))
        .unwrap_or(0);
    app.viz_style_picker = Some(VizStylePicker {
        selected,
        previous_style: app.viz_style.clone(),
        filter: String::new(),
        filter_active: false,
    });
}

fn handle_viz_style_picker_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let filtering = app.viz_style_picker_filtering();
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => cancel_viz_style_picker(app),
        (KeyCode::Char('q'), KeyModifiers::NONE) if !filtering => cancel_viz_style_picker(app),
        (KeyCode::Enter, _) => commit_viz_style_picker(app, async_tx),
        (KeyCode::Down, _) => move_viz_style_picker(app, 1),
        (KeyCode::Up, _) => move_viz_style_picker(app, -1),
        (KeyCode::Char('j'), KeyModifiers::NONE) if !filtering => move_viz_style_picker(app, 1),
        (KeyCode::Char('k'), KeyModifiers::NONE) if !filtering => move_viz_style_picker(app, -1),
        (KeyCode::Char('/'), KeyModifiers::NONE) if !filtering => {
            if let Some(picker) = app.viz_style_picker.as_mut() {
                picker.filter_active = true;
            }
        }
        (KeyCode::Backspace, _) if filtering => {
            edit_viz_style_filter(app, None);
        }
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) if filtering => {
            edit_viz_style_filter(app, Some(c));
        }
        _ => {}
    }
}

/// Close the picker and put back the style it opened with. The daemon was
/// never told about the previews, so there is nothing to undo remotely.
fn cancel_viz_style_picker(app: &mut App) {
    if let Some(picker) = app.viz_style_picker.take() {
        app.set_viz_style(&picker.previous_style);
    }
}

/// Push `typed` onto the filter, or pop when it is `None`, then re-preview:
/// narrowing the list changes what row 0 is.
fn edit_viz_style_filter(app: &mut App, typed: Option<char>) {
    if let Some(picker) = app.viz_style_picker.as_mut() {
        match typed {
            Some(c) => picker.filter.push(c),
            None => {
                picker.filter.pop();
            }
        }
        picker.selected = 0;
    }
    preview_selected_viz_style(app);
}

fn move_viz_style_picker(app: &mut App, delta: isize) {
    let len = app.viz_picker_rows().len();
    if len == 0 {
        return;
    }
    if let Some(picker) = app.viz_style_picker.as_mut() {
        picker.selected = (picker.selected as isize + delta).rem_euclid(len as isize) as usize;
    }
    preview_selected_viz_style(app);
}

/// Render the highlighted style immediately. Preview is deliberately
/// client-local: it is transient view state, so it never reaches the daemon
/// or the config file until the user commits with Enter.
fn preview_selected_viz_style(app: &mut App) {
    if let Some(VizPickerRow::Style(style)) = app.selected_viz_picker_row() {
        app.set_viz_style(style);
    }
}

/// Re-read the visualizer state from the daemon.
///
/// Used after a rejected write: the TUI applied the change optimistically and
/// now has to get back in step, and the daemon is the only thing that knows
/// what it actually holds. Also covers a toggle the daemon accepted whose
/// event this client never saw.
fn request_viz_status(async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        if let Ok(ResponseData::VizStatus { diagnostics }) =
            request_data(spotuify_protocol::Request::GetVizStatus).await
        {
            let _ = async_tx.send(AsyncResult::VizStatusRefetched {
                diagnostics: Box::new(diagnostics),
            });
        }
    });
}

/// What a failed `SetVizStyle` write should put back.
///
/// Not `app.viz_style`: that is the *preview* being committed, so rolling
/// back to it would "restore" the value the write just failed to set. The
/// picker's `previous_style` is the right target, and it also tracks a style
/// another client set while the picker was open — so a rollback lands on what
/// the daemon actually holds rather than on a value it has already moved past.
/// The theme picker has always worked this way.
fn viz_style_rollback_target(app: &App) -> String {
    app.viz_style_picker.as_ref().map_or_else(
        || app.viz_style.clone(),
        |picker| picker.previous_style.clone(),
    )
}

/// Send a viz preference the daemon persists, and hand the outcome back
/// through `async_tx`. Only the *error* is interesting — the daemon's own
/// event confirms success — but it has to reach the user, because the TUI
/// already applied the change optimistically.
fn spawn_viz_commit<F>(
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    request: spotuify_protocol::Request,
    label: &'static str,
    to_result: F,
) where
    F: FnOnce(std::result::Result<(), String>) -> AsyncResult + Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = match request_data(request).await {
            Ok(ResponseData::Ack { .. }) => Ok(()),
            Ok(_) => Err(format!("unexpected response to {label}")),
            Err(err) => Err(short_error(err)),
        };
        let _ = async_tx.send(to_result(result));
    });
}

/// Persist the picked style. The daemon's `Ack` is not the interesting
/// outcome — `ClientPreferencesChanged` confirms it — but its *error* is: the
/// TUI has already switched, so a failed write has to be undone.
fn spawn_viz_style_commit(
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    style: &'static str,
    previous: String,
) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = match request_data(spotuify_protocol::Request::SetVizStyle {
            style: style.to_string(),
        })
        .await
        {
            Ok(ResponseData::Ack { .. }) => Ok(()),
            Ok(_) => Err("unexpected response to set-viz-style".to_string()),
            Err(err) => Err(short_error(err)),
        };
        let _ = async_tx.send(AsyncResult::VizStyleCommitted { previous, result });
    });
}

fn commit_viz_style_picker(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    match app.selected_viz_picker_row() {
        Some(VizPickerRow::Style(style)) => {
            let previous = viz_style_rollback_target(app);
            app.viz_style_picker = None;
            app.set_viz_style(style);
            app.toast = info_toast!(format!("Viz style: {style}"));
            spawn_viz_style_commit(async_tx, style, previous);
        }
        Some(VizPickerRow::Source(kind)) => {
            // Committing a source must not silently keep whatever style the
            // user previewed on the way down the list: only a style row
            // commits a style.
            if let Some(picker) = app.viz_style_picker.take() {
                app.set_viz_style(&picker.previous_style);
            }
            app.viz_configured_source = kind;
            app.toast = info_toast!(format!("Viz source: {}", kind.as_str()));
            spawn_viz_commit(
                async_tx,
                spotuify_protocol::Request::SetVizSource { kind },
                "set-viz-source",
                |result| AsyncResult::VizSourceCommitted { result },
            );
        }
        None => {}
    }
}

fn undo_last_operation(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    // The simplest "safety net" UX: kick off Request::OpsUndo with no
    // operation_id, which the daemon resolves to "last reversible op".
    // Refresh on completion so the diagnostics panel reflects the new
    // undo row. We do not gate behind a confirmation modal here — P13-L
    // adds destructive-action modals across the TUI; ops undo opts into
    // that flow once it lands.
    let async_tx_inner = async_tx.clone();
    app.toast = info_toast!("Undoing last operation…".to_string());
    tokio::spawn(async move {
        let result = request_data(Request::OpsUndo {
            operation_id: None,
            dry_run: false,
            force: false,
            bulk_since_ms: None,
        })
        .await;
        let outcome = match result {
            Ok(ResponseData::OperationUndoResult {
                succeeded, errors, ..
            }) => {
                if errors.is_empty() {
                    Ok(CommandResult {
                        message: Some(format!("Undid {succeeded} op(s)")),
                        request_refresh: true,
                        ..Default::default()
                    })
                } else {
                    Err(errors.join("; "))
                }
            }
            Ok(_) => Err("unexpected undo response".to_string()),
            Err(err) => Err(short_error(err)),
        };
        let _ = async_tx_inner.send(AsyncResult::Command(Box::new(outcome)));
    });
}

fn start_search(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let query = app.search_query.clone();
    if query.trim().is_empty() {
        app.search_results.clear();
        app.search_panes.clear();
        app.is_searching = false;
        app.screen = Screen::Search;
        app.selected = 0;
        app.toast = info_toast!("Type a search query".to_string());
        app.error = None;
        return;
    }

    app.search_version = app.search_version.wrapping_add(1);
    let version = app.search_version;
    let (source, provider) = app.search_route();
    app.search_provider = provider.clone();
    app.search_source = source.clone();
    app.reconcile_search_kind_filter();
    app.search_results.clear();
    app.search_panes.clear();
    // Fresh search: auto-snap selection back on, so the first batch of
    // results lands on the preferred kind (Tracks). The user gets a new
    // chance to steer the cursor on this query.
    app.search_user_steered = false;
    // Seed all six panes as loading; daemon will clear them as pages
    // resolve. This drives the per-pane "↓ loading more…" indicator
    // for the initial 18-request fanout.
    for kind in [
        MediaKind::Track,
        MediaKind::Artist,
        MediaKind::Album,
        MediaKind::Playlist,
        MediaKind::Show,
        MediaKind::Episode,
    ] {
        let supported = app.search_kind_supported(&source, &kind);
        app.search_panes.insert(
            kind,
            SearchPaneState {
                loading: supported,
                exhausted: !supported,
                error: None,
                next_offset: 0,
                pages: std::collections::BTreeMap::new(),
            },
        );
    }
    app.is_searching = true;
    app.screen = Screen::Search;
    app.selected = 0;
    app.toast = info_toast!("Searching…".to_string());
    app.error = None;

    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        // Fire-and-mostly-forget. The streaming response arrives as
        // DaemonEvent::SearchPage events; we just need the ack here to
        // surface daemon-connection failures. Short timeout because the
        // ack returns before any Spotify work is done.
        let result: Result<(), String> = match time::timeout(
            Duration::from_secs(5),
            request_data(Request::SearchStream {
                query: query.clone(),
                scope: SearchScopeData::All,
                source,
                version,
                provider,
            }),
        )
        .await
        {
            Ok(Ok(ResponseData::SearchStarted { .. })) => Ok(()),
            Ok(Ok(_)) => Err("unexpected search response".to_string()),
            Ok(Err(err)) => Err(short_error(err)),
            Err(_) => Err("search request timed out".to_string()),
        };
        // We still reuse AsyncResult::Search to bubble up daemon-side
        // errors; the streaming events do the real work.
        let _ = async_tx.send(AsyncResult::Search {
            query,
            result: result.map(|_| Vec::new()),
        });
    });
}

/// Distance from the end of a pane at which scrolling triggers the
/// next page fetch. Three is enough headroom for the new page (10
/// items) to arrive before the user actually reaches the end at
/// normal `j` cadence.
const SEARCH_LOAD_MORE_THRESHOLD: usize = 3;

/// Called after each downward selection mutation in the search screen.
/// If the active pane's selection is within `SEARCH_LOAD_MORE_THRESHOLD`
/// of the pane's end AND the pane is neither loading nor exhausted,
/// fires the next `Request::SearchPage` for that pane.
fn maybe_trigger_search_page(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    if app.screen != Screen::Search
        || matches!(
            &app.search_source,
            spotuify_protocol::SearchSourceData::Local
        )
    {
        return;
    }
    // VISIBLE list, not `search_results`: with a sort/kind-filter
    // active the raw index points at a different item and the trigger
    // fires for the wrong pane (or not at all near the real end).
    let items = app.visible_items();
    let Some(selected_item) = items.get(app.selected) else {
        return;
    };
    let kind = selected_item.kind.clone();
    let (idx_within_pane, pane_count) = {
        let mut idx = 0usize;
        let mut count = 0usize;
        for (i, item) in items.iter().enumerate() {
            if item.kind == kind {
                if i == app.selected {
                    idx = count;
                }
                count += 1;
            }
        }
        (idx, count)
    };
    let near_end = idx_within_pane + SEARCH_LOAD_MORE_THRESHOLD >= pane_count;
    if !near_end {
        return;
    }
    let should_fire = app
        .search_panes
        .get(&kind)
        .is_some_and(|p| !p.loading && !p.exhausted);
    if should_fire {
        fetch_search_page(app, kind, async_tx);
    }
}

/// Issue a single-page fetch for `kind` at the pane's current
/// `next_offset`. Called by the scroll-trigger code when the user
/// approaches the end of a pane's loaded items.
fn fetch_search_page(
    app: &mut App,
    kind: MediaKind,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let Some(pane) = app.search_panes.get_mut(&kind) else {
        return;
    };
    if pane.loading || pane.exhausted {
        return;
    }
    pane.loading = true;
    let query = app.search_query.clone();
    let version = app.search_version;
    let offset = pane.next_offset;
    let provider = app.search_provider.clone();
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        // Fire-and-forget on success; the daemon publishes the
        // SearchPage/SearchFailed event through the subscription. If the
        // IPC request itself times out, synthesize the same terminal event
        // locally so the pane never spins forever.
        let result = time::timeout(
            Duration::from_secs(5),
            request_data(Request::SearchPage {
                query: query.clone(),
                kind: kind.clone(),
                offset,
                version,
                provider: provider.clone(),
            }),
        )
        .await;
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                let _ = async_tx.send(AsyncResult::DaemonEvent(DaemonEvent::SearchFailed {
                    query,
                    version,
                    kind: Some(kind),
                    offset: Some(offset),
                    message: short_error(err),
                    provider: provider.clone(),
                }));
            }
            Err(_) => {
                let _ = async_tx.send(AsyncResult::DaemonEvent(DaemonEvent::SearchFailed {
                    query,
                    version,
                    kind: Some(kind),
                    offset: Some(offset),
                    message: "search-page IPC request timed out after 5s".to_string(),
                    provider,
                }));
            }
        }
    });
}

fn activate_selected(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    match app.screen {
        Screen::Playlists if app.selected_playlist_id.is_none() => {
            if app.playlist_selected == 0 {
                if let Some(item) = app.liked_songs_items().into_iter().next() {
                    requests_then_refresh(
                        app,
                        async_tx,
                        vec![Request::PlaybackCommand {
                            command: PlaybackCommand::PlayUri {
                                uri: item.uri,
                                context_uri: Some(LIKED_SONGS_CONTEXT.to_string()),
                            },
                        }],
                        "Playing Liked Songs".to_string(),
                    );
                }
            } else if let Some((playlist_id, playlist_name)) = app.selected_playlist_target() {
                let uri = match app.playlist_resource_uri(&playlist_id) {
                    Ok(uri) => uri,
                    Err(err) => {
                        app.toast = error_toast!(format!("Invalid playlist reference: {err}"));
                        return;
                    }
                };
                command_then_refresh(app, async_tx, CommandKind::PlayUri { uri, context: None });
                app.toast = info_toast!(format!("Playing playlist {playlist_name}"));
            }
        }
        Screen::Playlists if app.selected_playlist_id.is_some() => {
            let Some(item) = app.selected_item() else {
                return;
            };
            if !app.is_liked_songs_open() {
                if let Some((playlist_id, _)) = app.selected_playlist_target() {
                    if let Err(error) = app.playlist_resource_uri(&playlist_id) {
                        app.toast = error_toast!(format!("Invalid playlist reference: {error}"));
                        return;
                    }
                }
            }
            let requests = app.requests_for_action(TuiAction::PlaySelected);
            requests_then_refresh(app, async_tx, requests, format!("Playing {}", item.name));
        }
        _ => {
            if let Some(item) = app.selected_item() {
                // Enter on an Artist row opens the artist view:
                // their albums on the left, tracks of the selected
                // album on the right. Playback only fires when the
                // user picks a specific album or track from inside
                // the view.
                if matches!(item.kind, MediaKind::Artist) {
                    open_artist_view(app, async_tx, item, None);
                    return;
                }
                let item_name = item.name.clone();
                let toast = if app.screen == Screen::Player {
                    format!("Starting {item_name}")
                } else {
                    format!("Playing {item_name} (queue replaced · e to enqueue next time)")
                };
                command_then_refresh(app, async_tx, CommandKind::PlayItem { item });
                app.toast = info_toast!(toast);
            }
        }
    }
}

/// Navigate from the selected item to its primary artist (the TUI mirror of the
/// macOS click-through). An artist row opens itself; anything else uses its
/// first artist ref.
fn open_selected_artist(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let Some(item) = app.selected_item() else {
        return;
    };
    if matches!(item.kind, MediaKind::Artist) {
        open_artist_view(app, async_tx, item, None);
        return;
    }
    match item.artists.first() {
        Some(artist) if !artist.uri.is_empty() => {
            let synthetic = MediaItem {
                uri: artist.uri.clone(),
                name: artist.name.clone(),
                kind: MediaKind::Artist,
                ..Default::default()
            };
            open_artist_view(app, async_tx, synthetic, None);
        }
        _ => app.toast = info_toast!("No artist link for this item".to_string()),
    }
}

/// Navigate from the selected track/album to its album. The TUI has no
/// standalone album page, so this opens the artist view focused on that album
/// (its discography includes appears-on, so the album is present).
fn open_selected_album(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let Some(item) = app.selected_item() else {
        return;
    };
    let (album_uri, artist) = match item.kind {
        MediaKind::Album => (Some(item.uri.clone()), item.artists.first().cloned()),
        _ => (item.album_uri.clone(), item.artists.first().cloned()),
    };
    match (album_uri, artist) {
        (Some(album_uri), Some(artist)) if !album_uri.is_empty() && !artist.uri.is_empty() => {
            let synthetic = MediaItem {
                uri: artist.uri.clone(),
                name: artist.name.clone(),
                kind: MediaKind::Artist,
                ..Default::default()
            };
            open_artist_view(app, async_tx, synthetic, Some(album_uri));
        }
        _ => app.toast = info_toast!("No album link for this item".to_string()),
    }
}

fn open_artist_view(
    app: &mut App,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    artist: MediaItem,
    focus_album: Option<String>,
) {
    let supports_top_tracks = app.supports_artist_top_tracks(&artist.uri);
    app.artist_view = Some(ArtistViewState {
        artist_uri: artist.uri.clone(),
        artist_name: artist.name.clone(),
        albums: Vec::new(),
        album_selected: 0,
        album_tracks: Vec::new(),
        track_selected: 0,
        // Jump straight to the Tracks pane when navigating to a specific album.
        focus: if focus_album.is_some() {
            ArtistViewSide::Tracks
        } else {
            ArtistViewSide::Albums
        },
        loading_albums: true,
        loading_tracks: false,
        error: None,
        library_only: false,
        is_followed: artist.in_library,
        pending_album_uri: focus_album,
        top_tracks: Vec::new(),
        top_selected: 0,
        top_tracks_state: if supports_top_tracks {
            TopTracksState::Loading
        } else {
            TopTracksState::Unsupported
        },
    });
    if supports_top_tracks {
        let async_tx = async_tx.clone();
        let artist_uri = artist.uri.clone();
        tokio::spawn(async move {
            let result = request_data(Request::ArtistTopTracks {
                artist: artist_uri.clone(),
            })
            .await;
            let _ = async_tx.send(AsyncResult::ArtistTopTracks {
                artist_uri,
                result: match result {
                    Ok(ResponseData::MediaItems { items }) => Ok(items),
                    Ok(_) => Err("unexpected artist top tracks response".to_string()),
                    Err(err) => Err(short_error(err)),
                },
            });
        });
    }
    let async_tx = async_tx.clone();
    let artist_uri = artist.uri;
    tokio::spawn(async move {
        let result = request_data(Request::ArtistAlbums {
            artist: artist_uri.clone(),
        })
        .await;
        let _ = async_tx.send(AsyncResult::ArtistAlbums {
            artist_uri,
            result: match result {
                Ok(ResponseData::MediaItems { items }) => Ok(items),
                Ok(_) => Err("unexpected artist albums response".to_string()),
                Err(err) => Err(short_error(err)),
            },
        });
    });
}

fn load_album_tracks(
    app: &mut App,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    album_uri: String,
) {
    if let Some(view) = app.artist_view.as_mut() {
        view.loading_tracks = true;
        view.album_tracks.clear();
        view.track_selected = 0;
    }
    let async_tx = async_tx.clone();
    let lookup_uri = album_uri.clone();
    tokio::spawn(async move {
        let result = request_data(Request::AlbumTracks {
            album: album_uri.clone(),
        })
        .await;
        let _ = async_tx.send(AsyncResult::AlbumTracks {
            album_uri: lookup_uri,
            result: match result {
                Ok(ResponseData::MediaItems { items }) => Ok(items),
                Ok(_) => Err("unexpected album tracks response".to_string()),
                Err(err) => Err(short_error(err)),
            },
        });
    });
}

fn open_selected(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    match app.screen {
        Screen::Playlists => open_playlist(app, async_tx),
        Screen::Podcasts => open_podcast_show(app, async_tx),
        _ => {}
    }
}

fn open_playlist(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    if app.playlist_selected == 0 {
        app.clear_playlist_occurrence_marks();
        app.selected_playlist_id = Some(LIKED_SONGS_PLAYLIST_ID.to_string());
        app.selected_playlist_name = Some("Liked Songs".to_string());
        app.selected = 0;
        app.list_filter_query.clear();
        return;
    }
    let Some(playlist) = app.selected_playlist() else {
        return;
    };
    if !begin_action(app) {
        return;
    }

    spawn_playlist_tracks_request(
        async_tx.clone(),
        playlist.id,
        playlist.name,
        playlist.tracks_total,
    );
}

fn open_podcast_show(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let Some(show) = app
        .selected_item()
        .filter(|item| item.kind == MediaKind::Show)
    else {
        return;
    };
    if !begin_action(app) {
        return;
    }
    app.selected_podcast_show_uri = Some(show.uri.clone());
    app.selected_podcast_show_name = Some(show.name.clone());
    app.podcast_episodes.clear();
    app.podcasts_loading = true;
    app.podcasts_error = None;
    app.selected = 0;

    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = match time::timeout(
            TUI_COMMAND_TIMEOUT,
            request_data(Request::ShowEpisodes {
                show: show.uri.clone(),
                limit: 50,
                offset: 0,
            }),
        )
        .await
        {
            Ok(Ok(ResponseData::MediaItems { items })) => Ok(items),
            Ok(Ok(_)) => Err("unexpected show episodes response".to_string()),
            Ok(Err(err)) => Err(short_error(err)),
            Err(_) => Err(format!(
                "show episodes load timed out after {}s",
                TUI_COMMAND_TIMEOUT.as_secs()
            )),
        };
        let _ = async_tx.send(AsyncResult::PodcastEpisodes {
            show_uri: show.uri,
            show_name: show.name,
            result,
        });
    });
}

fn spawn_playlist_tracks_request(
    async_tx: mpsc::UnboundedSender<AsyncResult>,
    playlist_id: String,
    playlist_name: String,
    expected_total: u64,
) {
    let async_tx = async_tx;
    tokio::spawn(async move {
        let result = match time::timeout(
            TUI_PLAYLIST_TIMEOUT,
            request_data(Request::PlaylistTracks {
                playlist: playlist_id.clone(),
                wait: false,
                provider: None,
            }),
        )
        .await
        {
            Ok(Ok(ResponseData::MediaItems { items })) => Ok(items),
            Ok(Ok(_)) => Err("unexpected playlist response".to_string()),
            Ok(Err(err)) => Err(short_error(err)),
            Err(_) => Err(format!(
                "playlist load timed out after {}s",
                TUI_PLAYLIST_TIMEOUT.as_secs()
            )),
        };
        let _ = async_tx.send(AsyncResult::PlaylistTracks {
            playlist_id,
            playlist_name,
            expected_total,
            result,
        });
    });
}

fn queue_selection(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    if app.screen == Screen::Playlists
        && app.selected_playlist_id.is_none()
        && app.playlist_selected > 0
    {
        if let Some(playlist) = app.selected_playlist() {
            if let Err(err) = app.playlist_resource_uri(&playlist.id) {
                app.toast = error_toast!(format!("Invalid playlist reference: {err}"));
                return;
            }
        }
    }
    let requests = app.requests_for_action(TuiAction::QueueSelection);
    if requests.is_empty() {
        if let Some(item) = app.playback.item.clone() {
            command_then_refresh(app, async_tx, CommandKind::QueueItem { item });
        }
        return;
    }
    let count = requests.len();
    requests_then_refresh(app, async_tx, requests, format!("Queued {count} item(s)"));
}

fn open_device_picker(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    app.list_filter_active = false;
    app.list_filter_query.clear();
    if app.devices.is_empty() {
        spawn_device_picker_refresh(async_tx.clone());
        app.toast = info_toast!("Loading devices…".to_string());
    }
    let devices = app.filtered_devices();
    let active_idx = devices.iter().position(|d| d.is_active);
    let playback_idx = app.playback.device.as_ref().and_then(|current| {
        devices
            .iter()
            .position(|d| d.id.is_some() && d.id == current.id)
    });
    let selected = active_idx.or(playback_idx).unwrap_or(0);
    app.device_picker = Some(DevicePickerModal { selected });
}

fn spawn_device_picker_refresh(async_tx: mpsc::UnboundedSender<AsyncResult>) {
    tokio::spawn(async move {
        let result =
            match time::timeout(TUI_COMMAND_TIMEOUT, request_data(Request::DevicesList)).await {
                Ok(Ok(ResponseData::Devices { devices })) => Ok(devices),
                Ok(Ok(_)) => Err("unexpected devices response".to_string()),
                Ok(Err(error)) => Err(short_error(error)),
                Err(_) => Err(format!(
                    "device refresh timed out after {}s",
                    TUI_COMMAND_TIMEOUT.as_secs()
                )),
            };
        let _ = async_tx.send(AsyncResult::DevicesFetched { result });
    });
}

fn transfer_device_picker_selection(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let Some(picker) = app.device_picker.as_ref() else {
        return;
    };
    let Some(device) = app.filtered_devices().get(picker.selected).cloned() else {
        return;
    };
    app.device_picker = None;
    app.list_filter_query.clear();
    if device.id.is_none() {
        app.error = Some("Selected device has no transferable id".to_string());
        return;
    }
    command_then_refresh(
        app,
        async_tx,
        CommandKind::Transfer {
            device,
            play: app.playback.is_playing,
        },
    );
}

fn adjust_device_picker_volume(
    app: &mut App,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    delta: i16,
) {
    let Some(picker) = app.device_picker.as_ref() else {
        return;
    };
    let Some(device) = app.filtered_devices().get(picker.selected).cloned() else {
        return;
    };
    if device.is_restricted {
        app.toast = error_toast!("Restricted devices cannot be controlled".to_string());
        return;
    }
    if !device.supports_volume {
        app.toast = info_toast!(format!("{} has fixed volume", device.name));
        return;
    }
    let volume = (device.volume_percent.unwrap_or(50) as i16 + delta).clamp(0, 100) as u8;
    let mut requests = Vec::with_capacity(2);
    if !device.is_active {
        let Some(device_id) = device.id.clone() else {
            app.toast = error_toast!("Selected device has no transferable id".to_string());
            return;
        };
        requests.push(Request::DeviceTransfer { device: device_id });
    }
    requests.push(Request::PlaybackCommand {
        command: PlaybackCommand::Volume {
            volume_percent: volume,
        },
    });
    requests_then_refresh(
        app,
        async_tx,
        requests,
        format!("{} volume {volume}%", device.name),
    );
}

/// Contextual key handling for the Notifications screen. Returns true if the
/// key was consumed as an action; false lets nav/global keys through. The
/// combined list is `[inbox notifications…, scheduled reminders…]`.
fn handle_notifications_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) -> bool {
    let n_count = app.notifications.len();
    if app.selected < n_count {
        let notification = app.notifications[app.selected].clone();
        let act = |action, snooze_until_ms| Request::NotificationAct {
            id: notification.id.clone(),
            action,
            snooze_until_ms,
        };
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => {
                requests_then_refresh(
                    app,
                    async_tx,
                    vec![act(NotificationAction::Play, None)],
                    format!("Playing {}", notification.name),
                );
                true
            }
            (KeyCode::Char('s'), KeyModifiers::NONE) => {
                let until = chrono::Local::now().timestamp_millis() + 3_600_000;
                requests_then_refresh(
                    app,
                    async_tx,
                    vec![act(NotificationAction::Snooze, Some(until))],
                    "Snoozed 1h".to_string(),
                );
                true
            }
            (KeyCode::Char('d'), KeyModifiers::NONE) => {
                requests_then_refresh(
                    app,
                    async_tx,
                    vec![act(NotificationAction::Dismiss, None)],
                    "Dismissed reminder".to_string(),
                );
                true
            }
            _ => false,
        }
    } else if let Some(reminder) = app.reminders.get(app.selected - n_count).cloned() {
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => {
                requests_then_refresh(
                    app,
                    async_tx,
                    vec![Request::PlaybackCommand {
                        command: PlaybackCommand::PlayUri {
                            uri: reminder.media_uri.clone(),
                            context_uri: None,
                        },
                    }],
                    format!("Playing {}", reminder.name),
                );
                true
            }
            (KeyCode::Char('x'), KeyModifiers::NONE) | (KeyCode::Char('c'), KeyModifiers::NONE) => {
                requests_then_refresh(
                    app,
                    async_tx,
                    vec![Request::ReminderCancel { id: reminder.id }],
                    "Reminder cancelled".to_string(),
                );
                true
            }
            _ => false,
        }
    } else {
        false
    }
}

fn remind_selection(app: &mut App, _async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let uris = app.selected_target_uris();
    if uris.is_empty() {
        app.toast = info_toast!("Select a track to set a reminder".to_string());
        return;
    }
    let label = app
        .selected_item()
        .map(|item| item.name)
        .unwrap_or_else(|| format!("{} item(s)", uris.len()));
    app.reminder_picker = Some(ReminderPickerModal {
        uris,
        label,
        preset: 2, // default: Tomorrow 9am
        recurrence: Recurrence::None,
        custom: "+3d".to_string(),
    });
}

fn cycle_recurrence(recurrence: Recurrence) -> Recurrence {
    match recurrence {
        Recurrence::None => Recurrence::Daily,
        Recurrence::Daily => Recurrence::Weekly,
        Recurrence::Weekly => Recurrence::Monthly,
        Recurrence::Monthly => Recurrence::None,
    }
}

/// Parse a bare offset like `+3d` / `2w` / `6h` into milliseconds.
fn parse_offset_ms(input: &str) -> Option<i64> {
    let s = input.trim().trim_start_matches('+');
    if s.len() < 2 {
        return None;
    }
    let (num, unit) = s.split_at(s.len() - 1);
    let n: i64 = num.trim().parse().ok()?;
    let mult = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        _ => return None,
    };
    Some(n * mult)
}

/// Resolve a preset index (+ custom offset text) to an absolute epoch (ms) in
/// the local timezone. Returns None for an unparseable custom offset.
fn resolve_reminder_preset(index: usize, custom: &str) -> Option<i64> {
    use chrono::{Datelike, Duration as ChronoDuration, Local, TimeZone};
    let now = Local::now();
    let at_hour = |hour: u32, day: chrono::DateTime<Local>| -> Option<chrono::DateTime<Local>> {
        let naive = day.date_naive().and_hms_opt(hour, 0, 0)?;
        Local.from_local_datetime(&naive).single()
    };
    let ms = match index {
        0 => (now + ChronoDuration::hours(1)).timestamp_millis(),
        1 => {
            let today = at_hour(19, now)?;
            let chosen = if today > now {
                today
            } else {
                at_hour(19, now + ChronoDuration::days(1))?
            };
            chosen.timestamp_millis()
        }
        2 => at_hour(9, now + ChronoDuration::days(1))?.timestamp_millis(),
        3 => {
            // Next Saturday 10am (Mon=0…Sat=5…Sun=6).
            let weekday = now.weekday().num_days_from_monday() as i64;
            let days = (5 - weekday).rem_euclid(7);
            let mut sat = at_hour(10, now + ChronoDuration::days(days))?;
            if sat <= now {
                sat = at_hour(10, now + ChronoDuration::days(days + 7))?;
            }
            sat.timestamp_millis()
        }
        4 => {
            // Next Monday 9am (always at least next week).
            let weekday = now.weekday().num_days_from_monday() as i64;
            let days = if weekday == 0 { 7 } else { 7 - weekday };
            at_hour(9, now + ChronoDuration::days(days))?.timestamp_millis()
        }
        _ => now.timestamp_millis() + parse_offset_ms(custom)?,
    };
    Some(ms)
}

fn handle_reminder_picker_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let custom_idx = REMINDER_PRESETS.len() - 1;
    let Some(picker) = app.reminder_picker.as_mut() else {
        return;
    };
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => {
            app.reminder_picker = None;
            app.toast = info_toast!("Canceled reminder".to_string());
        }
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            picker.preset = (picker.preset + 1) % REMINDER_PRESETS.len();
        }
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
            picker.preset = (picker.preset + REMINDER_PRESETS.len() - 1) % REMINDER_PRESETS.len();
        }
        (KeyCode::Tab, _) => picker.recurrence = cycle_recurrence(picker.recurrence),
        (KeyCode::Backspace, _) if picker.preset == custom_idx => {
            picker.custom.pop();
        }
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT)
            if picker.preset == custom_idx && !c.is_control() =>
        {
            picker.custom.push(c);
        }
        (KeyCode::Enter, _) => match resolve_reminder_preset(picker.preset, &picker.custom) {
            Some(anchor_at_ms) => {
                let recurrence = picker.recurrence;
                let uris = picker.uris.clone();
                let count = uris.len();
                app.reminder_picker = None;
                let requests = uris
                    .into_iter()
                    .map(|uri| Request::ReminderCreate {
                        media_uri: uri,
                        anchor_at_ms,
                        recurrence,
                        tz: "UTC".to_string(),
                        message: None,
                    })
                    .collect();
                requests_then_refresh(
                    app,
                    async_tx,
                    requests,
                    format!("Reminder set for {count} item(s)"),
                );
            }
            None => {
                app.toast = error_toast!("Bad custom offset — try +3d, +2w, +6h");
            }
        },
        _ => {}
    }
}

fn like_selection(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let requests = app.requests_for_action(TuiAction::LikeSelection);
    if requests.is_empty() {
        if let Some(item) = app.playback.item.clone() {
            command_then_refresh(app, async_tx, CommandKind::SaveItem { item });
        }
        return;
    }
    let count = requests.len();
    requests_then_refresh(app, async_tx, requests, format!("Liked {count} item(s)"));
}

fn delete_selected_playlist(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let requests = app.requests_for_action(TuiAction::DeleteSelectedPlaylist);
    if requests.is_empty() {
        return;
    }
    requests_then_refresh(app, async_tx, requests, "Removed playlist".to_string());
}

fn unsave_selection(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let requests = app.requests_for_action(TuiAction::UnsaveSelection);
    if requests.is_empty() {
        return;
    }
    let count = requests.len();
    requests_then_refresh(app, async_tx, requests, format!("Unsaved {count} track(s)"));
}

/// Build the confirm modal for the destructive action available on the
/// current screen: remove-playlist (Playlists) or bulk-unsave (Library).
/// `None` when there's nothing to act on, so the `D` key falls through.
fn delete_confirm_for_screen(app: &App) -> Option<ConfirmModal> {
    match app.screen {
        Screen::Playlists if app.is_liked_songs_open() => {
            let count = app.selected_target_uris().len();
            (count > 0).then(|| ConfirmModal {
                title: "Unsave tracks".to_string(),
                body: format!(
                    "Remove {count} track(s) from Liked Songs? Undo with `spotuify ops undo`."
                ),
                on_confirm: ConfirmAction::Tui(TuiAction::UnsaveSelection),
            })
        }
        Screen::Playlists if app.selected_playlist_id.is_none() && app.playlist_selected == 0 => {
            None
        }
        Screen::Playlists if app.is_normal_playlist_open() => {
            let playlist = app.selected_playlist_id.clone()?;
            let playlist_uri = app.playlist_resource_uri(&playlist).ok()?;
            if !app.provider_allows_resource(Some(&playlist_uri), |caps| caps.playlists.remove) {
                return None;
            }
            let undo_hint = if app
                .provider_allows_resource(Some(&playlist_uri), |caps| caps.playlists.version_tokens)
            {
                "Undo with `spotuify ops undo`."
            } else {
                "This removal cannot be undone."
            };
            let playlist_name = app.selected_playlist_name.clone()?;
            let items = app.selected_playlist_occurrence_refs()?;
            let count = items
                .iter()
                .map(|item| item.positions().len())
                .sum::<usize>();
            if count == 0 {
                return None;
            }
            let hidden_count = app.hidden_marked_playlist_occurrence_count();
            let hidden_hint = match hidden_count {
                0 => String::new(),
                1 => " 1 marked track is hidden by the current filter.".to_string(),
                count => {
                    format!(" {count} marked tracks are hidden by the current filter.")
                }
            };
            Some(ConfirmModal {
                title: format!(
                    "Remove {count} {} from {playlist_name}?",
                    if count == 1 { "track" } else { "tracks" }
                ),
                body: format!(
                    "Remove {count} selected {} from \"{playlist_name}\"?{hidden_hint} {undo_hint}",
                    if count == 1 { "track" } else { "tracks" },
                ),
                on_confirm: ConfirmAction::PlaylistRemoveOccurrences {
                    playlist,
                    items,
                    message: format!(
                        "Removed {count} {} from {playlist_name}",
                        if count == 1 { "track" } else { "tracks" }
                    ),
                },
            })
        }
        Screen::Playlists => {
            let (_, name) = app.selected_playlist_target()?;
            Some(ConfirmModal {
                title: "Remove playlist".to_string(),
                body: format!(
                    "This will remove \"{name}\" from your library by unfollowing it. This cannot be undone."
                ),
                on_confirm: ConfirmAction::Tui(TuiAction::DeleteSelectedPlaylist),
            })
        }
        Screen::Library => {
            let count = app.selected_target_uris().len();
            (count > 0).then(|| ConfirmModal {
                title: "Unsave tracks".to_string(),
                body: format!(
                    "Remove {count} track(s) from Liked Songs? Undo with `spotuify ops undo`."
                ),
                on_confirm: ConfirmAction::Tui(TuiAction::UnsaveSelection),
            })
        }
        _ => None,
    }
}

fn add_selection_to_playlist(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let uris = app.playlist_add_target_uris();
    if uris.is_empty() {
        app.error =
            Some("Select an item or start playback before adding to a playlist".to_string());
        return;
    }

    open_playlist_picker(app, uris);
    let _ = async_tx;
}

fn open_playlist_picker(app: &mut App, uris: Vec<String>) {
    if app.playlists.is_empty() {
        app.request_refresh();
        app.toast = info_toast!("Loading playlists...".to_string());
    } else {
        app.toast = info_toast!(format!("Select playlist(s) for {} item(s)", uris.len()));
    }
    app.playlist_picker = Some(PlaylistPickerModal {
        uris,
        selected: app.playlist_selected,
        selected_playlist_ids: HashSet::new(),
    });
}

fn playlist_picker_requests(app: &App) -> Vec<Request> {
    let Some(picker) = &app.playlist_picker else {
        return Vec::new();
    };
    let playlists = app.filtered_playlists();
    let selected_ids = if picker.selected_playlist_ids.is_empty() {
        playlists
            .get(picker.selected)
            .map(|playlist| HashSet::from([playlist.id.clone()]))
            .unwrap_or_default()
    } else {
        picker.selected_playlist_ids.clone()
    };
    playlists
        .into_iter()
        .filter(|playlist| selected_ids.contains(&playlist.id))
        .map(|playlist| Request::PlaylistAddItems {
            playlist: playlist.id,
            uris: picker.uris.clone(),
            provider: None,
        })
        .collect()
}

fn toggle_mark_selected(app: &mut App) {
    if app.is_normal_playlist_open() {
        let Some((position, item)) = app
            .visible_playlist_occurrences()
            .get(app.selected)
            .cloned()
        else {
            app.toast = info_toast!("Nothing to mark in this view".to_string());
            return;
        };
        let playlist_id = app.selected_playlist_id.clone();
        if app.playlist_marks_playlist_id != playlist_id {
            app.playlist_marked_positions.clear();
            app.playlist_marks_playlist_id = playlist_id;
        }
        if !app.playlist_marked_positions.insert(position) {
            app.playlist_marked_positions.remove(&position);
            app.toast = info_toast!(format!("Unmarked {}", item.name));
        } else {
            app.mark_anchor = Some(app.active_selection());
            app.toast = info_toast!(format!("Marked {}", item.name));
        }
        return;
    }
    let Some(item) = app.selected_item() else {
        app.toast = info_toast!("Nothing to mark in this view".to_string());
        return;
    };
    if app.marked_uris.contains(&item.uri) {
        app.marked_uris.remove(&item.uri);
        app.toast = info_toast!(format!("Unmarked {}", item.name));
    } else {
        app.marked_uris.insert(item.uri.clone());
        app.mark_anchor = Some(app.active_selection());
        app.toast = info_toast!(format!("Marked {}", item.name));
    }
}

fn mark_range(app: &mut App) {
    if app.is_normal_playlist_open() {
        let occurrences = app.visible_playlist_occurrences();
        if occurrences.is_empty() {
            return;
        }
        let current = app.active_selection().min(occurrences.len() - 1);
        let anchor = app
            .mark_anchor
            .unwrap_or(current)
            .min(occurrences.len() - 1);
        let (start, end) = if anchor <= current {
            (anchor, current)
        } else {
            (current, anchor)
        };
        let playlist_id = app.selected_playlist_id.clone();
        if app.playlist_marks_playlist_id != playlist_id {
            app.playlist_marked_positions.clear();
            app.playlist_marks_playlist_id = playlist_id;
        }
        app.playlist_marked_positions.extend(
            occurrences[start..=end]
                .iter()
                .map(|(position, _)| position),
        );
        app.toast = info_toast!(format!("Marked {} item(s)", end + 1 - start));
        return;
    }
    let items = app.visible_items();
    if items.is_empty() {
        return;
    }
    let current = app.active_selection().min(items.len() - 1);
    let anchor = app.mark_anchor.unwrap_or(current).min(items.len() - 1);
    let (start, end) = if anchor <= current {
        (anchor, current)
    } else {
        (current, anchor)
    };
    for item in &items[start..=end] {
        app.marked_uris.insert(item.uri.clone());
    }
    app.toast = info_toast!(format!("Marked {} item(s)", end + 1 - start));
}

fn clear_marks(app: &mut App) {
    let count = app.selected_count();
    app.marked_uris.clear();
    app.clear_playlist_occurrence_marks();
    app.toast = info_toast!(format!("Cleared {count} marked item(s)"));
}

fn player_space_should_play_selected(app: &App) -> bool {
    if app.playback.is_playing || playback_can_resume_current(&app.playback) {
        return false;
    }

    match app.screen {
        Screen::Player | Screen::Search | Screen::Library | Screen::Podcasts => {
            app.selected_item().is_some()
        }
        Screen::Playlists if app.selected_playlist_id.is_none() => {
            if app.playlist_selected == 0 {
                !app.liked_songs_items().is_empty()
            } else {
                app.selected_playlist().is_some()
            }
        }
        Screen::Playlists => app.selected_item().is_some(),
        _ => false,
    }
}

fn playback_can_resume_current(playback: &spotuify_core::Playback) -> bool {
    let Some(item) = playback.item.as_ref() else {
        return false;
    };
    item.duration_ms == 0 || playback.progress_ms.saturating_add(750) < item.duration_ms
}

fn command_then_refresh(
    app: &mut App,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    command: CommandKind,
) {
    if !begin_action(app) {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = match time::timeout(TUI_COMMAND_TIMEOUT, execute_command(command)).await {
            Ok(result) => result.map_err(short_error),
            Err(_) => Err(format!(
                "Provider command timed out after {}s",
                TUI_COMMAND_TIMEOUT.as_secs()
            )),
        };
        let _ = async_tx.send(AsyncResult::Command(Box::new(result)));
    });
}

/// Transport-fast lane: bypass the `action_in_flight` gate. Pressing
/// Space (Toggle), Next, Previous, Seek, Volume, Shuffle, Repeat
/// should NEVER drop a keypress with a "Still working..." toast — the
/// daemon serialises transport via its `transport_mutation_lock` and
/// emits an optimistic `PlaybackChanged` before the Spotify call
/// returns, so the user always sees their keypress reflected at the
/// next render tick. Heavy mutations (PlayItem/QueueAdd/playlist
/// edits/library saves) keep the gated `command_then_refresh` path
/// where the toast genuinely helps signal in-flight work.
fn command_then_refresh_transport(
    _app: &mut App,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    command: CommandKind,
) {
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = match time::timeout(TUI_COMMAND_TIMEOUT, execute_command(command)).await {
            Ok(result) => result.map_err(short_error),
            Err(_) => Err(format!(
                "Provider command timed out after {}s",
                TUI_COMMAND_TIMEOUT.as_secs()
            )),
        };
        let _ = async_tx.send(AsyncResult::Command(Box::new(result)));
    });
}

/// Fetch reminder schedules + inbox notifications and deliver them via
/// `AsyncResult::RemindersLoaded`. Fire-and-forget; failures yield empty lists.
fn spawn_load_history(async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    // See `spawn_load_reminders`: tests apply paths without a Tokio runtime.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result = request_data(Request::ListenSessions { limit: 50 }).await;
        let _ = async_tx.send(AsyncResult::ListenHistory {
            result: match result {
                Ok(ResponseData::ListenSessions { sessions }) => Ok(sessions),
                Ok(_) => Err("unexpected listen-sessions response".to_string()),
                Err(err) => Err(short_error(err)),
            },
        });
    });
}

fn spawn_load_bookmarks(async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    // See `spawn_load_reminders`: tests apply paths without a Tokio runtime.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let bookmarks = match request_data(Request::BookmarksList { media_uri: None }).await {
            Ok(ResponseData::Bookmarks { bookmarks }) => bookmarks,
            _ => Vec::new(),
        };
        let _ = async_tx.send(AsyncResult::BookmarksLoaded { bookmarks });
    });
}

/// Step the persisted podcast speed one notch. Two round trips (read the
/// setting, write the new one) because the snapshot only carries the
/// *effective* rate, which is 1.0 whenever music is playing.
fn spawn_adjust_podcast_speed(async_tx: &mpsc::UnboundedSender<AsyncResult>, faster: bool) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let outcome = async {
            let current = match request_data(Request::PlaybackSpeedGet).await? {
                ResponseData::PlaybackSpeed { speed, .. } => speed,
                _ => anyhow::bail!("unexpected playback-speed response"),
            };
            let next = if faster {
                current.faster()
            } else {
                current.slower()
            };
            match request_data(Request::PlaybackSpeedSet { speed: next }).await? {
                ResponseData::PlaybackSpeed { speed, applied, .. } => Ok((speed, applied)),
                _ => anyhow::bail!("unexpected playback-speed response"),
            }
        }
        .await;
        let notice = match outcome {
            Ok((speed, true)) => AsyncResult::Notice {
                message: format!("Podcast speed {speed}"),
                is_error: false,
            },
            Ok((speed, false)) => AsyncResult::Notice {
                message: format!("Podcast speed {speed} (applies on the spotuify device)"),
                is_error: false,
            },
            Err(err) => AsyncResult::Notice {
                message: format!("Speed change failed: {}", short_error(err)),
                is_error: true,
            },
        };
        let _ = async_tx.send(notice);
    });
}

impl App {
    /// Curve the next edit builds on: whatever we last sent if it has not
    /// been confirmed yet, otherwise the daemon's.
    fn eq_edit_base(&self) -> EqSettings {
        self.eq_pending.clone().unwrap_or_else(|| self.eq.clone())
    }

    /// Send a curve and remember it as the base for the next keystroke.
    fn send_eq(&mut self, async_tx: &mpsc::UnboundedSender<AsyncResult>, settings: EqSettings) {
        self.eq_pending = Some(settings.clone());
        spawn_set_eq(async_tx, settings);
    }

    /// Nudge one band by `delta` dB, clamped to the supported range.
    fn step_eq_band(
        &mut self,
        async_tx: &mpsc::UnboundedSender<AsyncResult>,
        band: usize,
        delta: f64,
    ) {
        let base = self.eq_edit_base();
        let next = (base.bands_db()[band] + delta).clamp(-12.0, 12.0) as f32;
        self.send_eq(async_tx, base.with_band(band, next));
    }
}

/// Read the daemon's EQ curve. Cheap (no provider call), so the TUI pulls
/// it on connect and whenever the editor opens rather than guessing.
fn spawn_load_eq(async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        if let Ok(ResponseData::Eq {
            settings,
            applied,
            limiting_db,
        }) = request_data(Request::EqGet).await
        {
            let _ = async_tx.send(AsyncResult::EqLoaded {
                settings,
                applied,
                limiting: limiting_db,
            });
        }
    });
}

/// Push a curve to the daemon. The authoritative `EqChanged` event updates
/// `app.eq`; this only reports the outcome.
fn spawn_set_eq(async_tx: &mpsc::UnboundedSender<AsyncResult>, settings: EqSettings) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let request = match settings.preset() {
            Some(preset) => Request::EqSet {
                preset: Some(preset.to_string()),
                bands: None,
            },
            None => Request::EqSet {
                preset: None,
                bands: Some(settings.bands()),
            },
        };
        let notice = match request_data(request).await {
            Ok(ResponseData::Eq {
                settings,
                applied,
                limiting_db,
            }) => {
                let message = if applied {
                    format!("EQ {settings}")
                } else {
                    format!("EQ {settings} (saved; applies on the spotuify device)")
                };
                let _ = async_tx.send(AsyncResult::EqLoaded {
                    settings,
                    applied,
                    limiting: limiting_db,
                });
                AsyncResult::Notice {
                    message,
                    is_error: false,
                }
            }
            Ok(_) => AsyncResult::Notice {
                message: "Unexpected EQ response".to_string(),
                is_error: true,
            },
            Err(err) => AsyncResult::Notice {
                message: format!("EQ change failed: {}", short_error(err)),
                is_error: true,
            },
        };
        let _ = async_tx.send(notice);
    });
}

/// EQ editor keys: h/l pick a band, j/k nudge it ±1 dB, p cycles presets,
/// r flattens, Esc closes. Every edit round-trips through the daemon.
fn handle_eq_overlay_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let Some(overlay) = app.eq_overlay.as_mut() else {
        return;
    };
    match (key.code, key.modifiers) {
        (KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | 'E'), _) => {
            app.eq_overlay = None;
        }
        (KeyCode::Char('h') | KeyCode::Left, _) => {
            overlay.band = overlay.band.saturating_sub(1);
        }
        (KeyCode::Char('l') | KeyCode::Right, _) => {
            overlay.band = (overlay.band + 1).min(spotuify_core::EQ_BAND_COUNT - 1);
        }
        (KeyCode::Char('k') | KeyCode::Up, _) => {
            let band = overlay.band;
            app.step_eq_band(async_tx, band, 1.0);
        }
        (KeyCode::Char('j') | KeyCode::Down, _) => {
            let band = overlay.band;
            app.step_eq_band(async_tx, band, -1.0);
        }
        (KeyCode::Char('p'), _) => {
            let next = app.eq_edit_base().next_preset();
            app.send_eq(async_tx, next);
        }
        (KeyCode::Char('r'), _) => app.send_eq(async_tx, EqSettings::flat()),
        _ => {}
    }
}

/// Bookmark whatever is playing at its live position. The daemon resolves
/// item + position from its own clock, so nothing here can go stale.
fn bookmark_now(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    let Some(item) = app.playback.item.clone() else {
        app.toast = info_toast!("Nothing is playing to bookmark".to_string());
        return;
    };
    requests_then_refresh(
        app,
        async_tx,
        vec![Request::BookmarkCreate {
            media_uri: None,
            position_ms: None,
            note: None,
        }],
        format!(
            "Bookmarked {} at {}",
            item.name,
            bookmark_position_label(app.playback.progress_ms)
        ),
    );
}

/// `h:mm:ss` past the hour, else `m:ss`.
pub fn bookmark_position_label(position_ms: u64) -> String {
    let total_secs = position_ms / 1000;
    let (hours, minutes, seconds) = (total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn handle_bookmarks_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) -> bool {
    let Some(bookmark) = app.bookmarks.get(app.selected).cloned() else {
        return false;
    };
    match (key.code, key.modifiers) {
        (KeyCode::Enter, _) => {
            requests_then_refresh(
                app,
                async_tx,
                vec![Request::BookmarkPlay {
                    id: bookmark.id.clone(),
                }],
                format!(
                    "Playing {} from {}",
                    bookmark.name,
                    bookmark_position_label(bookmark.position_ms)
                ),
            );
            true
        }
        (KeyCode::Char('e'), KeyModifiers::NONE) => {
            app.bookmark_note = Some(BookmarkNoteModal {
                id: bookmark.id.clone(),
                label: format!(
                    "{} · {}",
                    bookmark.name,
                    bookmark_position_label(bookmark.position_ms)
                ),
                text: bookmark.note.clone().unwrap_or_default(),
            });
            true
        }
        (KeyCode::Char('x'), KeyModifiers::NONE) => {
            requests_then_refresh(
                app,
                async_tx,
                vec![Request::BookmarkDelete {
                    id: bookmark.id.clone(),
                }],
                "Bookmark deleted".to_string(),
            );
            true
        }
        _ => false,
    }
}

fn handle_bookmark_note_key(
    app: &mut App,
    key: KeyEvent,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
) {
    let Some(modal) = app.bookmark_note.as_mut() else {
        return;
    };
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => app.bookmark_note = None,
        (KeyCode::Backspace, _) => {
            modal.text.pop();
        }
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) if !c.is_control() => {
            modal.text.push(c);
        }
        (KeyCode::Enter, _) => {
            let id = modal.id.clone();
            let note = Some(modal.text.trim().to_string()).filter(|note| !note.is_empty());
            let message = if note.is_some() {
                "Note saved"
            } else {
                "Note cleared"
            };
            app.bookmark_note = None;
            requests_then_refresh(
                app,
                async_tx,
                vec![Request::BookmarkUpdate { id, note }],
                message.to_string(),
            );
        }
        _ => {}
    }
}

fn spawn_load_reminders(async_tx: &mpsc::UnboundedSender<AsyncResult>) {
    // Tests drive apply paths synchronously without a Tokio runtime; skip the
    // background fetch there rather than panic on `tokio::spawn`.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let reminders = match request_data(Request::RemindersList {
            include_inactive: false,
        })
        .await
        {
            Ok(ResponseData::Reminders { reminders }) => reminders,
            _ => Vec::new(),
        };
        let notifications = match request_data(Request::NotificationsList {
            include_archived: false,
        })
        .await
        {
            Ok(ResponseData::Notifications { notifications }) => notifications,
            _ => Vec::new(),
        };
        let _ = async_tx.send(AsyncResult::RemindersLoaded {
            reminders,
            notifications,
        });
    });
}

fn requests_then_refresh(
    app: &mut App,
    async_tx: &mpsc::UnboundedSender<AsyncResult>,
    requests: Vec<Request>,
    message: String,
) {
    if requests.is_empty() || !begin_action(app) {
        return;
    }
    let async_tx = async_tx.clone();
    tokio::spawn(async move {
        let result =
            match time::timeout(TUI_COMMAND_TIMEOUT, execute_requests(requests, message)).await {
                Ok(result) => result.map_err(short_error),
                Err(_) => Err(format!(
                    "Provider command timed out after {}s",
                    TUI_COMMAND_TIMEOUT.as_secs()
                )),
            };
        let _ = async_tx.send(AsyncResult::Command(Box::new(result)));
    });
}

async fn execute_requests(requests: Vec<Request>, message: String) -> Result<CommandResult> {
    for request in requests {
        match request_data(request).await? {
            // Mutations and reminder/notification acks are all "fire + refresh"
            // commands — we only care that they succeeded, not the payload.
            ResponseData::Mutation { .. }
            | ResponseData::Ack { .. }
            | ResponseData::ReminderCreated { .. } => {}
            _ => anyhow::bail!("unexpected command response"),
        }
    }
    Ok(CommandResult {
        message: Some(message),
        request_refresh: true,
        ..CommandResult::default()
    })
}

async fn execute_command(command: CommandKind) -> Result<CommandResult> {
    let request = match command {
        CommandKind::Pause => Request::PlaybackCommand {
            command: PlaybackCommand::Pause,
        },
        CommandKind::Resume => Request::PlaybackCommand {
            command: PlaybackCommand::Resume,
        },
        CommandKind::TogglePlayback => Request::PlaybackCommand {
            command: PlaybackCommand::Toggle,
        },
        CommandKind::PlayItem { item } => Request::PlaybackCommand {
            command: PlaybackCommand::PlayUri {
                uri: item.uri,
                context_uri: None,
            },
        },
        CommandKind::PlayUri { uri, context } => Request::PlaybackCommand {
            command: PlaybackCommand::PlayUri {
                uri,
                // TUI-originated plays only ever carry a Spotify context
                // URI (album/playlist); the daemon owns Liked-Songs
                // resolution, so no explicit track list reaches here.
                context_uri: context.and_then(|c| c.context_uri),
            },
        },
        CommandKind::Next => Request::PlaybackCommand {
            command: PlaybackCommand::Next,
        },
        CommandKind::Previous => Request::PlaybackCommand {
            command: PlaybackCommand::Previous,
        },
        CommandKind::Seek { position_ms } => Request::PlaybackCommand {
            command: PlaybackCommand::Seek { position_ms },
        },
        CommandKind::Volume { volume_percent } => Request::PlaybackCommand {
            command: PlaybackCommand::Volume { volume_percent },
        },
        CommandKind::Shuffle { state } => Request::PlaybackCommand {
            command: PlaybackCommand::Shuffle { state },
        },
        CommandKind::Repeat { state } => Request::PlaybackCommand {
            command: PlaybackCommand::Repeat { state },
        },
        CommandKind::QueueItem { item } => Request::QueueAdd { uri: item.uri },
        CommandKind::QueueUri { uri } => Request::QueueAdd { uri },
        CommandKind::Transfer { device, play: _ } => Request::DeviceTransfer {
            device: device.id.unwrap_or(device.name),
        },
        CommandKind::AddToPlaylist {
            item,
            playlist_id,
            playlist_name: _,
        } => Request::PlaylistAddItems {
            playlist: playlist_id,
            uris: vec![item.uri],
            provider: None,
        },
        CommandKind::SaveItem { item } => Request::LibrarySave {
            uri: Some(item.uri),
            current: false,
        },
        CommandKind::SaveCurrent => Request::LibrarySave {
            uri: None,
            current: true,
        },
    };

    match request_data(request).await? {
        ResponseData::Mutation { receipt } => Ok(CommandResult {
            message: Some(receipt.message),
            request_refresh: true,
            ..CommandResult::default()
        }),
        _ => anyhow::bail!("unexpected command response"),
    }
}

async fn request_data(request: Request) -> Result<ResponseData> {
    request_data_without_daemon_start(request).await
}

async fn request_data_without_daemon_start(request: Request) -> Result<ResponseData> {
    let mut client =
        IpcClient::connect_with_source(spotuify_protocol::OperationSource::Tui).await?;
    match client.request(request).await? {
        Response::Ok { data } => Ok(data),
        Response::Error { message, .. } => anyhow::bail!(message),
    }
}

fn begin_action(app: &mut App) -> bool {
    if app.action_in_flight {
        app.toast = info_toast!("Still working...".to_string());
        return false;
    }
    app.action_in_flight = true;
    app.toast = info_toast!("Working...".to_string());
    app.error = None;
    true
}

fn adjust_volume(app: &mut App, async_tx: &mpsc::UnboundedSender<AsyncResult>, delta: i16) {
    let current = app
        .playback
        .device
        .as_ref()
        .and_then(|device| device.volume_percent)
        .unwrap_or(50) as i16;
    let volume = (current + delta).clamp(0, 100) as u8;
    command_then_refresh_transport(
        app,
        async_tx,
        CommandKind::Volume {
            volume_percent: volume,
        },
    );
}

fn switch_screen(app: &mut App, screen: Screen) {
    app.screen = screen;
    app.selected = 0;
    app.list_filter_active = false;
    app.list_filter_query.clear();
    app.clamp_selection();
}

fn cycle_search_panel(app: &mut App, delta: isize) {
    // Order matches `render_search_groups`.
    const ORDER: [MediaKind; 6] = [
        MediaKind::Track,
        MediaKind::Artist,
        MediaKind::Album,
        MediaKind::Playlist,
        MediaKind::Show,
        MediaKind::Episode,
    ];
    // Operate on the VISIBLE list: `app.selected` indexes the
    // filtered/sorted view, not `search_results`.
    let items = app.visible_items();
    let visible: Vec<MediaKind> = ORDER
        .iter()
        .filter(|k| items.iter().any(|i| &i.kind == *k))
        .cloned()
        .collect();
    if visible.is_empty() {
        return;
    }
    let current_kind = items.get(app.selected).map(|i| i.kind.clone());
    let current_idx = current_kind
        .as_ref()
        .and_then(|kind| visible.iter().position(|k| k == kind))
        .unwrap_or(0);
    let next_idx = ((current_idx as isize + delta).rem_euclid(visible.len() as isize)) as usize;
    let target = visible[next_idx].clone();
    if let Some(idx) = items.iter().position(|i| i.kind == target) {
        app.selected = idx;
        // Cycling panels is an explicit user navigation — same as
        // arrow keys / `g <letter>`. Stop auto-snapping to the
        // preferred kind on the next streamed result page.
        app.search_user_steered = true;
    }
}

fn adjacent_supported_screen_action(app: &App, delta: isize) -> TuiAction {
    let index = Screen::ALL
        .iter()
        .position(|candidate| *candidate == app.screen)
        .unwrap_or(0);
    for distance in 1..=Screen::ALL.len() {
        let candidate = ((index as isize + delta * distance as isize)
            .rem_euclid(Screen::ALL.len() as isize)) as usize;
        let action = screen_action(Screen::ALL[candidate]);
        if app.action_supported(action) {
            return action;
        }
    }
    screen_action(app.screen)
}

fn screen_action(screen: Screen) -> TuiAction {
    match screen {
        Screen::Player => TuiAction::OpenPlayer,
        Screen::Search => TuiAction::OpenSearch,
        Screen::Library => TuiAction::OpenLibrary,
        Screen::Playlists => TuiAction::OpenPlaylists,
        Screen::Podcasts => TuiAction::OpenPodcasts,
        Screen::History => TuiAction::OpenHistory,
        Screen::Notifications => TuiAction::OpenNotifications,
        Screen::Bookmarks => TuiAction::OpenBookmarks,
    }
}

fn apply_screen_switch(app: &mut App, action: TuiAction) -> bool {
    match action {
        TuiAction::OpenPlayer => switch_screen(app, Screen::Player),
        TuiAction::OpenSearch => switch_screen(app, Screen::Search),
        TuiAction::OpenLibrary => {
            switch_screen(app, Screen::Library);
            app.request_refresh();
        }
        TuiAction::OpenPlaylists => {
            switch_screen(app, Screen::Playlists);
            app.request_refresh();
        }
        TuiAction::OpenPodcasts => {
            switch_screen(app, Screen::Podcasts);
            app.request_refresh();
        }
        _ => return false,
    }
    true
}

fn next_index(index: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        (index + 1).min(len - 1)
    }
}

fn prev_index(index: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        index.saturating_sub(1)
    }
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        // Phase 17 — enable focus reporting so the TUI can throttle the
        // viz FFT broadcast rate when the terminal loses focus. Best-
        // effort: terminals that don't support `EnableFocusChange`
        // (older Windows console, some emulators) just won't fire the
        // events, and viz will keep running at 30 Hz.
        crossterm::event::EnableFocusChange,
        EnableMouseCapture,
    )?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("failed to create terminal")
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        crossterm::event::DisableFocusChange,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    Ok(())
}

fn short_error(err: anyhow::Error) -> String {
    err.to_string()
}

fn playlist_tracks_forbidden(error: &str) -> bool {
    error.contains("API 403")
        && error.contains("GET /playlists/")
        && (error.contains("/items") || error.contains("/tracks"))
}

/// Returns `true` for daemon-emitted action strings that describe
/// background poll / cache-warm / optimistic-prediction flows rather
/// than a user-initiated mutation. The TUI uses this to skip the
/// toast notification — the user doesn't need a flash of "Playback
/// updated: synced" every 3 seconds while music is playing
/// normally.
/// Build the bottom-status toast for a `MutationFinalized` event.
/// Strips an adapter's `"<name> client error: "` display prefix — it is a
/// logging convention, not something the user needs in a one-line toast —
/// and uses a verb that matches the outcome.
fn format_mutation_toast(status: spotuify_protocol::ReceiptStatus, message: &str) -> Toast {
    let trimmed = message
        .split_once(" client error: ")
        .map_or(message, |(_, detail)| detail);
    match status {
        spotuify_protocol::ReceiptStatus::Confirmed => {
            Toast::success(format!("Confirmed: {trimmed}"))
        }
        spotuify_protocol::ReceiptStatus::Failed => Toast::error(format!("Failed: {trimmed}")),
        spotuify_protocol::ReceiptStatus::Pending => Toast::info(format!("Pending: {trimmed}")),
    }
}

fn is_background_event_action(action: &str) -> bool {
    action == "synced"
        || action == "snapshot"
        || action == "warmed"
        || action == "refreshed"
        || action.starts_with("optimistic-")
}

fn matches_filter(query: &str, text: String) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let text = text.to_ascii_lowercase();
    query
        .split_whitespace()
        .all(|token| text.contains(&token.to_ascii_lowercase()))
}

fn media_item_filter_text(item: &MediaItem) -> String {
    format!(
        "{} {} {} {}",
        item.name, item.subtitle, item.context, item.uri
    )
}

#[cfg(test)]
mod tests;
