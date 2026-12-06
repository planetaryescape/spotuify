use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use spotuify_core::{
    active_lyric_line_index, LyricLine, MediaItem, MediaKind, Playback, Playlist, ProviderCaps,
    ProviderCatalog, ProviderDescriptor, ProviderId, ResourceUri, SyncedLyrics,
};
use spotuify_protocol::{
    AuthLogoutData, AuthSessionData, AuthSessionState, AuthStatusData, DaemonEvent, IpcClient,
    OperationSource, PlaybackCommand, PlaylistItemMutationAction, PlaylistItemOccurrenceRef,
    Request, Response, ResponseData, SearchScopeData, SearchSortData, SearchSourceData,
    SyncTargetData,
};

use crate::cli_args::EventsFormat;
use crate::output::{self, OutputFormat};
use crate::selection;

/// Capabilities whose authority follows a canonical resource URI. Keeping the
/// classification closed prevents resource commands from accidentally gating
/// the selected/default provider before target resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResourceCapability {
    Playback,
    QueueAdd,
    PlaylistItems,
    PlaylistAdd,
    PlaylistRemove,
    PlaylistImage,
    PlaylistUnfollow,
    ShowEpisodes,
    AlbumTracks,
    ArtistAlbums,
    ArtistFollow,
    LibrarySave,
    LibraryUnsave,
    RelatedArtists,
    ArtistTopTracks,
}

impl ResourceCapability {
    const fn operation(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::QueueAdd => "queue additions",
            Self::PlaylistItems => "playlist item listing",
            Self::PlaylistAdd => "adding playlist items",
            Self::PlaylistRemove => "removing playlist items",
            Self::PlaylistImage => "playlist image upload",
            Self::PlaylistUnfollow => "playlist unfollow",
            Self::ShowEpisodes => "show episode listing",
            Self::AlbumTracks => "album track listing",
            Self::ArtistAlbums => "artist album listing",
            Self::ArtistFollow => "artist follow mutations",
            Self::LibrarySave => "saving this media type",
            Self::LibraryUnsave => "removing this media type from the library",
            Self::RelatedArtists => "related artists",
            Self::ArtistTopTracks => "artist top tracks",
        }
    }

    fn supported(self, caps: &ProviderCaps, resource: &ResourceUri) -> bool {
        match self {
            Self::Playback => caps
                .transport
                .as_ref()
                .is_some_and(|transport| transport.play),
            Self::QueueAdd => caps
                .transport
                .as_ref()
                .is_some_and(|transport| transport.queue_add),
            Self::PlaylistItems => caps.playlists.item_read,
            Self::PlaylistAdd => caps.playlists.add,
            Self::PlaylistRemove => caps.playlists.remove,
            Self::PlaylistImage => caps.playlists.image,
            Self::PlaylistUnfollow => caps.playlists.unfollow,
            Self::ShowEpisodes => caps.catalog.show_episodes,
            Self::AlbumTracks => caps.catalog.album_tracks,
            Self::ArtistAlbums => caps.catalog.artist_albums,
            Self::ArtistFollow => caps.library.can_follow(&resource.kind()),
            // Artist like/unlike routes to ArtistFollow/ArtistUnfollow (Spotify
            // puts Artist in follow_kinds, not save_kinds). Accept either
            // capability so the gate passes for artists before that routing.
            Self::LibrarySave | Self::LibraryUnsave => {
                caps.library.can_save(&resource.kind()) || caps.library.can_follow(&resource.kind())
            }
            Self::RelatedArtists => caps.extras.related_artists,
            Self::ArtistTopTracks => caps.extras.artist_top_tracks,
        }
    }
}

#[derive(Clone, Debug)]
struct ProviderRouter {
    catalog: Option<ProviderCatalog>,
    selected: Option<ProviderId>,
}

impl ProviderRouter {
    async fn load(provider: Option<String>) -> Result<Self> {
        let selected = provider.map(ProviderId::new).transpose().map_err(|error| {
            provider_error(spotuify_protocol::IpcErrorKind::InvalidRequest, error)
        })?;
        let catalog = match daemon_request(Request::ProvidersList).await {
            Ok(ResponseData::ProviderList {
                default_provider,
                providers,
            }) => {
                let catalog = ProviderCatalog {
                    default_provider,
                    providers,
                };
                catalog.validate().map_err(|message| {
                    provider_error(spotuify_protocol::IpcErrorKind::Internal, message)
                })?;
                Some(catalog)
            }
            Ok(other) => anyhow::bail!("unexpected providers-list response: {other:?}"),
            // An older daemon may close the connection while decoding this
            // newer request instead of returning a typed Unsupported error.
            // The real command still runs next and reports any genuine IPC
            // failure, so catalog discovery remains additive for legacy use.
            Err(_) if selected.is_none() => None,
            Err(error) if is_catalog_compat_error(&error) => {
                return Err(provider_error(
                    spotuify_protocol::IpcErrorKind::Unsupported,
                    "the running daemon cannot validate --provider; upgrade or omit the flag",
                ));
            }
            Err(error) => return Err(error),
        };
        if let (Some(provider), Some(catalog)) = (&selected, &catalog) {
            if !catalog
                .providers
                .iter()
                .any(|descriptor| &descriptor.id == provider)
            {
                return Err(provider_error(
                    spotuify_protocol::IpcErrorKind::InvalidRequest,
                    format!("unknown provider `{provider}`"),
                ));
            }
        }
        Ok(Self { catalog, selected })
    }

    fn request_provider(&self) -> Option<ProviderId> {
        self.selected.clone()
    }

    /// A daemon that answered `ProvidersList` (so we hold a catalog) is new
    /// enough to dedupe mutations by `mutation_id`. Released daemons that
    /// predate the catalog also predate dedup, so replaying a mutation against
    /// them re-executes it — only replay when this returns true.
    fn daemon_dedupes_mutations(&self) -> bool {
        self.catalog.is_some()
    }

    fn effective_provider(&self) -> Option<ProviderId> {
        self.selected.clone().or_else(|| {
            self.catalog
                .as_ref()
                .and_then(|catalog| catalog.default_provider.clone())
        })
    }

    fn remote_source(&self) -> Result<SearchSourceData> {
        self.require("remote search", |caps| caps.search.remote)?;
        Ok(self.effective_provider().map_or_else(
            SearchSourceData::legacy_default_remote,
            SearchSourceData::Remote,
        ))
    }

    fn search_source(&self, source: crate::SearchSourceArg) -> Result<SearchSourceData> {
        match source {
            crate::SearchSourceArg::Local => Ok(SearchSourceData::Local),
            crate::SearchSourceArg::Remote => self.remote_source(),
            crate::SearchSourceArg::Hybrid => {
                self.require("hybrid search", |caps| caps.search.remote)?;
                Ok(SearchSourceData::Hybrid)
            }
        }
    }

    fn require(
        &self,
        operation: &str,
        supported: impl FnOnce(&ProviderCaps) -> bool,
    ) -> Result<()> {
        let Some(catalog) = &self.catalog else {
            // Capability discovery is additive for released daemons that do
            // not expose a provider catalog yet.
            return Ok(());
        };
        let provider = self
            .selected
            .as_ref()
            .or(catalog.default_provider.as_ref())
            .ok_or_else(|| {
                provider_error(
                    spotuify_protocol::IpcErrorKind::Unsupported,
                    format!("no default provider is configured for {operation}"),
                )
            })?;
        let descriptor = catalog
            .providers
            .iter()
            .find(|descriptor| &descriptor.id == provider)
            .ok_or_else(|| {
                provider_error(
                    spotuify_protocol::IpcErrorKind::Internal,
                    format!("provider catalog does not contain selected provider `{provider}`"),
                )
            })?;
        if supported(&descriptor.capabilities) {
            return Ok(());
        }
        Err(provider_error(
            spotuify_protocol::IpcErrorKind::Unsupported,
            format!("provider `{}` does not support {operation}", descriptor.id),
        ))
    }

    fn require_search_kinds(&self, kinds: &[MediaKind]) -> Result<()> {
        self.require("searching the requested media types", |caps| {
            caps.search.remote && kinds.iter().all(|kind| caps.search.kinds.contains(kind))
        })
    }

    fn require_search_scope(&self, scope: &SearchScopeData) -> Result<()> {
        if matches!(scope, SearchScopeData::All) {
            return self.require("searching any media type", |caps| {
                caps.search.remote && !caps.search.kinds.is_empty()
            });
        }
        self.require_search_kinds(&scope_kinds(scope))
    }

    fn descriptor_for_resource(&self, value: &str) -> Result<Option<&ProviderDescriptor>> {
        let Some(catalog) = &self.catalog else {
            return Ok(None);
        };
        let resource = ResourceUri::parse(value).map_err(|error| {
            provider_error(spotuify_protocol::IpcErrorKind::InvalidRequest, error)
        })?;
        let descriptor = catalog
            .providers
            .iter()
            .find(|descriptor| &descriptor.uri_scheme == resource.scheme())
            .ok_or_else(|| {
                provider_error(
                    spotuify_protocol::IpcErrorKind::InvalidRequest,
                    format!("unknown provider URI scheme `{}`", resource.scheme()),
                )
            })?;
        if let Some(selected) = &self.selected {
            if selected != &descriptor.id {
                return Err(provider_error(
                    spotuify_protocol::IpcErrorKind::InvalidRequest,
                    format!(
                        "provider `{selected}` conflicts with URI scheme `{}`",
                        resource.scheme()
                    ),
                ));
            }
        }
        Ok(Some(descriptor))
    }

    fn provider_for_resource(&self, value: &str) -> Result<Option<ProviderId>> {
        if ResourceUri::parse(value).is_err() {
            return Ok(self.request_provider());
        }
        Ok(self
            .descriptor_for_resource(value)?
            .map(|descriptor| descriptor.id.clone())
            .or_else(|| self.request_provider()))
    }

    fn require_resource(
        &self,
        value: &str,
        operation: &str,
        supported: impl FnOnce(&ProviderCaps) -> bool,
    ) -> Result<()> {
        let Some(descriptor) = self.descriptor_for_resource(value)? else {
            return Ok(());
        };
        if supported(&descriptor.capabilities) {
            return Ok(());
        }
        Err(provider_error(
            spotuify_protocol::IpcErrorKind::Unsupported,
            format!("provider `{}` does not support {operation}", descriptor.id),
        ))
    }

    fn require_resolved_capability(&self, uri: &str, capability: ResourceCapability) -> Result<()> {
        // Capability discovery is additive. Older daemons do not expose a
        // provider catalog or target resolution, so keep accepting their
        // legacy bare IDs instead of trying to parse them as canonical URIs.
        if self.catalog.is_none() {
            return Ok(());
        }
        let resource = ResourceUri::parse(uri).map_err(|error| {
            provider_error(spotuify_protocol::IpcErrorKind::InvalidRequest, error)
        })?;
        self.require_resource(uri, capability.operation(), |caps| {
            capability.supported(caps, &resource)
        })
    }

    fn require_queue_resource(&self, uri: &str) -> Result<()> {
        self.require_resolved_capability(uri, ResourceCapability::QueueAdd)?;
        if self.catalog.is_none() {
            return Ok(());
        }
        let resource = ResourceUri::parse(uri).map_err(|error| {
            provider_error(spotuify_protocol::IpcErrorKind::InvalidRequest, error)
        })?;
        match resource.kind() {
            MediaKind::Album => {
                self.require_resolved_capability(uri, ResourceCapability::AlbumTracks)
            }
            MediaKind::Playlist => {
                self.require_resolved_capability(uri, ResourceCapability::PlaylistItems)
            }
            _ => Ok(()),
        }
    }

    fn require_radio_start(&self, seed_uri: &str, dry_run: bool) -> Result<()> {
        self.require_resource(seed_uri, "radio", |caps| caps.extras.radio)?;
        if !dry_run {
            self.require_resource(seed_uri, "radio queue additions", |caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.queue_add)
            })?;
        }
        Ok(())
    }

    async fn resolve_optional(
        &self,
        input: &str,
        expected_kinds: Vec<MediaKind>,
    ) -> Result<Option<String>> {
        if let Some(uri) = self.canonical_resource(input, &expected_kinds)? {
            return Ok(Some(uri));
        }
        match daemon_request(self.resolve_request(input, expected_kinds)).await {
            Ok(ResponseData::TargetResolved { target }) => {
                Ok(target.map(|target| target.uri.as_uri()))
            }
            Ok(other) => anyhow::bail!("unexpected resolve-target response: {other:?}"),
            // A released daemon lacks ResolveTarget, so normalize share links /
            // URIs client-side; otherwise a raw open.spotify.com URL would be
            // text-searched instead of resolved. Canonical URIs are already
            // handled by `canonical_resource` above.
            Err(error) if is_catalog_compat_error(&error) => {
                Ok(selection::normalize_spotify_target(input).map(|uri| uri.as_uri()))
            }
            Err(error) => Err(error),
        }
    }

    async fn resolve_required(
        &self,
        input: &str,
        expected_kinds: Vec<MediaKind>,
    ) -> Result<String> {
        if let Some(uri) = self.canonical_resource(input, &expected_kinds)? {
            return Ok(uri);
        }
        match daemon_request(self.resolve_request(input, expected_kinds)).await {
            Ok(ResponseData::TargetResolved {
                target: Some(target),
            }) => Ok(target.uri.as_uri()),
            Ok(ResponseData::TargetResolved { target: None }) => Err(provider_error(
                spotuify_protocol::IpcErrorKind::InvalidRequest,
                format!("unrecognized resource reference `{input}`"),
            )),
            Ok(other) => anyhow::bail!("unexpected resolve-target response: {other:?}"),
            // Released-daemon compat: normalize share links / URIs client-side
            // so a legacy daemon resolves them instead of text-searching a raw
            // URL. Free-form text (no match) still passes through to search.
            Err(error) if is_catalog_compat_error(&error) => {
                Ok(selection::normalize_spotify_target(input)
                    .map_or_else(|| input.to_string(), |uri| uri.as_uri()))
            }
            Err(error) => Err(error),
        }
    }

    /// Canonical URIs are already normalized. Validate their kind and catalog
    /// ownership locally so an explicit foreign provider cannot turn a clear
    /// scope conflict into the selected adapter's `NotMine` result.
    fn canonical_resource(
        &self,
        input: &str,
        expected_kinds: &[MediaKind],
    ) -> Result<Option<String>> {
        let Ok(resource) = ResourceUri::parse(input) else {
            return Ok(None);
        };
        let actual = resource.kind();
        if !expected_kinds.contains(&actual) {
            return Err(provider_error(
                spotuify_protocol::IpcErrorKind::InvalidRequest,
                format!("resolved target has kind `{actual}`, which is not allowed"),
            ));
        }
        if self.catalog.is_some() {
            self.descriptor_for_resource(input)?;
        }
        Ok(Some(resource.as_uri()))
    }

    /// Resolve user input to its canonical provider URI before evaluating the
    /// operation capability. This preserves explicit-provider conflict errors
    /// and makes the URI owner, not the catalog default, authoritative.
    async fn resolve_and_require(
        &self,
        input: &str,
        expected_kinds: Vec<MediaKind>,
        capability: ResourceCapability,
    ) -> Result<String> {
        let uri = self.resolve_required(input, expected_kinds).await?;
        self.require_resolved_capability(&uri, capability)?;
        Ok(uri)
    }

    async fn resolve_optional_and_require(
        &self,
        input: &str,
        expected_kinds: Vec<MediaKind>,
        capability: ResourceCapability,
    ) -> Result<Option<String>> {
        let Some(uri) = self.resolve_optional(input, expected_kinds).await? else {
            return Ok(None);
        };
        self.require_resolved_capability(&uri, capability)?;
        Ok(Some(uri))
    }

    async fn resolve_many(
        &self,
        inputs: Vec<String>,
        expected_kinds: Vec<MediaKind>,
    ) -> Result<Vec<String>> {
        let mut resolved = Vec::with_capacity(inputs.len());
        for input in inputs {
            resolved.push(
                self.resolve_required(&input, expected_kinds.clone())
                    .await?,
            );
        }
        Ok(resolved)
    }

    fn resolve_request(&self, input: &str, expected_kinds: Vec<MediaKind>) -> Request {
        Request::ResolveTarget {
            input: input.to_string(),
            provider: self.request_provider(),
            expected_kinds: Some(expected_kinds),
        }
    }
}

fn provider_error(kind: spotuify_protocol::IpcErrorKind, message: impl ToString) -> anyhow::Error {
    anyhow::Error::new(DaemonRequestError::new(kind, message.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn structured_daemon_error(
    kind: spotuify_protocol::IpcErrorKind,
    message: String,
    retryable: bool,
    provider: Option<ProviderId>,
    detail: Option<String>,
    retry_after_secs: Option<u64>,
    context: Option<&str>,
    terminal_mutation: bool,
) -> anyhow::Error {
    let message = match context {
        Some(context) => format!("{context}: {message}"),
        None => message,
    };
    let message = if kind == spotuify_protocol::IpcErrorKind::AuthRevoked {
        if terminal_mutation {
            terminal_auth_revoked_message(&message, provider.as_ref())
        } else {
            format!(
                "{message}. Run `{}` to recover",
                auth_recovery_command(provider.as_ref())
            )
        }
    } else {
        message
    };
    anyhow::Error::new(DaemonRequestError {
        kind,
        message,
        retryable,
        provider,
        detail,
        retry_after_secs,
    })
}

/// A legacy daemon that predates a request variant cannot decode it and closes
/// the connection (or fails to decode) — that is the only signal that means
/// "old daemon, fall back". Typed daemon errors (`InvalidRequest`/`Unsupported`)
/// are genuine rejections from a NEW daemon and must propagate, not be swallowed.
fn is_catalog_compat_error(error: &anyhow::Error) -> bool {
    if error.downcast_ref::<DaemonRequestError>().is_some() {
        return false;
    }
    let message = format!("{error:#}").to_ascii_lowercase();
    [
        "unknown variant",
        "failed to decode",
        "connection closed",
        "unexpected end of file",
        "early eof",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Kinds a `play`/`play-uri` resource reference may resolve to. An explicit
/// recognized reference plays directly regardless of `--type`; the type
/// restriction only narrows the search fallback.
fn playable_kinds() -> Vec<MediaKind> {
    vec![
        MediaKind::Track,
        MediaKind::Episode,
        MediaKind::Album,
        MediaKind::Artist,
        MediaKind::Playlist,
        MediaKind::Show,
    ]
}

fn scope_kinds(scope: &SearchScopeData) -> Vec<MediaKind> {
    match scope {
        SearchScopeData::All => vec![
            MediaKind::Track,
            MediaKind::Episode,
            MediaKind::Show,
            MediaKind::Album,
            MediaKind::Artist,
            MediaKind::Playlist,
        ],
        SearchScopeData::Track => vec![MediaKind::Track],
        SearchScopeData::Episode => vec![MediaKind::Episode],
        SearchScopeData::Show => vec![MediaKind::Show],
        SearchScopeData::Album => vec![MediaKind::Album],
        SearchScopeData::Artist => vec![MediaKind::Artist],
        SearchScopeData::Playlist => vec![MediaKind::Playlist],
    }
}

pub async fn ipc_status(format: OutputFormat) -> Result<()> {
    match daemon_request(Request::PlaybackGet).await? {
        ResponseData::Playback { playback } => output::print_playback(&playback, format),
        _ => unexpected_response(),
    }
}

pub async fn ipc_devices(format: OutputFormat) -> Result<()> {
    match daemon_request(Request::DevicesList).await? {
        ResponseData::Devices { devices } => output::print_devices(&devices, format),
        _ => unexpected_response(),
    }
}

pub async fn ipc_providers_list(format: OutputFormat) -> Result<()> {
    let catalog = ipc_provider_catalog().await?;
    output::print_provider_catalog(catalog.default_provider, catalog.providers, format)
}

pub async fn ipc_provider_catalog() -> Result<ProviderCatalog> {
    match daemon_request(Request::ProvidersList).await? {
        ResponseData::ProviderList {
            default_provider,
            providers,
        } => {
            let catalog = ProviderCatalog {
                default_provider,
                providers,
            };
            catalog.validate().map_err(|message| {
                provider_error(spotuify_protocol::IpcErrorKind::Internal, message)
            })?;
            Ok(catalog)
        }
        _ => unexpected_response(),
    }
}

pub async fn ipc_audio_outputs(format: OutputFormat) -> Result<()> {
    match daemon_request(Request::ListAudioOutputs).await? {
        ResponseData::AudioOutputs { outputs, selected } => {
            output::print_audio_outputs(&outputs, selected.as_deref(), format)
        }
        _ => unexpected_response(),
    }
}

pub async fn ipc_set_audio_output(name: &str) -> Result<()> {
    let device = match name.trim() {
        "" | "default" => None,
        name => Some(name.to_string()),
    };
    print_ack(Request::SetAudioOutput { device }).await
}

#[allow(clippy::too_many_arguments)]
pub async fn ipc_search(
    query: &str,
    scope: SearchScopeData,
    source: crate::SearchSourceArg,
    limit: u32,
    pages: u8,
    play: bool,
    index: usize,
    sort: Option<SearchSortData>,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    if !matches!(source, crate::SearchSourceArg::Local) {
        router.require_search_scope(&scope)?;
    }
    let source = router.search_source(source)?;
    let request_provider = router.request_provider();
    // pages > 1 uses the same streaming path as the TUI (Request::SearchStream
    // → 18 parallel daemon-spawned tasks → DaemonEvent::SearchPage events →
    // SearchComplete). Aggregate events synchronously before printing so the
    // CLI experience stays one-shot.
    let items = if pages > 1 {
        stream_search_aggregate(query, scope, source, request_provider).await?
    } else {
        match daemon_request(Request::Search {
            query: query.to_string(),
            scope,
            source,
            limit,
            provider: request_provider,
            kinds: None,
            sort,
        })
        .await?
        {
            ResponseData::SearchResults { items } => items,
            _ => return unexpected_response(),
        }
    };

    if play {
        let item = selection::media_item_at_index(items, query, index)?;
        router.require_resolved_capability(&item.uri, ResourceCapability::Playback)?;
        daemon_request_finalized(
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri {
                    uri: item.uri.clone(),
                    context_uri: None,
                },
            },
            router.daemon_dedupes_mutations(),
        )
        .await?;
        return output::print_item_receipt("play", &item, format);
    }

    output::print_media_items(&items, format)
}

/// CLI equivalent of TUI scroll-load-more: fetch a single page of
/// results for one media kind at a given offset.
pub async fn ipc_search_page(
    query: &str,
    kind: MediaKind,
    offset: u32,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    router.require_search_kinds(std::slice::from_ref(&kind))?;
    let version = 1u64;
    let mut client = IpcClient::connect_with_source(OperationSource::Cli).await?;
    // Subscribe FIRST: a fast local page can broadcast before a late
    // subscribe and is never replayed.
    client.subscribe_events().await?;
    let ack = client
        .request(Request::SearchPage {
            query: query.to_string(),
            kind: kind.clone(),
            offset,
            version,
            provider: router.request_provider(),
        })
        .await?;
    match ack {
        Response::Ok {
            data: ResponseData::SearchStarted { .. },
        } => {}
        Response::Error {
            message,
            kind,
            retryable,
            provider,
            detail,
            ..
        } => {
            return Err(structured_daemon_error(
                kind,
                message,
                retryable,
                provider,
                detail,
                None,
                Some("search-page request failed"),
                false,
            ));
        }
        other => anyhow::bail!("unexpected ack: {other:?}"),
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    loop {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("timed out waiting for SearchPage event");
        }
        let ev = tokio::time::timeout(Duration::from_millis(500), client.next_event()).await;
        match ev {
            Ok(Ok(DaemonEvent::SearchPage {
                kind: ev_kind,
                offset: ev_offset,
                version: ev_version,
                items,
                ..
            })) if ev_kind == kind && ev_offset == offset && ev_version == version => {
                return output::print_media_items(&items, format);
            }
            Ok(Ok(DaemonEvent::SearchFailed {
                kind: Some(ev_kind),
                offset: Some(ev_offset),
                version: ev_version,
                message,
                ..
            })) if ev_kind == kind && ev_offset == offset && ev_version == version => {
                anyhow::bail!("{message}");
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => continue,
        }
    }
}

/// Connect, subscribe to events, fire `Request::SearchStream`, drain
/// pages until `SearchComplete`. Used by `spotuify search --pages 3`
/// to give CLI users the same 180-result capability as the TUI.
async fn stream_search_aggregate(
    query: &str,
    scope: SearchScopeData,
    source: SearchSourceData,
    provider: Option<ProviderId>,
) -> Result<Vec<MediaItem>> {
    let version = 1u64;
    let mut client = IpcClient::connect_with_source(OperationSource::Cli).await?;
    // Subscribe FIRST — see ipc_search_page.
    client.subscribe_events().await?;
    let ack = client
        .request(Request::SearchStream {
            query: query.to_string(),
            scope,
            source,
            version,
            provider,
        })
        .await?;
    match ack {
        Response::Ok {
            data: ResponseData::SearchStarted { .. },
        } => {}
        Response::Error {
            message,
            kind,
            retryable,
            provider,
            detail,
            ..
        } => {
            return Err(structured_daemon_error(
                kind,
                message,
                retryable,
                provider,
                detail,
                None,
                Some("search-stream request failed"),
                false,
            ));
        }
        other => anyhow::bail!("unexpected ack: {other:?}"),
    }

    let mut items: Vec<MediaItem> = Vec::new();
    let mut seen_uris: std::collections::HashSet<String> = std::collections::HashSet::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if std::time::Instant::now() >= deadline {
            // Partial results are better than a hard error; just return
            // what we collected so far. Mirrors TUI behavior when an
            // event leg lags.
            break;
        }
        let ev = tokio::time::timeout(Duration::from_millis(500), client.next_event()).await;
        match ev {
            Ok(Ok(DaemonEvent::SearchPage {
                version: ev_version,
                items: page_items,
                ..
            })) if ev_version == version => {
                for item in page_items {
                    if seen_uris.insert(item.uri.clone()) {
                        items.push(item);
                    }
                }
            }
            Ok(Ok(DaemonEvent::SearchComplete {
                version: ev_version,
                ..
            })) if ev_version == version => break,
            Ok(Ok(DaemonEvent::SearchFailed {
                version: ev_version,
                message,
                ..
            })) if ev_version == version => anyhow::bail!("{message}"),
            Ok(Ok(_)) => continue,
            Ok(Err(e)) => return Err(e),
            Err(_) => continue,
        }
    }
    Ok(items)
}

pub async fn ipc_queue(command: Option<crate::QueueCommand>, format: OutputFormat) -> Result<()> {
    match command {
        Some(crate::QueueCommand::Add {
            uris,
            ids,
            search,
            many,
            wait,
            provider,
            format,
        }) => ipc_queue_add(uris, ids, search, many, wait, provider, format).await,
        None => match daemon_request(Request::QueueGet).await? {
            ResponseData::Queue { queue } => output::print_queue(&queue, format),
            _ => unexpected_response(),
        },
    }
}

pub async fn ipc_playlists(provider: Option<String>, format: OutputFormat) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    router.require("playlist listing", |caps| caps.playlists.list)?;
    match daemon_request(Request::PlaylistsList {
        provider: router.request_provider(),
    })
    .await?
    {
        ResponseData::Playlists { playlists } => output::print_playlists(&playlists, format),
        _ => unexpected_response(),
    }
}

pub async fn ipc_resolve_tracks(
    from: &Path,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    router.require_search_kinds(&[MediaKind::Track])?;
    let raw = read_input(from)?;
    let plan = crate::agent_playlists::parse_plan(&raw)?;
    let mut results = Vec::with_capacity(plan.candidate_searches.len());
    for query in &plan.candidate_searches {
        let items = match daemon_request(Request::Search {
            query: query.clone(),
            scope: SearchScopeData::Track,
            // Plan resolution = catalog discovery, not library lookup.
            source: router.remote_source()?,
            limit: 50,
            provider: router.request_provider(),
            kinds: None,
            sort: None,
        })
        .await?
        {
            ResponseData::SearchResults { items } => items,
            _ => return unexpected_response(),
        };
        results.push(items);
    }
    let candidates = crate::agent_playlists::resolve_plan_candidates(&plan, results);
    output::print_resolved_track_candidates(&candidates, format)
}

pub async fn ipc_play_query(
    query: &str,
    scope: SearchScopeData,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    // A recognized resource reference (canonical URI or a share link the daemon
    // resolves) plays directly regardless of `--type`; only the search fallback
    // below is scoped to the requested kind.
    if let Some(uri) = router
        .resolve_optional_and_require(query, playable_kinds(), ResourceCapability::Playback)
        .await?
    {
        return ipc_play_resolved_uri(&uri, router.daemon_dedupes_mutations(), format).await;
    }
    router.require_search_scope(&scope)?;
    let items = match daemon_request(Request::Search {
        query: query.to_string(),
        scope,
        source: router.remote_source()?,
        limit: 10,
        provider: router.request_provider(),
        kinds: None,
        sort: None,
    })
    .await?
    {
        ResponseData::SearchResults { items } => items,
        _ => return unexpected_response(),
    };
    let item = selection::media_item_at_index(items, query, 1)?;
    router.require_resolved_capability(&item.uri, ResourceCapability::Playback)?;
    daemon_request_finalized(
        Request::PlaybackCommand {
            command: PlaybackCommand::PlayUri {
                uri: item.uri.clone(),
                context_uri: None,
            },
        },
        router.daemon_dedupes_mutations(),
    )
    .await?;
    output::print_item_receipt("play", &item, format)
}

pub async fn ipc_reindex(format: OutputFormat) -> Result<()> {
    match daemon_request(Request::Reindex).await? {
        ResponseData::Reindex { stats } => output::print_reindex_stats(&stats, format),
        _ => unexpected_response(),
    }
}

pub async fn ipc_cache_status(format: OutputFormat) -> Result<()> {
    match daemon_request(Request::CacheStatus).await? {
        ResponseData::CacheStatus { status } => output::print_cache_status(&status, format),
        _ => unexpected_response(),
    }
}

pub async fn ipc_lyrics(command: crate::LyricsCommand) -> Result<()> {
    match command {
        crate::LyricsCommand::Show {
            track,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let track = match track {
                Some(track) => Some(
                    router
                        .resolve_required(&track, vec![MediaKind::Track])
                        .await?,
                ),
                None => None,
            };
            let data = daemon_request(Request::LyricsGet {
                track_uri: track,
                force_refresh: false,
            })
            .await?;
            output::print_response_data(&data, format)
        }
        crate::LyricsCommand::Follow {
            lines,
            lead,
            format,
        } => ipc_lyrics_follow(lines, lead.as_deref(), format.into()).await,
        crate::LyricsCommand::Fetch {
            track_uri,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let track_uri = router
                .resolve_required(&track_uri, vec![MediaKind::Track])
                .await?;
            let data = daemon_request(Request::LyricsGet {
                track_uri: Some(track_uri),
                force_refresh: true,
            })
            .await?;
            output::print_response_data(&data, format)
        }
        crate::LyricsCommand::Export {
            track_uri,
            provider,
            output,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let track_uri = router
                .resolve_required(&track_uri, vec![MediaKind::Track])
                .await?;
            let data = daemon_request(Request::LyricsGet {
                track_uri: Some(track_uri),
                force_refresh: false,
            })
            .await?;
            output::export_lyrics_lrc(&data, output.as_deref())
        }
        crate::LyricsCommand::Offset {
            track_uri,
            offset,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let track_uri = router
                .resolve_required(&track_uri, vec![MediaKind::Track])
                .await?;
            let offset_ms = parse_lyrics_offset(&offset)?;
            let data = daemon_request(Request::LyricsOffsetSet {
                track_uri,
                offset_ms,
            })
            .await?;
            output::print_response_data(&data, format)
        }
    }
}

pub async fn ipc_lyrics_follow(
    lines: usize,
    lead: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    if lines == 0 {
        anyhow::bail!("lyrics follow: --lines must be at least 1");
    }
    if !matches!(format, OutputFormat::Table | OutputFormat::Jsonl) {
        anyhow::bail!("lyrics follow supports only --format table or --format jsonl");
    }
    let lead_ms = lead.map_or(Ok(0), parse_lyrics_offset)?;

    spotuify_launcher::ensure_daemon_running().await?;
    let mut client = IpcClient::connect_with_source(OperationSource::Cli).await?;
    client_request(
        &mut client,
        Request::SubscribeEvents {
            provider_policy: true,
        },
    )
    .await?;

    let initial = client_playback_get(&mut client).await?;
    if initial.item.is_none() {
        anyhow::bail!("nothing is playing; run `spotuify play \"...\"` first");
    }

    let mut follower = LyricsFollower::new(initial, lead_ms);
    follower.refresh_lyrics(&mut client).await?;

    let mut stdout = std::io::stdout();
    let clear_screen = format == OutputFormat::Table && stdout.is_terminal();
    let mut last_render: Option<FollowRenderKey> = None;
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = ticker.tick() => {
                follower.render_if_changed(&mut stdout, lines, format, clear_screen, &mut last_render)?;
            }
            event = client.next_event() => {
                match event? {
                    DaemonEvent::PlaybackChanged { playback: Some(playback), .. } => {
                        let track_changed = follower.update_playback(playback);
                        if track_changed {
                            follower.refresh_lyrics(&mut client).await?;
                            last_render = None;
                        }
                    }
                    DaemonEvent::ShutdownRequested => return Ok(()),
                    _ => {}
                }
            }
        }
    }
}

/// Reconnect budget for `spotuify events`. A daemon restart drops every
/// subscriber; retrying past this many times means the daemon is not coming
/// back and the caller deserves a non-zero exit rather than a silent spin.
const EVENTS_MAX_RECONNECTS: u32 = 5;
const EVENTS_RECONNECT_BASE_DELAY: Duration = Duration::from_millis(200);

/// Stream the daemon's event broadcast to stdout — the push channel every
/// other client already consumes, made scriptable.
pub async fn ipc_events(
    kinds: Vec<String>,
    once: bool,
    timeout_secs: Option<u64>,
    format: EventsFormat,
) -> Result<()> {
    let filter: Vec<String> = kinds
        .iter()
        .map(|kind| kind.trim().to_ascii_lowercase())
        .filter(|kind| !kind.is_empty())
        .collect();
    // A kind outside the roster still filters (a newer daemon may emit it), but
    // a typo would otherwise look identical to "nothing happened".
    for kind in &filter {
        if !DaemonEvent::all_kind_labels().contains(&kind.as_str()) {
            eprintln!(
                "warning: --kind {kind} is not an event kind this build knows; \
                 it will only match if a newer daemon emits it"
            );
        }
    }

    spotuify_launcher::ensure_daemon_running().await?;
    stream_events(
        &spotuify_protocol::default_socket_path(),
        &filter,
        once,
        timeout_secs.map(Duration::from_secs),
        format,
        &mut std::io::stdout(),
    )
    .await
}

/// The `events` loop itself, over an explicit socket and sink so tests can feed
/// it canned frames. Reconnects through the same path it opened.
async fn stream_events(
    socket: &Path,
    filter: &[String],
    once: bool,
    silence: Option<Duration>,
    format: EventsFormat,
    out: &mut impl Write,
) -> Result<()> {
    let mut client = IpcClient::connect_to_with_source(socket, OperationSource::Cli).await?;
    client.subscribe_events().await?;

    let mut reconnects = 0_u32;
    // The budget is silence on the *filtered* stream: `--kind eq-changed
    // --timeout 5` must exit even while spectrum frames pour past at 30 Hz.
    let mut deadline = silence.map(|limit| Instant::now() + limit);
    loop {
        let next = tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            next = within_deadline(deadline, client.next_event()) => next,
        };
        // Budget spent: nothing to report is a clean exit, so
        // `spotuify events --timeout 5` is safe in a script.
        let Some(next) = next else { return Ok(()) };

        let event = match next {
            Ok(event) => event,
            Err(err) => {
                reconnects += 1;
                if reconnects > EVENTS_MAX_RECONNECTS {
                    return Err(err.context(format!(
                        "event stream dropped {EVENTS_MAX_RECONNECTS} times; giving up"
                    )));
                }
                // An outage does not get to outlive `--timeout`. Both the
                // backoff and the connect attempt run inside what's left of the
                // budget, or a caller who asked to wait 5 s spends the full
                // 6.2 s of backoff before hearing anything.
                let backoff = EVENTS_RECONNECT_BASE_DELAY * 2_u32.pow(reconnects - 1);
                if within_deadline(deadline, tokio::time::sleep(backoff))
                    .await
                    .is_none()
                {
                    return Ok(());
                }
                match within_deadline(deadline, reconnect_events(&mut client, socket)).await {
                    None => return Ok(()),
                    // The dead client stays in place; the next iteration fails
                    // fast and spends another slot of the same budget.
                    Some(Err(retry)) => {
                        tracing::debug!(error = %retry, "event stream reconnect failed");
                    }
                    Some(Ok(())) => {}
                }
                continue;
            }
        };
        // A live frame proves the daemon is back, so a later drop gets a fresh
        // budget instead of inheriting an old outage's.
        reconnects = 0;

        if !filter.is_empty() && !filter.iter().any(|kind| kind == event.kind_label()) {
            continue;
        }
        if !write_event(out, &event, format)? {
            // Downstream closed the pipe (`| head -1`). That is a normal end of
            // stream, not an error to shout about.
            return Ok(());
        }
        if once {
            return Ok(());
        }
        deadline = silence.map(|limit| Instant::now() + limit);
    }
}

/// Run `work` inside whatever is left of the silence budget. `None` means the
/// budget ran out — every waiting step in the loop goes through here so no
/// single step (a read, a backoff, a reconnect) can outlive `--timeout`.
async fn within_deadline<T>(
    deadline: Option<Instant>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    let Some(deadline) = deadline else {
        return Some(work.await);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return None;
    }
    tokio::time::timeout(left, work).await.ok()
}

async fn reconnect_events(client: &mut IpcClient, socket: &Path) -> Result<()> {
    let mut fresh = IpcClient::connect_to_with_source(socket, OperationSource::Cli).await?;
    fresh.subscribe_events().await?;
    *client = fresh;
    Ok(())
}

/// Returns `false` once the sink is gone so the caller can stop quietly.
fn write_event(out: &mut impl Write, event: &DaemonEvent, format: EventsFormat) -> Result<bool> {
    let line = match format {
        EventsFormat::Jsonl => event_jsonl_line(event)?,
        EventsFormat::Table => event_table_line(event),
    };
    match writeln!(out, "{line}").and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// The daemon's own fields, plus when we saw the frame.
///
/// Field-for-field faithful, not byte-for-byte: the line is re-serialised, so
/// key order and number formatting are serde_json's rather than the daemon's.
/// An event this build can't decode keeps every field it arrived with.
///
/// The envelope key is underscore-prefixed so it cannot collide with a field
/// the protocol adds later, and a daemon-supplied value always wins.
fn event_jsonl_line(event: &DaemonEvent) -> Result<String> {
    const RECEIVED_AT_KEY: &str = "_received_at_ms";
    let mut value = serde_json::to_value(event)?;
    if let Some(object) = value.as_object_mut() {
        if !object.contains_key(RECEIVED_AT_KEY) {
            let received_at_ms = chrono::Utc::now().timestamp_millis();
            object.insert(RECEIVED_AT_KEY.to_string(), received_at_ms.into());
        }
    }
    Ok(serde_json::to_string(&value)?)
}

fn event_table_line(event: &DaemonEvent) -> String {
    let time = chrono::Local::now().format("%H:%M:%S%.3f");
    let summary = serde_json::to_value(event)
        .ok()
        .and_then(|value| value.as_object().map(event_summary))
        .unwrap_or_default();
    format!("{time}  {:<28}  {summary}", event.kind_label())
}

/// One line's worth of payload: scalar fields inline, structured fields named
/// only. Generic on purpose — a per-variant renderer would rot every time an
/// event gains a field.
fn event_summary(fields: &serde_json::Map<String, serde_json::Value>) -> String {
    const MAX_SUMMARY_CHARS: usize = 120;
    let mut parts = Vec::new();
    for (key, value) in fields {
        if key == "event" || key.starts_with('_') {
            continue;
        }
        let rendered = match value {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Null => continue,
            serde_json::Value::Array(items) => format!("[{} items]", items.len()),
            serde_json::Value::Object(_) => "{…}".to_string(),
            other => other.to_string(),
        };
        parts.push(format!("{key}={rendered}"));
    }
    let summary = parts.join(" ");
    match summary.char_indices().nth(MAX_SUMMARY_CHARS) {
        Some((cut, _)) => format!("{}…", &summary[..cut]),
        None => summary,
    }
}

async fn client_request(client: &mut IpcClient, request: Request) -> Result<ResponseData> {
    match client.request(request).await? {
        Response::Ok { data } => Ok(data),
        Response::Error {
            message,
            kind,
            retryable,
            provider,
            detail,
            ..
        } => Err(structured_daemon_error(
            kind, message, retryable, provider, detail, None, None, false,
        )),
    }
}

async fn client_playback_get(client: &mut IpcClient) -> Result<Playback> {
    match client_request(client, Request::PlaybackGet).await? {
        ResponseData::Playback { playback } => Ok(playback),
        _ => unexpected_response(),
    }
}

async fn client_lyrics_get(client: &mut IpcClient, track_uri: &str) -> Result<FollowLyrics> {
    match client_request(
        client,
        Request::LyricsGet {
            track_uri: Some(track_uri.to_string()),
            force_refresh: false,
        },
    )
    .await?
    {
        ResponseData::Lyrics { lyrics, offset_ms } => Ok(FollowLyrics { lyrics, offset_ms }),
        _ => unexpected_response(),
    }
}

#[derive(Debug)]
struct LyricsFollower {
    playback: Playback,
    anchored_at: Instant,
    lyrics: Option<SyncedLyrics>,
    lyrics_offset_ms: i64,
    lead_ms: i64,
    status: Option<String>,
}

impl LyricsFollower {
    fn new(playback: Playback, lead_ms: i64) -> Self {
        Self {
            playback,
            anchored_at: Instant::now(),
            lyrics: None,
            lyrics_offset_ms: 0,
            lead_ms,
            status: None,
        }
    }

    fn update_playback(&mut self, playback: Playback) -> bool {
        let old_uri = self.playback.item.as_ref().map(|item| item.uri.as_str());
        let new_uri = playback.item.as_ref().map(|item| item.uri.as_str());
        let changed = old_uri != new_uri;
        self.playback = playback;
        self.anchored_at = Instant::now();
        if changed {
            self.lyrics = None;
            self.lyrics_offset_ms = 0;
            self.status = None;
        }
        changed
    }

    async fn refresh_lyrics(&mut self, client: &mut IpcClient) -> Result<()> {
        let Some(item) = self.playback.item.as_ref() else {
            self.lyrics = None;
            self.status = Some("No active track. Waiting for playback.".to_string());
            return Ok(());
        };
        let data = client_lyrics_get(client, &item.uri).await?;
        self.lyrics_offset_ms = data.offset_ms;
        match data.lyrics {
            Some(lyrics) if lyrics.synced => {
                self.lyrics = Some(lyrics);
                self.status = None;
            }
            Some(_) => {
                self.lyrics = None;
                self.status =
                    Some("synced lyrics unavailable; use `spotuify lyrics show`".to_string());
            }
            None => {
                self.lyrics = None;
                self.status = Some("No lyrics available for this track".to_string());
            }
        }
        Ok(())
    }

    fn render_if_changed<W: Write>(
        &self,
        writer: &mut W,
        lines: usize,
        format: OutputFormat,
        clear_screen: bool,
        last_render: &mut Option<FollowRenderKey>,
    ) -> Result<()> {
        let view = self.view_at(Instant::now());
        let key = FollowRenderKey::from(&view);
        if last_render.as_ref() == Some(&key) {
            return Ok(());
        }
        match format {
            OutputFormat::Table => write_follow_table(writer, &view, lines, clear_screen)?,
            OutputFormat::Jsonl => write_follow_jsonl(writer, &view)?,
            _ => unreachable!("validated before follow loop"),
        }
        *last_render = Some(key);
        Ok(())
    }

    fn view_at(&self, now: Instant) -> FollowView<'_> {
        let progress_ms = playback_progress_at(&self.playback, self.anchored_at, now);
        let active_line = self.lyrics.as_ref().and_then(|lyrics| {
            active_lyric_line_index(
                &lyrics.lines,
                progress_ms,
                self.lyrics_offset_ms.saturating_add(self.lead_ms),
            )
        });
        FollowView {
            playback: &self.playback,
            lyrics: self.lyrics.as_ref(),
            progress_ms,
            active_line,
            status: self.status.as_deref(),
        }
    }
}

#[derive(Debug)]
struct FollowLyrics {
    lyrics: Option<SyncedLyrics>,
    offset_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FollowRenderKey {
    track_uri: Option<String>,
    active_line: Option<usize>,
    is_playing: bool,
    status: Option<String>,
}

impl From<&FollowView<'_>> for FollowRenderKey {
    fn from(view: &FollowView<'_>) -> Self {
        Self {
            track_uri: view.playback.item.as_ref().map(|item| item.uri.clone()),
            active_line: view.active_line,
            is_playing: view.playback.is_playing,
            status: view.status.map(str::to_string),
        }
    }
}

#[derive(Debug)]
struct FollowView<'a> {
    playback: &'a Playback,
    lyrics: Option<&'a SyncedLyrics>,
    progress_ms: u64,
    active_line: Option<usize>,
    status: Option<&'a str>,
}

fn playback_progress_at(playback: &Playback, anchored_at: Instant, now: Instant) -> u64 {
    let elapsed_ms = if playback.is_playing {
        now.saturating_duration_since(anchored_at).as_millis() as u64
    } else {
        0
    };
    let progress = playback.progress_ms.saturating_add(elapsed_ms);
    playback
        .item
        .as_ref()
        .filter(|item| item.duration_ms > 0)
        .map_or(progress, |item| progress.min(item.duration_ms))
}

fn lyric_window(lines: &[LyricLine], active: usize, desired: usize) -> std::ops::Range<usize> {
    if lines.is_empty() || desired == 0 {
        return 0..0;
    }
    let desired = desired.min(lines.len());
    let before = desired / 2;
    let mut start = active.saturating_sub(before);
    if start + desired > lines.len() {
        start = lines.len().saturating_sub(desired);
    }
    start..(start + desired)
}

fn write_follow_table<W: Write>(
    writer: &mut W,
    view: &FollowView<'_>,
    lines: usize,
    clear_screen: bool,
) -> Result<()> {
    if clear_screen {
        write!(writer, "\x1B[2J\x1B[H")?;
    }
    let Some(item) = view.playback.item.as_ref() else {
        writeln!(writer, "No active track. Waiting for playback.")?;
        writer.flush()?;
        return Ok(());
    };
    writeln!(writer, "{} - {}", item.name, item.subtitle)?;
    writeln!(
        writer,
        "{}  {}",
        if view.playback.is_playing {
            "playing"
        } else {
            "paused"
        },
        format_duration(view.progress_ms)
    )?;
    if let Some(status) = view.status {
        writeln!(writer, "\n{status}")?;
        writer.flush()?;
        return Ok(());
    }
    let Some(lyrics) = view.lyrics else {
        writeln!(writer, "\nNo lyrics loaded yet.")?;
        writer.flush()?;
        return Ok(());
    };
    let active = view
        .active_line
        .unwrap_or(0)
        .min(lyrics.lines.len().saturating_sub(1));
    writeln!(writer)?;
    for index in lyric_window(&lyrics.lines, active, lines) {
        let marker = if index == active { ">" } else { " " };
        writeln!(writer, "{marker} {}", lyrics.lines[index].text)?;
    }
    writer.flush()?;
    Ok(())
}

fn write_follow_jsonl<W: Write>(writer: &mut W, view: &FollowView<'_>) -> Result<()> {
    let item = view.playback.item.as_ref();
    if let Some(status) = view.status {
        writeln!(
            writer,
            "{}",
            serde_json::json!({
                "event": "status",
                "track_uri": item.map(|item| item.uri.as_str()),
                "track_name": item.map(|item| item.name.as_str()),
                "artist": item.map(|item| item.subtitle.as_str()),
                "is_playing": view.playback.is_playing,
                "progress_ms": view.progress_ms,
                "message": status,
            })
        )?;
        writer.flush()?;
        return Ok(());
    }
    let Some((lyrics, active)) = view.lyrics.zip(view.active_line) else {
        return Ok(());
    };
    let Some(line) = lyrics.lines.get(active) else {
        return Ok(());
    };
    writeln!(
        writer,
        "{}",
        serde_json::json!({
            "event": "line",
            "track_uri": item.map(|item| item.uri.as_str()),
            "track_name": item.map(|item| item.name.as_str()),
            "artist": item.map(|item| item.subtitle.as_str()),
            "is_playing": view.playback.is_playing,
            "progress_ms": view.progress_ms,
            "line_index": active,
            "line_start_ms": line.start_ms,
            "text": line.text.as_str(),
            "is_rtl": line.is_rtl,
        })
    )?;
    writer.flush()?;
    Ok(())
}

fn format_duration(ms: u64) -> String {
    let total_seconds = ms / 1_000;
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    format!("{minutes:02}:{seconds:02}")
}

pub async fn ipc_refresh_media(format: OutputFormat) -> Result<()> {
    let playback = daemon_current_playback().await?.unwrap_or_default();
    let item = playback
        .item
        .context("no active track; start playback before refreshing media")?;

    let cover_art = match item.image_url.clone() {
        Some(url) => match daemon_request(Request::CoverArt { url }).await? {
            ResponseData::CoverArt {
                path,
                cache_hit,
                bytes,
                ..
            } => Some(output::MediaRefreshCover {
                path,
                cache_hit,
                bytes,
            }),
            _ => return unexpected_response(),
        },
        None => None,
    };

    let lyrics_data = daemon_request(Request::LyricsGet {
        track_uri: Some(item.uri.clone()),
        force_refresh: true,
    })
    .await?;
    let lyrics = match lyrics_data {
        ResponseData::Lyrics { lyrics, offset_ms } => output::MediaRefreshLyrics {
            found: lyrics.is_some(),
            lines: lyrics.as_ref().map_or(0, |lyrics| lyrics.lines.len()),
            offset_ms,
        },
        _ => return unexpected_response(),
    };

    output::print_media_refresh(
        &output::MediaRefreshOutput {
            track_uri: item.uri,
            track_name: item.name,
            cover_art,
            lyrics,
        },
        format,
    )
}

pub async fn ipc_sync(
    target: SyncTargetData,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    match target {
        SyncTargetData::All => router.require("synchronization", |caps| {
            caps.search.remote
                || !caps.library.read_kinds.is_empty()
                || caps.playlists.list
                || caps.catalog.recently_played
                || caps.transport.is_some()
        })?,
        SyncTargetData::Playback => router.require("playback synchronization", |caps| {
            caps.transport
                .as_ref()
                .is_some_and(|transport| transport.playback_state)
        })?,
        SyncTargetData::Queue => router.require("queue synchronization", |caps| {
            caps.transport
                .as_ref()
                .is_some_and(|transport| transport.queue_read)
        })?,
        SyncTargetData::Devices => router.require("device synchronization", |caps| {
            caps.transport
                .as_ref()
                .is_some_and(|transport| transport.devices)
        })?,
        SyncTargetData::Playlists => {
            router.require("playlist synchronization", |caps| caps.playlists.list)?
        }
        SyncTargetData::Recent => router.require("recent-play synchronization", |caps| {
            caps.catalog.recently_played
        })?,
        SyncTargetData::Library => router.require("library synchronization", |caps| {
            !caps.library.read_kinds.is_empty()
        })?,
    }
    match daemon_request(Request::Sync {
        target,
        provider: router.request_provider(),
    })
    .await?
    {
        ResponseData::Sync { summary } => output::print_sync_summary(&summary, format),
        _ => unexpected_response(),
    }
}

/// `spotuify theme [<name>|list|path]`. Everything comes from the daemon:
/// it is the only process that reads theme files, so the CLI stays free of
/// the config crate and can never disagree with the TUI about what exists.
pub async fn ipc_theme(name: Option<String>, format: OutputFormat) -> Result<()> {
    match name.as_deref().map(str::trim) {
        None => print_active_theme(format).await,
        Some("list") => {
            let (themes, active, _) = fetch_themes().await?;
            output::print_themes(&themes, &active, format)
        }
        Some("path") => {
            let (_, _, themes_dir) = fetch_themes().await?;
            output::print_themes_dir(&themes_dir, format)
        }
        Some(name) => {
            // The daemon owns validation: it is the surface that persists the
            // value, so a stale CLI can never write a theme it would reject.
            match daemon_request(Request::SetTheme {
                name: name.to_string(),
            })
            .await?
            {
                ResponseData::Ack { .. } => {}
                _ => return unexpected_response(),
            }
            // Read back rather than echo the argument: this prints the theme
            // the daemon actually resolved, user override and all.
            print_active_theme(format).await
        }
    }
}

async fn print_active_theme(format: OutputFormat) -> Result<()> {
    let (_, active, _) = fetch_themes().await?;
    output::print_theme(&active, format)
}

async fn fetch_themes() -> Result<(
    Vec<spotuify_core::ThemeSpec>,
    spotuify_core::ThemeSpec,
    String,
)> {
    match daemon_request(Request::ThemesList).await? {
        ResponseData::Themes {
            themes,
            active,
            themes_dir,
        } => Ok((themes, active, themes_dir)),
        _ => anyhow::bail!("unexpected response from daemon"),
    }
}

pub async fn ipc_viz(command: crate::VizCommand) -> Result<()> {
    match command {
        crate::VizCommand::Enable => print_ack(Request::SetVizEnabled { enabled: true }).await,
        crate::VizCommand::Disable => print_ack(Request::SetVizEnabled { enabled: false }).await,
        crate::VizCommand::Source { kind } => {
            print_ack(Request::SetVizSource { kind: kind.into() }).await
        }
        crate::VizCommand::Status { format } => {
            match daemon_request(Request::GetVizStatus).await? {
                data @ ResponseData::VizStatus { .. } => output::print_response_data(&data, format),
                _ => unexpected_response(),
            }
        }
        crate::VizCommand::Style { name, format } => viz_style(name, format).await,
        crate::VizCommand::Styles { format } => output::print_viz_styles(format),
    }
}

async fn viz_style(name: Option<String>, format: OutputFormat) -> Result<()> {
    let Some(name) = name else {
        return output::print_viz_style(&current_viz_style().await?, format);
    };
    let style = match name.trim() {
        "next" => spotuify_protocol::viz_style_step(&current_viz_style().await?, 1).to_string(),
        "prev" => spotuify_protocol::viz_style_step(&current_viz_style().await?, -1).to_string(),
        raw => raw.to_ascii_lowercase(),
    };
    // The daemon owns validation: it is the surface that persists the value,
    // so a stale CLI can never write a style the daemon would reject.
    match daemon_request(Request::SetVizStyle {
        style: style.clone(),
    })
    .await?
    {
        ResponseData::Ack { .. } => output::print_viz_style(&style, format),
        _ => unexpected_response(),
    }
}

async fn current_viz_style() -> Result<String> {
    match daemon_request(Request::GetVizStatus).await? {
        ResponseData::VizStatus { diagnostics } => Ok(diagnostics.style),
        _ => anyhow::bail!("unexpected response from daemon"),
    }
}

pub async fn ipc_mpris(command: crate::MprisCommand) -> Result<()> {
    match command {
        crate::MprisCommand::Status { format } => {
            match daemon_request(Request::GetDoctorReport).await? {
                ResponseData::DoctorReport { report } => {
                    let diagnostics = report
                        .system
                        .context("daemon did not return media-control diagnostics")?;
                    output::print_system_diagnostics(&diagnostics, format)
                }
                _ => unexpected_response(),
            }
        }
    }
}

pub async fn ipc_play_uri(uri: &str, provider: Option<String>, format: OutputFormat) -> Result<()> {
    ipc_play_uri_with_context(uri, None, provider, format).await
}

pub async fn ipc_play_uri_with_context(
    uri: &str,
    context_uri: Option<&str>,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    let target_kinds = if context_uri.is_some() {
        vec![MediaKind::Track, MediaKind::Episode]
    } else {
        playable_kinds()
    };
    let uri = router
        .resolve_and_require(uri, target_kinds, ResourceCapability::Playback)
        .await?;
    if context_uri.is_some() {
        let target = ResourceUri::parse(&uri)?;
        if !matches!(target.kind(), MediaKind::Track | MediaKind::Episode) {
            return Err(provider_error(
                spotuify_protocol::IpcErrorKind::InvalidRequest,
                "a playback context requires a track or episode target",
            ));
        }
    }
    let context_uri = match context_uri {
        None => None,
        Some(spotuify_protocol::LIKED_SONGS_CONTEXT) => {
            Some(spotuify_protocol::LIKED_SONGS_CONTEXT.to_string())
        }
        Some(context) => {
            let context_kinds = vec![
                MediaKind::Album,
                MediaKind::Artist,
                MediaKind::Playlist,
                MediaKind::Show,
            ];
            let context = router
                .resolve_required(context, context_kinds.clone())
                .await?;
            let target = ResourceUri::parse(&uri).map_err(|error| {
                provider_error(spotuify_protocol::IpcErrorKind::InvalidRequest, error)
            })?;
            let collection = ResourceUri::parse(&context).map_err(|error| {
                provider_error(spotuify_protocol::IpcErrorKind::InvalidRequest, error)
            })?;
            if !context_kinds.contains(&collection.kind()) {
                return Err(provider_error(
                    spotuify_protocol::IpcErrorKind::InvalidRequest,
                    format!(
                        "resolved context has kind `{}`, which is not allowed",
                        collection.kind()
                    ),
                ));
            }
            if target.scheme() != collection.scheme() {
                return Err(provider_error(
                    spotuify_protocol::IpcErrorKind::InvalidRequest,
                    "playback context and target must belong to the same provider",
                ));
            }
            router.require_resolved_capability(&context, ResourceCapability::Playback)?;
            Some(context)
        }
    };
    ipc_play_resolved_uri_with_context(&uri, context_uri, router.daemon_dedupes_mutations(), format)
        .await
}

/// Expose the daemon's target resolver as a first-class CLI surface. Prints the
/// resolved target, nothing when the input is not a recognized reference
/// (`TargetResolved { target: None }`), or propagates the provider's error.
pub async fn ipc_resolve(
    input: &str,
    kind: Option<MediaKind>,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    match daemon_request(Request::ResolveTarget {
        input: input.to_string(),
        provider: router.request_provider(),
        expected_kinds: kind.map(|kind| vec![kind]),
    })
    .await?
    {
        ResponseData::TargetResolved { target } => {
            output::print_resolved_target(target.as_ref(), format)
        }
        _ => unexpected_response(),
    }
}

async fn ipc_play_resolved_uri(
    uri: &str,
    daemon_dedupes: bool,
    format: OutputFormat,
) -> Result<()> {
    ipc_play_resolved_uri_with_context(uri, None, daemon_dedupes, format).await
}

async fn ipc_play_resolved_uri_with_context(
    uri: &str,
    context_uri: Option<String>,
    daemon_dedupes: bool,
    format: OutputFormat,
) -> Result<()> {
    match daemon_request_finalized(
        Request::PlaybackCommand {
            command: PlaybackCommand::PlayUri {
                uri: uri.to_string(),
                context_uri,
            },
        },
        daemon_dedupes,
    )
    .await?
    {
        ResponseData::Mutation { receipt } => {
            output::print_uri_receipt(&receipt.action, uri, &receipt.message, format)
        }
        _ => unexpected_response(),
    }
}

/// Issue a mutation and BLOCK until the daemon finalizes it, failing
/// with the daemon's error when the optimistic mutation later fails
/// upstream. Optimistic receipts otherwise report ok/exit-0 even when
/// the body 404s — fine interactively, wrong for scripts. Subscribes
/// BEFORE sending on one connection so a fast finalize can't be missed.
async fn daemon_request_finalized(request: Request, daemon_dedupes: bool) -> Result<ResponseData> {
    #[cfg(test)]
    if let Some(response) = test_daemon_response(&request) {
        let data = response?;
        let pending = matches!(
            &data,
            ResponseData::Mutation {
                receipt: spotuify_protocol::CommandReceipt {
                    status: Some(spotuify_protocol::ReceiptStatus::Pending),
                    ..
                }
            }
        );
        if pending && daemon_dedupes {
            if let Some(terminal) = test_daemon_response(&request) {
                return terminal_mutation_result(terminal?);
            }
        }
        return terminal_mutation_result(data);
    }
    spotuify_launcher::ensure_daemon_running().await?;
    let mut client = IpcClient::connect_with_source(OperationSource::Cli).await?;
    client.subscribe_events().await?;
    let mutation_id = mutation_id_for_request(&request);
    let response = client
        .request_with_mutation_id(request.clone(), mutation_id)
        .await?;
    let data = match response {
        Response::Ok { data } => data,
        Response::Error {
            kind: spotuify_protocol::IpcErrorKind::AuthRevoked,
            message,
            retryable,
            provider,
            detail,
            ..
        } if request.requires_mutation_id() => {
            return Err(anyhow::Error::new(DaemonRequestError::from_response(
                spotuify_protocol::IpcErrorKind::AuthRevoked,
                terminal_auth_revoked_message(&message, provider.as_ref()),
                retryable,
                provider,
                detail,
            )))
        }
        Response::Error {
            kind,
            message,
            retryable,
            provider,
            detail,
            ..
        } => {
            return Err(anyhow::Error::new(DaemonRequestError::from_response(
                kind, message, retryable, provider, detail,
            )))
        }
    };
    if let ResponseData::Mutation { receipt } = &data {
        match receipt.status {
            Some(spotuify_protocol::ReceiptStatus::Confirmed)
            | Some(spotuify_protocol::ReceiptStatus::Failed) => {
                return terminal_mutation_result(data)
            }
            Some(spotuify_protocol::ReceiptStatus::Pending) | None => {}
        }
    }
    let receipt_id = match &data {
        ResponseData::Mutation {
            receipt:
                spotuify_protocol::CommandReceipt {
                    receipt_id: Some(id),
                    ..
                },
        } => *id,
        // No receipt id (old daemon) or not a receipt-carrying
        // response; nothing to wait on.
        _ => return Ok(data),
    };
    // Only re-send the mutation (to refetch its terminal receipt or to poll)
    // when the daemon dedupes by mutation_id. A legacy daemon populates
    // receipt_id and emits MutationFinalized but has no dedup, so a replay
    // re-executes the write — wait on events only and patch from the event.
    let replay_id = mutation_id.filter(|_| daemon_dedupes);
    await_mutation_finalized(&mut client, &request, data, receipt_id, replay_id).await
}

/// Wait for the daemon's `MutationFinalized` event for `receipt_id` and return
/// the terminal receipt. When `replay_id` is set the daemon dedupes, so we can
/// safely re-send the mutation to fetch its authoritative terminal result and
/// poll while waiting; otherwise we patch the initial receipt from the event.
async fn await_mutation_finalized(
    client: &mut IpcClient,
    request: &Request,
    data: ResponseData,
    receipt_id: spotuify_protocol::ReceiptId,
    replay_id: Option<spotuify_protocol::MutationId>,
) -> Result<ResponseData> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut last_replay = std::time::Instant::now();
    loop {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("timed out waiting for the mutation to finalize");
        }
        match tokio::time::timeout(Duration::from_millis(100), client.next_event()).await {
            Ok(Ok(DaemonEvent::MutationFinalized {
                receipt_id: id,
                status,
                message,
            })) if id == receipt_id => {
                if let Some(id) = replay_id {
                    let response = client
                        .request_with_mutation_id(request.clone(), Some(id))
                        .await?;
                    let terminal = match response {
                        Response::Ok { data } => data,
                        Response::Error {
                            kind,
                            message,
                            retryable,
                            provider,
                            detail,
                            ..
                        } => {
                            let message = if kind == spotuify_protocol::IpcErrorKind::AuthRevoked
                                && request.requires_mutation_id()
                            {
                                terminal_auth_revoked_message(&message, provider.as_ref())
                            } else {
                                message
                            };
                            return Err(anyhow::Error::new(DaemonRequestError::from_response(
                                kind, message, retryable, provider, detail,
                            )));
                        }
                    };
                    return terminal_mutation_result(terminal);
                }
                let mut terminal = data;
                if let ResponseData::Mutation { receipt } = &mut terminal {
                    receipt.status = Some(status);
                    receipt.message = message;
                }
                return terminal_mutation_result(terminal);
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => {}
        }
        if last_replay.elapsed() >= Duration::from_millis(500) {
            last_replay = std::time::Instant::now();
            if let Some(id) = replay_id {
                if let Some(terminal) = replay_mutation_if_terminal(client, request, id).await? {
                    return terminal_mutation_result(terminal);
                }
            }
        }
    }
}

async fn replay_mutation_if_terminal(
    client: &mut IpcClient,
    request: &Request,
    mutation_id: spotuify_protocol::MutationId,
) -> Result<Option<ResponseData>> {
    let response = client
        .request_with_mutation_id_and_timeout(
            request.clone(),
            Some(mutation_id),
            Duration::from_secs(2),
        )
        .await?;
    let data = match response {
        Response::Ok { data } => data,
        Response::Error {
            kind,
            message,
            retryable,
            provider,
            detail,
            ..
        } => {
            let message = if kind == spotuify_protocol::IpcErrorKind::AuthRevoked
                && request.requires_mutation_id()
            {
                terminal_auth_revoked_message(&message, provider.as_ref())
            } else {
                message
            };
            return Err(anyhow::Error::new(DaemonRequestError::from_response(
                kind, message, retryable, provider, detail,
            )));
        }
    };
    let terminal = matches!(
        &data,
        ResponseData::Mutation {
            receipt: spotuify_protocol::CommandReceipt {
                status: Some(
                    spotuify_protocol::ReceiptStatus::Confirmed
                        | spotuify_protocol::ReceiptStatus::Failed
                ),
                ..
            }
        }
    );
    Ok(terminal.then_some(data))
}

fn terminal_mutation_result(data: ResponseData) -> Result<ResponseData> {
    if let ResponseData::Mutation { receipt } = &data {
        if receipt.status == Some(spotuify_protocol::ReceiptStatus::Failed) {
            let summary = receipt.error.as_ref();
            let kind = summary.map_or(spotuify_protocol::IpcErrorKind::Provider, |error| {
                error.kind
            });
            let provider = summary.and_then(|error| error.provider.clone());
            return Err(structured_daemon_error(
                kind,
                receipt.message.clone(),
                kind.is_retryable(),
                provider,
                summary.and_then(|error| error.detail.clone()),
                summary.and_then(|error| error.retry_after_secs),
                None,
                true,
            ));
        }
    }
    Ok(data)
}

/// Remove a track/album/etc. from the library. CLI parity for the
/// TUI's UnsaveSelection — there was no way to un-like from the CLI.
pub async fn ipc_unsave_target(
    target: &str,
    wait: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    let uri = router
        .resolve_and_require(
            target,
            vec![
                MediaKind::Track,
                MediaKind::Episode,
                MediaKind::Album,
                MediaKind::Show,
                MediaKind::Artist,
            ],
            ResourceCapability::LibraryUnsave,
        )
        .await?;
    // Artist unlike is an unfollow (Spotify follow_kinds), mirroring the TUI
    // (UnsaveSelection) and MCP bridge (library_unsave).
    let request = match ResourceUri::parse(&uri) {
        Ok(resource) if resource.kind() == MediaKind::Artist => {
            Request::ArtistUnfollow { artist: uri }
        }
        _ => Request::LibraryUnsave { uri },
    };
    let data = if wait {
        daemon_request_finalized(request, router.daemon_dedupes_mutations()).await?
    } else {
        daemon_request(request).await?
    };
    match data {
        ResponseData::Mutation { mut receipt } => {
            receipt.action = "unlike".to_string();
            output::print_basic_receipt(&receipt.action, &receipt.message, format)
        }
        _ => unexpected_response(),
    }
}

async fn print_ack(request: Request) -> Result<()> {
    print_ack_formatted(request, OutputFormat::Table).await
}

/// Format-aware ack: `--format json` must emit JSON on stdout — bare
/// prose under json/jsonl broke the stable-output contract for agents
/// parsing these commands.
async fn print_ack_formatted(request: Request, format: OutputFormat) -> Result<()> {
    match daemon_request(request).await? {
        ResponseData::Ack { message } => {
            match format {
                OutputFormat::Json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &serde_json::json!({ "ok": true, "message": message })
                        )?
                    );
                }
                OutputFormat::Jsonl => {
                    println!(
                        "{}",
                        serde_json::to_string(
                            &serde_json::json!({ "ok": true, "message": message })
                        )?
                    );
                }
                _ => println!("{message}"),
            }
            Ok(())
        }
        _ => unexpected_response(),
    }
}

pub async fn ipc_playback_command(action: PlaybackCommand, format: OutputFormat) -> Result<()> {
    let router = ProviderRouter::load(None).await?;
    print_mutation(
        daemon_request_finalized(
            Request::PlaybackCommand { command: action },
            router.daemon_dedupes_mutations(),
        )
        .await?,
        format,
    )
}

pub async fn daemon_current_playback() -> Result<Option<Playback>> {
    match daemon_request(Request::PlaybackGet).await? {
        ResponseData::Playback { playback } => Ok(Some(playback)),
        _ => unexpected_response(),
    }
}

pub async fn ipc_transfer(device: &str, format: OutputFormat) -> Result<()> {
    print_mutation(
        daemon_request(Request::DeviceTransfer {
            device: device.to_string(),
        })
        .await?,
        format,
    )
}

pub async fn ipc_playlist(command: crate::PlaylistCommand) -> Result<()> {
    match command {
        crate::PlaylistCommand::Plan { brief, format } => {
            let plan = crate::agent_playlists::build_playlist_plan(&brief)?;
            output::print_playlist_plan(&plan, format)
        }
        crate::PlaylistCommand::Create {
            name,
            from,
            dry_run,
            yes,
            provider,
            format,
        } => ipc_playlist_create(&name, &from, dry_run, yes, provider, format).await,
        crate::PlaylistCommand::Tracks {
            playlist,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let playlist =
                daemon_playlist_target(&playlist, &router, ResourceCapability::PlaylistItems)
                    .await?;
            match daemon_request(Request::PlaylistTracks {
                playlist,
                wait: true,
                provider: router.request_provider(),
            })
            .await?
            {
                ResponseData::MediaItems { items } => output::print_media_items(&items, format),
                _ => unexpected_response(),
            }
        }
        crate::PlaylistCommand::Play {
            playlist,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let playlist =
                daemon_playlist_target(&playlist, &router, ResourceCapability::Playback).await?;
            ipc_play_resolved_uri(&playlist, router.daemon_dedupes_mutations(), format).await
        }
        crate::PlaylistCommand::Add {
            playlist,
            uris,
            ids,
            dry_run,
            yes,
            provider,
            format,
        } => ipc_playlist_add(&playlist, uris, ids, dry_run, yes, provider, format).await,
        crate::PlaylistCommand::Remove {
            playlist,
            uris,
            ids,
            dry_run,
            yes,
            provider,
            format,
        } => ipc_playlist_remove(&playlist, uris, ids, dry_run, yes, provider, format).await,
        crate::PlaylistCommand::RemoveAt {
            playlist,
            rows,
            dry_run,
            yes,
            provider,
            format,
        } => ipc_playlist_remove_at(&playlist, rows, dry_run, yes, provider, format).await,
        crate::PlaylistCommand::AddCurrent {
            playlist,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let playlist = daemon_playlist(&playlist, &router).await?;
            let item = match daemon_request(Request::PlaybackGet).await? {
                ResponseData::Playback { playback } => {
                    playback.item.context("nothing is playing")?
                }
                _ => return unexpected_response(),
            };
            let item_uri = router
                .resolve_required(&item.uri, vec![MediaKind::Track, MediaKind::Episode])
                .await?;
            router.require_resolved_capability(&playlist.id, ResourceCapability::PlaylistAdd)?;
            print_mutation(
                daemon_request_finalized(
                    Request::PlaylistAddItems {
                        playlist: playlist.id,
                        uris: vec![item_uri],
                        provider: router.request_provider(),
                    },
                    router.daemon_dedupes_mutations(),
                )
                .await?,
                format,
            )
        }
        crate::PlaylistCommand::Unfollow {
            playlist,
            dry_run,
            yes,
            provider,
            format,
        } => ipc_playlist_unfollow(&playlist, dry_run, yes, provider, format).await,
        crate::PlaylistCommand::SetImage {
            playlist,
            file,
            provider,
            format,
        } => ipc_playlist_set_image(&playlist, &file, provider, format).await,
    }
}

async fn ipc_playlist_set_image(
    playlist: &str,
    file: &Path,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    use base64::Engine as _;

    // The current image-upload contract accepts JPEG and caps the base64 body at
    // 256 KB. Reading raw bytes ~ 192 KB roughly produces a 256 KB
    // encoded payload (base64 inflates by 4/3). Reject early so we
    // don't hand the daemon a payload the provider will refuse anyway.
    const MAX_RAW_BYTES: usize = 192 * 1024;
    const MAX_ENCODED_BYTES: usize = 256 * 1024;

    let raw = if file == Path::new("-") {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("failed to read JPEG bytes from stdin")?;
        buf
    } else {
        std::fs::read(file).with_context(|| format!("failed to read {}", file.display()))?
    };
    if raw.is_empty() {
        anyhow::bail!("playlist set-image: input file is empty");
    }
    // Sniff the JPEG SOI marker (FF D8 FF) before
    // we ship a non-JPEG that the daemon would round-trip just to get a
    // 400 back.
    if raw.len() < 3 || raw[0] != 0xff || raw[1] != 0xd8 || raw[2] != 0xff {
        anyhow::bail!(
            "playlist set-image: {} does not start with a JPEG SOI marker (FF D8 FF)",
            file.display()
        );
    }
    if raw.len() > MAX_RAW_BYTES {
        anyhow::bail!(
            "playlist set-image: {} is {} bytes; encoded payload would exceed the provider's 256 KB cap. Re-export at a smaller size.",
            file.display(),
            raw.len()
        );
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
    if encoded.len() > MAX_ENCODED_BYTES {
        anyhow::bail!(
            "playlist set-image: encoded image is {} bytes, exceeds the provider's 256 KB cap",
            encoded.len()
        );
    }

    let router = ProviderRouter::load(provider).await?;
    let resolved =
        daemon_playlist_and_require(playlist, &router, ResourceCapability::PlaylistImage).await?;
    print_mutation(
        daemon_request(Request::PlaylistSetImage {
            playlist: resolved.id.clone(),
            image_base64: encoded,
            provider: router.request_provider(),
        })
        .await?,
        format,
    )
}

async fn ipc_playlist_unfollow(
    playlist: &str,
    dry_run: bool,
    yes: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    let resolved =
        daemon_playlist_and_require(playlist, &router, ResourceCapability::PlaylistUnfollow)
            .await?;
    if dry_run {
        return output::print_playlists(std::slice::from_ref(&resolved), format);
    }
    if !yes {
        confirm_playlist_unfollow(&resolved)?;
    }
    print_mutation(
        daemon_request_finalized(
            Request::PlaylistUnfollow {
                playlist: resolved.id.clone(),
                provider: router.request_provider(),
            },
            router.daemon_dedupes_mutations(),
        )
        .await?,
        format,
    )
}

fn confirm_playlist_unfollow(playlist: &Playlist) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!("Confirmation required for `playlist unfollow`. Re-run with --yes.");
    }
    println!(
        "Unfollow `{}` ({})? This removes it from your library and is not reversible.",
        playlist.name, playlist.id
    );
    print!("Continue? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Ok(());
    }
    anyhow::bail!("Aborted")
}

async fn ipc_playlist_create(
    name: &str,
    from: &Path,
    dry_run: bool,
    yes: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let candidates = read_playlist_candidates(from).map_err(|error| {
        provider_error(
            spotuify_protocol::IpcErrorKind::InvalidRequest,
            format!("Invalid --from JSONL. {error:#}"),
        )
    })?;
    let router = ProviderRouter::load(provider).await?;
    router.require("playlist creation", |caps| caps.playlists.create)?;
    crate::agent_playlists::ensure_playlist_create_allowed(dry_run, yes)?;
    let mut preview = crate::agent_playlists::build_playlist_preview(name, &candidates);
    let uris = preview.mutation.add_uris.clone();
    let uris = router.resolve_many(uris, vec![MediaKind::Track]).await?;
    if dry_run {
        match daemon_request(Request::PlaylistCreatePreview {
            name: name.to_string(),
            description: None,
            uris: uris.clone(),
            provider: router.request_provider(),
        })
        .await
        {
            Ok(ResponseData::Playlists { playlists }) if playlists.is_empty() => {}
            Ok(_) => return unexpected_response(),
            Err(error) if is_catalog_compat_error(&error) => {}
            Err(error) => return Err(error),
        }
        for (track, uri) in preview.tracks.iter_mut().zip(&uris) {
            if track.name == track.uri || track.name.is_empty() || track.subtitle.is_empty() {
                let provider = router.provider_for_resource(uri)?;
                if let Ok(ResponseData::SearchResults { items }) = daemon_request(Request::Search {
                    query: uri.clone(),
                    scope: SearchScopeData::Track,
                    source: SearchSourceData::Local,
                    limit: 20,
                    provider,
                    kinds: None,
                    sort: None,
                })
                .await
                {
                    if let Some(item) = items.into_iter().find(|item| item.uri == *uri) {
                        if track.name == track.uri || track.name.is_empty() {
                            track.name = item.name;
                        }
                        if track.subtitle.is_empty() {
                            track.subtitle = item.subtitle;
                        }
                    }
                }
            }
            track.uri.clone_from(uri);
        }
        preview.mutation.add_uris = uris;
        return output::print_playlist_preview(&preview, format);
    }
    if uris.is_empty() {
        anyhow::bail!("no resolved track URIs to add");
    }
    match daemon_request(Request::PlaylistCreate {
        name: name.to_string(),
        description: None,
        uris,
        provider: router.request_provider(),
    })
    .await?
    {
        ResponseData::PlaylistCreate { receipt } => {
            output::print_playlist_create_receipt(&receipt, format)
        }
        _ => unexpected_response(),
    }
}

fn read_playlist_candidates(
    from: &Path,
) -> Result<Vec<crate::agent_playlists::ResolvedTrackCandidate>> {
    let raw = read_input(from)?;
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim_start();
        if !line.is_empty() && !line.starts_with('{') {
            anyhow::bail!("Expected a candidate object on line {}.", index + 1);
        }
    }
    crate::agent_playlists::parse_candidates_jsonl(&raw)
}

pub async fn ipc_library(command: crate::LibraryCommand) -> Result<()> {
    let (request, format) = match command {
        crate::LibraryCommand::Tracks {
            limit,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            router.require("library listing", |caps| {
                !caps.library.read_kinds.is_empty()
            })?;
            let items =
                collect_library_tracks(limit, router.request_provider(), daemon_request).await?;
            return output::print_media_items(&items, format);
        }
        crate::LibraryCommand::SavedTracks {
            limit,
            offset,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            router.require("saved-track listing", |caps| {
                caps.library.can_read(&MediaKind::Track)
            })?;
            (
                Request::SavedTracks {
                    limit,
                    offset,
                    provider: router.request_provider(),
                },
                format,
            )
        }
        crate::LibraryCommand::Shows {
            limit,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            router.require("saved-show listing", |caps| {
                caps.library.can_read(&MediaKind::Show)
            })?;
            (
                Request::SavedShows {
                    limit,
                    provider: router.request_provider(),
                },
                format,
            )
        }
    };
    match daemon_request(request).await? {
        ResponseData::MediaItems { items } => output::print_media_items(&items, format),
        // Saved tracks now answer with a paged variant carrying `total`; the
        // CLI keeps printing the page's items so its output stays stable.
        ResponseData::SavedTracksPage { items, .. } => output::print_media_items(&items, format),
        _ => unexpected_response(),
    }
}

async fn collect_library_tracks(
    limit: u32,
    provider: Option<ProviderId>,
    mut request: impl AsyncFnMut(Request) -> Result<ResponseData>,
) -> Result<Vec<MediaItem>> {
    use spotuify_protocol::ipc_client::{LIBRARY_LIST_FRAME_ERROR, LIBRARY_LIST_PAGE_LIMIT};

    let mut items: Vec<MediaItem> = Vec::new();
    let mut offset = 0;
    let mut page_size = LIBRARY_LIST_PAGE_LIMIT;
    while offset < limit {
        let page_limit = page_size.min(limit - offset);
        let response = request(Request::LibraryList {
            limit: page_limit,
            offset,
            provider: provider.clone(),
        })
        .await;
        let page = match response {
            Ok(ResponseData::MediaItems { items }) => items,
            Ok(_) => return unexpected_response(),
            Err(err)
                if page_limit > 1
                    && err.downcast_ref::<DaemonRequestError>().is_some_and(|err| {
                        err.kind == spotuify_protocol::IpcErrorKind::InvalidRequest
                            && err.message.contains(LIBRARY_LIST_FRAME_ERROR)
                    }) =>
            {
                page_size = page_limit / 2;
                continue;
            }
            Err(err) => return Err(err),
        };

        if offset > 0
            && page
                .first()
                .zip(items.first())
                .is_some_and(|(new, first)| new.uri == first.uri)
        {
            anyhow::bail!("LibraryList repeated its first page. If the daemon predates pagination, restart it with `spotuify daemon restart`.");
        }
        let received = u32::try_from(page.len())?;
        anyhow::ensure!(
            received <= page_limit,
            "LibraryList returned more items than requested"
        );
        items.extend(page);
        offset += received;
        if received < page_limit {
            break;
        }
    }
    Ok(items)
}

pub async fn ipc_show(command: crate::ShowCommand) -> Result<()> {
    let crate::ShowCommand::Episodes {
        show,
        limit,
        offset,
        provider,
        format,
    } = command;
    let router = ProviderRouter::load(provider).await?;
    let show = router
        .resolve_and_require(
            &show,
            vec![MediaKind::Show],
            ResourceCapability::ShowEpisodes,
        )
        .await?;
    match daemon_request(Request::ShowEpisodes {
        show,
        limit,
        offset,
    })
    .await?
    {
        ResponseData::MediaItems { items } => output::print_media_items(&items, format),
        _ => unexpected_response(),
    }
}

pub async fn ipc_album(command: crate::AlbumCommand) -> Result<()> {
    let crate::AlbumCommand::Tracks {
        album,
        provider,
        format,
    } = command;
    let router = ProviderRouter::load(provider).await?;
    let album = router
        .resolve_and_require(
            &album,
            vec![MediaKind::Album],
            ResourceCapability::AlbumTracks,
        )
        .await?;
    match daemon_request(Request::AlbumTracks { album }).await? {
        ResponseData::MediaItems { items } => output::print_media_items(&items, format),
        _ => unexpected_response(),
    }
}

/// Listening history grouped into sessions (or flattened to a chronological
/// track list with `--flat`). Merges local and provider-reported plays.
pub async fn ipc_history(limit: u32, flat: bool, format: OutputFormat) -> Result<()> {
    match daemon_request(Request::ListenSessions { limit }).await? {
        ResponseData::ListenSessions { sessions } => {
            if flat {
                let tracks: Vec<_> = sessions.into_iter().flat_map(|s| s.tracks).collect();
                output::print_media_items(&tracks, format)
            } else {
                output::print_listen_sessions(&sessions, format)
            }
        }
        _ => unexpected_response(),
    }
}

/// The cross-show episode feed: a flat, date-ordered list of episodes from all
/// followed podcasts.
pub async fn ipc_episodes(
    limit: u32,
    sort: spotuify_protocol::EpisodeSort,
    refresh: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    router.require("episode feed", |caps| {
        caps.catalog.show_episodes && caps.library.can_read(&MediaKind::Show)
    })?;
    match daemon_request(Request::EpisodeFeed {
        limit,
        sort,
        refresh,
        provider: router.request_provider(),
    })
    .await?
    {
        ResponseData::MediaItems { items } => output::print_media_items(&items, format),
        _ => unexpected_response(),
    }
}

/// Report whether a newer spotuify release exists and how to upgrade.
pub async fn ipc_update(force: bool, format: OutputFormat) -> Result<()> {
    match daemon_request(Request::CheckUpdate { force }).await? {
        ResponseData::UpdateStatus {
            update_available,
            current_version,
            latest_version,
            release_url,
            upgrade,
            checked_at_ms,
        } => output::print_update_status(
            update_available,
            &current_version,
            latest_version.as_deref(),
            release_url.as_deref(),
            &upgrade,
            checked_at_ms,
            format,
        ),
        _ => unexpected_response(),
    }
}

pub async fn ipc_artist(command: crate::ArtistCommand) -> Result<()> {
    match command {
        crate::ArtistCommand::Albums {
            artist,
            library_only,
            groups,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let artist = router
                .resolve_and_require(
                    &artist,
                    vec![MediaKind::Artist],
                    ResourceCapability::ArtistAlbums,
                )
                .await?;
            match daemon_request(Request::ArtistAlbums { artist }).await? {
                ResponseData::MediaItems { mut items } => {
                    // The daemon returns the full tagged discography; the toggle
                    // and group filters are applied client-side (no refetch).
                    if library_only {
                        items.retain(|item| item.in_library == Some(true));
                    }
                    if !groups.is_empty() {
                        let allowed: Vec<&str> = groups.iter().map(|g| g.as_api_str()).collect();
                        items.retain(|item| {
                            item.album_group
                                .as_ref()
                                .map(|group| group.as_str())
                                .is_some_and(|group| allowed.contains(&group))
                        });
                    }
                    output::print_discography(&items, format)
                }
                _ => unexpected_response(),
            }
        }
        crate::ArtistCommand::Followed { provider, format } => {
            let router = ProviderRouter::load(provider).await?;
            router.require("followed-artist listing", |caps| {
                caps.library.can_read(&MediaKind::Artist)
            })?;
            match daemon_request(Request::FollowedArtists {
                limit: 500,
                provider: router.request_provider(),
            })
            .await?
            {
                ResponseData::MediaItems { items } => output::print_media_items(&items, format),
                _ => unexpected_response(),
            }
        }
        crate::ArtistCommand::Follow {
            artist,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let artist = router
                .resolve_and_require(
                    &artist,
                    vec![MediaKind::Artist],
                    ResourceCapability::ArtistFollow,
                )
                .await?;
            let data = daemon_request(Request::ArtistFollow { artist }).await?;
            print_mutation(data, format)
        }
        crate::ArtistCommand::Unfollow {
            artist,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let artist = router
                .resolve_and_require(
                    &artist,
                    vec![MediaKind::Artist],
                    ResourceCapability::ArtistFollow,
                )
                .await?;
            let data = daemon_request(Request::ArtistUnfollow { artist }).await?;
            print_mutation(data, format)
        }
        crate::ArtistCommand::TopTracks {
            artist,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let artist = router
                .resolve_and_require(
                    &artist,
                    vec![MediaKind::Artist],
                    ResourceCapability::ArtistTopTracks,
                )
                .await?;
            match daemon_request(Request::ArtistTopTracks { artist }).await? {
                ResponseData::MediaItems { items } => output::print_media_items(&items, format),
                _ => unexpected_response(),
            }
        }
        crate::ArtistCommand::Related {
            artist,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let artist = router
                .resolve_and_require(
                    &artist,
                    vec![MediaKind::Artist],
                    ResourceCapability::RelatedArtists,
                )
                .await?;
            match daemon_request(Request::RelatedArtists { artist }).await? {
                ResponseData::MediaItems { items } => output::print_media_items(&items, format),
                _ => unexpected_response(),
            }
        }
    }
}

pub async fn ipc_radio(command: crate::RadioCommand) -> Result<()> {
    match command {
        crate::RadioCommand::Start {
            seed,
            dry_run,
            provider,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let seed_uri = router
                .resolve_required(
                    &seed,
                    vec![
                        MediaKind::Track,
                        MediaKind::Artist,
                        MediaKind::Album,
                        MediaKind::Playlist,
                    ],
                )
                .await?;
            router.require_radio_start(&seed_uri, dry_run)?;
            let request = Request::RadioStart { seed_uri, dry_run };
            let response = if dry_run {
                daemon_request(request).await?
            } else {
                daemon_request_finalized(request, router.daemon_dedupes_mutations()).await?
            };
            match response {
                ResponseData::MediaItems { items } => output::print_media_items(&items, format),
                ResponseData::Mutation { receipt } if !dry_run => {
                    output::print_basic_receipt(&receipt.action, &receipt.message, format)
                }
                _ => unexpected_response(),
            }
        }
    }
}

pub async fn ipc_reminder(command: crate::ReminderCommand) -> Result<()> {
    match command {
        crate::ReminderCommand::Create {
            uri,
            provider,
            at,
            repeat,
            message,
            format,
        } => {
            let router = ProviderRouter::load(provider).await?;
            let uri = router
                .resolve_required(
                    &uri,
                    vec![
                        MediaKind::Track,
                        MediaKind::Episode,
                        MediaKind::Album,
                        MediaKind::Artist,
                        MediaKind::Playlist,
                        MediaKind::Show,
                    ],
                )
                .await?;
            let anchor_at_ms = parse_when(&at)?;
            let recurrence = spotuify_core::Recurrence::parse(&repeat).ok_or_else(|| {
                anyhow::anyhow!("invalid --repeat '{repeat}' (none|daily|weekly|monthly)")
            })?;
            match daemon_request(Request::ReminderCreate {
                media_uri: uri,
                anchor_at_ms,
                recurrence,
                tz: local_timezone_name(),
                message,
            })
            .await?
            {
                ResponseData::ReminderCreated { reminder } => {
                    if reminder.anchor_at_ms < reminder.created_at_ms {
                        if reminder.recurrence.is_recurring() {
                            eprintln!("Warning: --at is in the past. The reminder will trigger at the next scheduled occurrence.");
                        } else {
                            eprintln!("Warning: --at is in the past. The reminder will trigger immediately.");
                        }
                    }
                    output::print_reminders(std::slice::from_ref(&reminder), format)
                }
                _ => unexpected_response(),
            }
        }
        crate::ReminderCommand::List { all, format } => {
            match daemon_request(Request::RemindersList {
                include_inactive: all,
            })
            .await?
            {
                ResponseData::Reminders { reminders } => {
                    output::print_reminders(&reminders, format)
                }
                _ => unexpected_response(),
            }
        }
        crate::ReminderCommand::Cancel { id, format } => {
            print_ack_formatted(Request::ReminderCancel { id }, format).await
        }
    }
}

pub async fn ipc_speed(rate: Option<String>, format: OutputFormat) -> Result<()> {
    use spotuify_core::PlaybackSpeed;
    let request = match rate.as_deref().map(str::trim) {
        None => Request::PlaybackSpeedGet,
        Some(step @ ("+" | "-")) => {
            let current = match daemon_request(Request::PlaybackSpeedGet).await? {
                ResponseData::PlaybackSpeed { speed, .. } => speed,
                _ => return unexpected_response(),
            };
            let speed = if step == "+" {
                current.faster()
            } else {
                current.slower()
            };
            Request::PlaybackSpeedSet { speed }
        }
        Some(raw) => {
            let speed = PlaybackSpeed::parse(raw).ok_or_else(|| {
                anyhow::anyhow!("invalid speed `{raw}`; try 1.5, 1.5x, 150%, + or -")
            })?;
            Request::PlaybackSpeedSet { speed }
        }
    };
    match daemon_request(request).await? {
        ResponseData::PlaybackSpeed {
            speed,
            effective,
            applied,
        } => output::print_playback_speed(speed, effective, applied, format),
        _ => unexpected_response(),
    }
}

/// `spotuify eq [PRESET|presets] [--band I DB]... [--reset]`.
///
/// Reading is a bare `eq-get`; every mutation is one `eq-set`, so a run of
/// `--band` flags lands as a single curve rather than N daemon round trips.
pub async fn ipc_eq(
    preset: Option<String>,
    band: Vec<String>,
    reset: bool,
    format: OutputFormat,
) -> Result<()> {
    use spotuify_core::EqSettings;

    if preset.as_deref().is_some_and(|arg| arg == "presets") {
        if !band.is_empty() || reset {
            anyhow::bail!("`eq presets` only lists presets; it takes no other flags");
        }
        return output::print_eq_presets(format);
    }
    let bands = parse_eq_band_flags(&band)?;
    if reset && (preset.is_some() || !bands.is_empty()) {
        anyhow::bail!("`--reset` is exclusive; drop the preset and `--band` flags");
    }
    if preset.is_some() && !bands.is_empty() {
        anyhow::bail!("pass a preset or `--band` gains, not both");
    }

    let request = if reset {
        Request::EqSet {
            preset: Some("Flat".to_string()),
            bands: None,
        }
    } else if let Some(preset) = preset {
        if EqSettings::from_preset(&preset).is_none() {
            let known = spotuify_core::EQ_PRESETS
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!("unknown eq preset `{preset}`; try one of: {known}");
        }
        Request::EqSet {
            preset: Some(preset),
            bands: None,
        }
    } else if bands.is_empty() {
        Request::EqGet
    } else {
        // Bands are edits to the live curve, so read it first — otherwise
        // `--band 0 6` would silently zero the other nine.
        let current = match daemon_request(Request::EqGet).await? {
            ResponseData::Eq { settings, .. } => settings,
            _ => return unexpected_response(),
        };
        let edited = bands.into_iter().fold(current, |settings, (index, db)| {
            settings.with_band(index, db)
        });
        Request::EqSet {
            preset: None,
            bands: Some(edited.bands()),
        }
    };

    match daemon_request(request).await? {
        ResponseData::Eq {
            settings,
            applied,
            limiting_db,
        } => output::print_eq(&settings, applied, limiting_db, format),
        _ => unexpected_response(),
    }
}

/// `--band` arrives flattened (`["0", "6", "4", "-3"]`) because clap appends
/// each 2-value occurrence to one Vec.
fn parse_eq_band_flags(band: &[String]) -> Result<Vec<(usize, f32)>> {
    band.chunks(2)
        .map(|pair| {
            let [index, db] = pair else {
                anyhow::bail!("--band takes an index and a gain, e.g. `--band 4 -3`");
            };
            let index: usize = index
                .parse()
                .ok()
                .filter(|index| *index < spotuify_core::EQ_BAND_COUNT)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "band index must be 0-{}, got `{index}`",
                        spotuify_core::EQ_BAND_COUNT - 1
                    )
                })?;
            let parsed: f32 = db
                .parse()
                .ok()
                .filter(|db: &f32| db.is_finite())
                .ok_or_else(|| anyhow::anyhow!("band gain must be a number in dB, got `{db}`"))?;
            // Clamping `100` to `12` would report success for a request we
            // did not honour. The TUI's +/-1 stepping clamps; a named value
            // does not.
            let limit = f32::from(spotuify_core::EQ_MAX_TENTHS) / 10.0;
            if parsed.abs() > limit {
                anyhow::bail!("band gain must be between -{limit} and +{limit} dB, got `{db}`");
            }
            let db = parsed;
            Ok((index, db))
        })
        .collect()
}

pub async fn ipc_bookmark(command: crate::BookmarkCommand) -> Result<()> {
    use crate::BookmarkCommand as B;
    match command {
        B::Add {
            note,
            uri,
            at,
            provider,
            format,
        } => {
            let media_uri = match uri {
                Some(uri) => Some(resolve_bookmark_uri(uri, provider).await?),
                None => None,
            };
            let position_ms = at
                .as_deref()
                .map(selection::parse_position_ms)
                .transpose()?;
            match daemon_request(Request::BookmarkCreate {
                media_uri,
                position_ms,
                note,
            })
            .await?
            {
                ResponseData::BookmarkCreated { bookmark } => {
                    output::print_bookmarks(std::slice::from_ref(&bookmark), format)
                }
                _ => unexpected_response(),
            }
        }
        B::List {
            uri,
            current,
            provider,
            format,
        } => {
            let media_uri = if current {
                match daemon_request(Request::PlaybackGet).await? {
                    ResponseData::Playback { playback } => {
                        let Some(item) = playback.item else {
                            anyhow::bail!("nothing is playing");
                        };
                        Some(item.uri)
                    }
                    _ => return unexpected_response(),
                }
            } else {
                match uri {
                    Some(uri) => Some(resolve_bookmark_uri(uri, provider).await?),
                    None => None,
                }
            };
            match daemon_request(Request::BookmarksList { media_uri }).await? {
                ResponseData::Bookmarks { bookmarks } => {
                    output::print_bookmarks(&bookmarks, format)
                }
                _ => unexpected_response(),
            }
        }
        B::Note { id, note, format } => {
            print_ack_formatted(Request::BookmarkUpdate { id, note }, format).await
        }
        B::Delete { id, format } => {
            print_ack_formatted(Request::BookmarkDelete { id }, format).await
        }
        B::Play { id, format } => print_ack_formatted(Request::BookmarkPlay { id }, format).await,
    }
}

async fn resolve_bookmark_uri(uri: String, provider: Option<String>) -> Result<String> {
    let router = ProviderRouter::load(provider).await?;
    router
        .resolve_required(&uri, vec![MediaKind::Track, MediaKind::Episode])
        .await
}

pub async fn ipc_notifications(command: crate::NotificationCommand) -> Result<()> {
    use spotuify_protocol::NotificationAction as NA;
    match command {
        crate::NotificationCommand::List { all, format } => {
            match daemon_request(Request::NotificationsList {
                include_archived: all,
            })
            .await?
            {
                ResponseData::Notifications { notifications } => {
                    output::print_notifications(&notifications, format)
                }
                _ => unexpected_response(),
            }
        }
        crate::NotificationCommand::Play { id, format } => {
            print_ack_formatted(
                Request::NotificationAct {
                    id,
                    action: NA::Play,
                    snooze_until_ms: None,
                },
                format,
            )
            .await
        }
        crate::NotificationCommand::Queue { id, format } => {
            print_ack_formatted(
                Request::NotificationAct {
                    id,
                    action: NA::Queue,
                    snooze_until_ms: None,
                },
                format,
            )
            .await
        }
        crate::NotificationCommand::Dismiss { id, format } => {
            print_ack_formatted(
                Request::NotificationAct {
                    id,
                    action: NA::Dismiss,
                    snooze_until_ms: None,
                },
                format,
            )
            .await
        }
        crate::NotificationCommand::Snooze {
            id,
            snooze_for,
            format,
        } => {
            let dur = snooze_for
                .as_deref()
                .map(parse_duration_ms)
                .transpose()?
                .unwrap_or(3_600_000);
            print_ack_formatted(
                Request::NotificationAct {
                    id,
                    action: NA::Snooze,
                    snooze_until_ms: Some(spotuify_core::now_ms() + dur),
                },
                format,
            )
            .await
        }
    }
}

/// Parse a `--at` value: `+2h`/`+30m`/`+3d`/`+1w`/`+45s`, `now`, `tomorrow`, or
/// an ISO-8601 datetime. Offsets/keywords are relative to local now; the result
/// is an absolute Unix epoch (ms).
fn parse_when(input: &str) -> Result<i64> {
    let s = input.trim();
    let now = chrono::Local::now();
    if let Some(rest) = s.strip_prefix('+') {
        return Ok(now.timestamp_millis() + parse_duration_ms(rest)?);
    }
    match s.to_ascii_lowercase().as_str() {
        "now" => return Ok(now.timestamp_millis()),
        "tomorrow" => return Ok((now + chrono::Duration::days(1)).timestamp_millis()),
        _ => {}
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.timestamp_millis());
    }
    // Date-only ISO ("2026-07-01") — the help has always advertised
    // ISO-8601 but only full datetimes parsed. Interpret as local 09:00
    // (a reminder at midnight is never what anyone meant).
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        use chrono::TimeZone as _;
        let at = date.and_hms_opt(9, 0, 0).unwrap_or_default();
        if let Some(local) = chrono::Local.from_local_datetime(&at).earliest() {
            return Ok(local.timestamp_millis());
        }
    }
    anyhow::bail!("could not parse --at '{input}'; use +2h / +3d / +1w / tomorrow / ISO-8601")
}

/// The machine's IANA timezone name (recurring reminders anchored to
/// hardcoded UTC drifted by an hour across every DST change).
fn local_timezone_name() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".to_string())
}

/// Parse a bare duration like `15m`, `1h`, `4h`, `1d`, `1w`, `45s` into ms.
fn parse_duration_ms(input: &str) -> Result<i64> {
    let s = input.trim().trim_start_matches('+');
    if s.len() < 2 {
        anyhow::bail!("bad duration '{input}'");
    }
    let (num, unit) = s.split_at(s.len() - 1);
    let n: i64 = num
        .parse()
        .with_context(|| format!("bad duration number in '{input}'"))?;
    let ms = match unit {
        "s" => n * 1_000,
        "m" => n * 60_000,
        "h" => n * 3_600_000,
        "d" => n * 86_400_000,
        "w" => n * 604_800_000,
        other => anyhow::bail!("unknown duration unit '{other}' (use s/m/h/d/w)"),
    };
    Ok(ms)
}

pub async fn ipc_save_target(
    action: &str,
    target: &str,
    wait: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let router = ProviderRouter::load(provider).await?;
    let current = target.eq_ignore_ascii_case("current");
    let uri = if current {
        let item = match daemon_request(Request::PlaybackGet).await? {
            ResponseData::Playback { playback } => playback.item.context("nothing is playing")?,
            _ => return unexpected_response(),
        };
        router
            .resolve_and_require(
                &item.uri,
                vec![MediaKind::Track, MediaKind::Episode],
                ResourceCapability::LibrarySave,
            )
            .await?
    } else {
        router
            .resolve_and_require(
                target,
                vec![
                    MediaKind::Track,
                    MediaKind::Episode,
                    MediaKind::Album,
                    MediaKind::Show,
                    MediaKind::Artist,
                ],
                ResourceCapability::LibrarySave,
            )
            .await?
    };
    // Artist saves are follows in provider terms: Spotify puts Artist in
    // follow_kinds, not save_kinds. Route artist URIs to ArtistFollow,
    // mirroring the TUI (LikeSelection) and MCP bridge (library_save).
    let request = match ResourceUri::parse(&uri) {
        Ok(resource) if resource.kind() == MediaKind::Artist => {
            Request::ArtistFollow { artist: uri }
        }
        _ => Request::LibrarySave {
            // `current` means the item observed for this invocation. Pinning its
            // canonical URI prevents a track/provider change between IPC calls
            // from mutating a different provider than the one just validated.
            uri: Some(uri),
            current: false,
        },
    };
    let data = if wait {
        daemon_request_finalized(request, router.daemon_dedupes_mutations()).await?
    } else {
        daemon_request(request).await?
    };
    match data {
        ResponseData::Mutation { mut receipt } => {
            receipt.action = action.to_string();
            output::print_basic_receipt(&receipt.action, &receipt.message, format)
        }
        _ => unexpected_response(),
    }
}

fn print_mutation(data: ResponseData, format: OutputFormat) -> Result<()> {
    match data {
        ResponseData::Mutation { receipt } => {
            output::print_basic_receipt(&receipt.action, &receipt.message, format)
        }
        _ => unexpected_response(),
    }
}

async fn ipc_queue_add(
    uris: Vec<String>,
    ids: Option<PathBuf>,
    search: Option<String>,
    many: bool,
    wait: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    // Validate the local target selection before any daemon contact so a
    // missing target stays a fast usage error and never spawns the daemon.
    let selection = match &search {
        Some(_) => {
            if !uris.is_empty() || ids.is_some() {
                anyhow::bail!("provide URI(s), --ids, or --search, not more than one");
            }
            None
        }
        None => Some(selection::resolve_uri_selection(
            uris,
            ids.as_deref(),
            "provide a URI or --search QUERY",
        )?),
    };
    let router = ProviderRouter::load(provider).await?;
    let daemon_dedupes = router.daemon_dedupes_mutations();
    let queue_request = |request: Request| async move {
        if wait {
            daemon_request_finalized(request, daemon_dedupes).await
        } else {
            daemon_request(request).await
        }
    };
    match search {
        Some(query) => {
            router.require_search_kinds(&[MediaKind::Track])?;
            let items = match daemon_request(Request::Search {
                query: query.clone(),
                scope: SearchScopeData::Track,
                source: router.remote_source()?,
                limit: 50,
                provider: router.request_provider(),
                kinds: None,
                sort: None,
            })
            .await?
            {
                ResponseData::SearchResults { items } => items,
                _ => return unexpected_response(),
            };
            let item = selection::media_item_at_index(items, &query, 1)?;
            router.require_resolved_capability(&item.uri, ResourceCapability::QueueAdd)?;
            let receipt = queue_acknowledgement(
                queue_request(Request::QueueAdd {
                    uri: item.uri.clone(),
                })
                .await?,
            )?;
            if receipt.status == Some(spotuify_protocol::ReceiptStatus::Confirmed) {
                output::print_item_receipt("queue", &item, format)
            } else {
                output::print_pending_item_receipt("queue", &item, &queue_add_message(0, 1), format)
            }
        }
        None => {
            let mut selection = selection.expect("selection resolved above for the no-search path");
            selection.uris = router
                .resolve_many(
                    selection.uris,
                    vec![
                        MediaKind::Track,
                        MediaKind::Episode,
                        MediaKind::Album,
                        MediaKind::Playlist,
                    ],
                )
                .await?;
            for uri in &selection.uris {
                router.require_queue_resource(uri)?;
            }
            if many {
                // One aggregate request + receipt + undo entry.
                let receipt = queue_acknowledgement(
                    queue_request(Request::QueueAddMany {
                        uris: selection.uris.clone(),
                    })
                    .await?,
                )?;
                return if receipt.status == Some(spotuify_protocol::ReceiptStatus::Confirmed) {
                    output::print_basic_receipt(&receipt.action, &receipt.message, format)
                } else {
                    let pending = selection.uris.len();
                    output::print_pending_basic_receipt(
                        &receipt.action,
                        pending,
                        &queue_add_message(0, pending),
                        format,
                    )
                };
            }
            let mut errors = Vec::new();
            let mut succeeded = 0;
            let mut pending = 0;
            for uri in &selection.uris {
                match queue_request(Request::QueueAdd { uri: uri.clone() }).await {
                    Ok(ResponseData::Mutation { receipt }) => match receipt.status {
                        Some(spotuify_protocol::ReceiptStatus::Confirmed) => succeeded += 1,
                        Some(spotuify_protocol::ReceiptStatus::Failed) => {
                            errors.push(output::MutationOutputError {
                                uri: uri.clone(),
                                error: receipt.message,
                            })
                        }
                        Some(spotuify_protocol::ReceiptStatus::Pending) | None => pending += 1,
                    },
                    Ok(_) => errors.push(output::MutationOutputError {
                        uri: uri.clone(),
                        error: "unexpected response from daemon".to_string(),
                    }),
                    Err(err) => errors.push(output::MutationOutputError {
                        uri: uri.clone(),
                        error: err.to_string(),
                    }),
                }
            }
            let failed = errors.len();
            let receipt = output::MutationOutput {
                ok: failed == 0,
                action: "queue".to_string(),
                dry_run: Some(false),
                playlist: None,
                playlist_uri: None,
                playlist_name: None,
                requested: selection.uris.len(),
                succeeded,
                failed,
                pending,
                uris: selection.uris,
                positions: Vec::new(),
                errors,
                message: queue_add_message(succeeded, pending),
            };
            output::print_mutation_output(&receipt, format)?;
            if receipt.failed > 0 {
                anyhow::bail!(
                    "partial mutation failure: queued {}, pending {}, failed {}",
                    receipt.succeeded,
                    receipt.pending,
                    receipt.failed
                );
            }
            Ok(())
        }
    }
}

async fn ipc_playlist_add(
    playlist: &str,
    uris: Vec<String>,
    ids: Option<PathBuf>,
    dry_run: bool,
    yes: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    // Usage errors must not contact (or spawn) the daemon.
    let mut selection = selection::resolve_uri_selection(
        uris,
        ids.as_deref(),
        "provide playlist URI(s), --ids FILE, or pipe IDs on stdin",
    )?;
    let router = ProviderRouter::load(provider).await?;
    let playlist = daemon_playlist(playlist, &router).await?;
    selection.uris = router
        .resolve_many(selection.uris, vec![MediaKind::Track, MediaKind::Episode])
        .await?;
    selection::ensure_track_or_episode_uris(&selection.uris)?;
    router.require_resolved_capability(&playlist.id, ResourceCapability::PlaylistAdd)?;

    if dry_run {
        let preview_playlist = match daemon_request(Request::PlaylistItemsPreview {
            playlist: playlist.id.clone(),
            uris: selection.uris.clone(),
            action: PlaylistItemMutationAction::Add,
            provider: router.request_provider(),
        })
        .await
        {
            Ok(ResponseData::Playlists { mut playlists }) if playlists.len() == 1 => {
                playlists.remove(0)
            }
            Ok(_) => return unexpected_response(),
            // A legacy daemon predates the preview request; render the old local
            // preview from the resolved playlist instead of failing dry-run.
            Err(error) if is_catalog_compat_error(&error) => playlist.clone(),
            Err(error) => return Err(error),
        };
        return output::print_mutation_output(
            &playlist_add_receipt(&preview_playlist, &selection.uris, true, 0, Vec::new()),
            format,
        );
    }

    if selection.requires_confirmation() && !yes {
        confirm_playlist_add(&playlist, &selection.uris)?;
    }

    let request = Request::PlaylistAddItems {
        playlist: playlist.id.clone(),
        uris: selection.uris.clone(),
        provider: router.request_provider(),
    };
    match daemon_request_finalized(request, router.daemon_dedupes_mutations()).await? {
        ResponseData::Mutation { receipt } => output::print_mutation_output(
            &settle_playlist_items_receipt(
                playlist_add_receipt(
                    &playlist,
                    &selection.uris,
                    false,
                    selection.uris.len(),
                    Vec::new(),
                ),
                &receipt,
            ),
            format,
        ),
        _ => unexpected_response(),
    }
}

async fn ipc_playlist_remove(
    playlist: &str,
    uris: Vec<String>,
    ids: Option<PathBuf>,
    dry_run: bool,
    yes: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    // Usage errors must not contact (or spawn) the daemon.
    let mut selection = selection::resolve_uri_selection(
        uris,
        ids.as_deref(),
        "provide playlist URI(s), --ids FILE, or pipe IDs on stdin",
    )?;
    let router = ProviderRouter::load(provider).await?;
    let playlist = daemon_playlist(playlist, &router).await?;
    selection.uris = router
        .resolve_many(selection.uris, vec![MediaKind::Track, MediaKind::Episode])
        .await?;
    selection::ensure_track_or_episode_uris(&selection.uris)?;
    router.require_resolved_capability(&playlist.id, ResourceCapability::PlaylistRemove)?;

    if dry_run {
        let preview_playlist = match daemon_request(Request::PlaylistItemsPreview {
            playlist: playlist.id.clone(),
            uris: selection.uris.clone(),
            action: PlaylistItemMutationAction::Remove,
            provider: router.request_provider(),
        })
        .await
        {
            Ok(ResponseData::Playlists { mut playlists }) if playlists.len() == 1 => {
                playlists.remove(0)
            }
            Ok(_) => return unexpected_response(),
            // A legacy daemon predates the preview request; render the old local
            // preview from the resolved playlist instead of failing dry-run.
            Err(error) if is_catalog_compat_error(&error) => playlist.clone(),
            Err(error) => return Err(error),
        };
        return output::print_mutation_output(
            &playlist_remove_receipt(&preview_playlist, &selection.uris, true, 0, Vec::new()),
            format,
        );
    }

    if selection.requires_confirmation() && !yes {
        confirm_playlist_remove(&playlist, &selection.uris)?;
    }

    let request = Request::PlaylistRemoveItems {
        playlist: playlist.id.clone(),
        uris: selection.uris.clone(),
        provider: router.request_provider(),
    };
    match daemon_request_finalized(request, router.daemon_dedupes_mutations()).await? {
        ResponseData::Mutation { receipt } => output::print_mutation_output(
            &settle_playlist_items_receipt(
                playlist_remove_receipt(
                    &playlist,
                    &selection.uris,
                    false,
                    selection.uris.len(),
                    Vec::new(),
                ),
                &receipt,
            ),
            format,
        ),
        _ => unexpected_response(),
    }
}

async fn ipc_playlist_remove_at(
    playlist: &str,
    rows: Vec<u32>,
    dry_run: bool,
    yes: bool,
    provider: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    if rows.is_empty() {
        anyhow::bail!("provide at least one playlist row");
    }
    if rows.contains(&0) {
        anyhow::bail!("playlist rows are 1-based; row 0 is invalid");
    }
    let unique_rows: std::collections::HashSet<_> = rows.iter().copied().collect();
    if unique_rows.len() != rows.len() {
        anyhow::bail!("playlist rows must not contain duplicates");
    }

    let router = ProviderRouter::load(provider).await?;
    let playlist =
        daemon_playlist_and_require(playlist, &router, ResourceCapability::PlaylistRemove).await?;
    router.require_resolved_capability(&playlist.id, ResourceCapability::PlaylistItems)?;
    let playlist_uri = ResourceUri::parse(&playlist.id)
        .with_context(|| format!("resolved playlist has invalid URI `{}`", playlist.id))?;
    let target_provider = router.provider_for_resource(&playlist.id)?;
    let tracks = match daemon_request(Request::PlaylistTracks {
        playlist: playlist.id.clone(),
        wait: true,
        provider: target_provider.clone(),
    })
    .await?
    {
        ResponseData::MediaItems { items } => items,
        _ => return unexpected_response(),
    };

    let positions: Vec<u32> = rows.iter().map(|row| row - 1).collect();
    let mut resolved = Vec::<(ResourceUri, Vec<u32>)>::new();
    let mut uris = Vec::with_capacity(rows.len());
    for &row in &rows {
        let position = row - 1;
        let item = tracks
            .get(position as usize)
            .with_context(|| format!("playlist row {row} is out of range (1-{})", tracks.len()))?;
        let uri = ResourceUri::parse(&item.uri)
            .with_context(|| format!("playlist row {row} has invalid URI `{}`", item.uri))?;
        if uri.scheme() != playlist_uri.scheme() {
            anyhow::bail!(
                "playlist provider `{}` conflicts with row {row} URI scheme `{}`",
                playlist_uri.scheme(),
                uri.scheme()
            );
        }
        let canonical_uri = uri.as_uri();
        uris.push(canonical_uri);
        if let Some((_, positions)) = resolved.iter_mut().find(|(candidate, _)| candidate == &uri) {
            positions.push(position);
        } else {
            resolved.push((uri, vec![position]));
        }
    }
    let items = resolved
        .into_iter()
        .map(|(uri, positions)| PlaylistItemOccurrenceRef::new(uri, positions))
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if !dry_run && uris.len() > 1 && !yes {
        confirm_playlist_remove_at(&playlist, &rows, &uris)?;
    }

    let request = if dry_run {
        Request::PlaylistRemoveOccurrencesPreview {
            playlist: playlist.id.clone(),
            items,
            provider: target_provider,
        }
    } else {
        Request::PlaylistRemoveOccurrences {
            playlist: playlist.id.clone(),
            items,
            provider: target_provider,
        }
    };
    let response = if dry_run {
        daemon_request(request).await
    } else {
        daemon_request_finalized(request, router.daemon_dedupes_mutations()).await
    }
    .map_err(with_playlist_remove_at_compat_hint)?;
    let (receipt_playlist, terminal_receipt) = match (dry_run, response) {
        (true, ResponseData::Playlists { mut playlists }) if playlists.len() == 1 => {
            (playlists.remove(0), None)
        }
        (false, ResponseData::Mutation { receipt }) => (playlist.clone(), Some(receipt)),
        _ => return unexpected_response(),
    };
    let mut receipt = playlist_remove_receipt(
        &receipt_playlist,
        &uris,
        dry_run,
        if dry_run { 0 } else { uris.len() },
        Vec::new(),
    );
    receipt.action = "playlist-remove-at".to_string();
    receipt.positions = positions;
    receipt.message = if let Some(terminal) = terminal_receipt {
        receipt.ok = terminal.ok;
        terminal.message
    } else {
        format!(
            "Would remove {} exact item(s) from {}",
            uris.len(),
            receipt_playlist.name
        )
    };
    output::print_mutation_output(&receipt, format)
}

fn with_playlist_remove_at_compat_hint(error: anyhow::Error) -> anyhow::Error {
    if is_catalog_compat_error(&error) {
        return error.context(
            "the running daemon does not support exact playlist occurrence removal; upgrade spotuify and restart the daemon",
        );
    }
    error
}

async fn daemon_playlist_target(
    value: &str,
    router: &ProviderRouter,
    capability: ResourceCapability,
) -> Result<String> {
    // Catalog playlists need not be saved in the user's library to be read or played.
    let normalized = selection::normalize_spotify_target(value).map(|uri| uri.as_uri());
    if let Some(uri) = router.canonical_resource(
        normalized.as_deref().unwrap_or(value),
        &[MediaKind::Playlist],
    )? {
        router.require_resolved_capability(&uri, capability)?;
        return Ok(uri);
    }
    Ok(daemon_playlist_and_require(value, router, capability)
        .await?
        .id)
}

async fn daemon_playlist(value: &str, router: &ProviderRouter) -> Result<Playlist> {
    let resolved = router
        .resolve_optional(value, vec![MediaKind::Playlist])
        .await?;
    let value = resolved.as_deref().unwrap_or(value);
    let provider = router.provider_for_resource(value)?;
    let playlists = match daemon_request(Request::PlaylistsList { provider }).await? {
        ResponseData::Playlists { playlists } => playlists,
        _ => return unexpected_response(),
    };
    let mut playlist = selection::resolve_playlist(&playlists, value)?;
    playlist.id = router
        .resolve_required(&playlist.id, vec![MediaKind::Playlist])
        .await?;
    Ok(playlist)
}

async fn daemon_playlist_and_require(
    value: &str,
    router: &ProviderRouter,
    capability: ResourceCapability,
) -> Result<Playlist> {
    let playlist = daemon_playlist(value, router).await?;
    router.require_resolved_capability(&playlist.id, capability)?;
    Ok(playlist)
}

/// Bare provider id for a playlist whose `id` may be a canonical URI (new
/// daemon) or already a bare id (legacy daemon).
fn playlist_bare_id(id: &str) -> String {
    ResourceUri::parse(id).map_or_else(|_| id.to_string(), |uri| uri.bare_id().to_string())
}

fn queue_acknowledgement(data: ResponseData) -> Result<spotuify_protocol::CommandReceipt> {
    match terminal_mutation_result(data)? {
        ResponseData::Mutation { receipt } => Ok(receipt),
        _ => unexpected_response(),
    }
}

fn queue_add_message(succeeded: usize, pending: usize) -> String {
    match (succeeded, pending) {
        (succeeded, 0) => format!("Queued {succeeded} item(s)"),
        (0, pending) => format!(
            "Sent {pending} item(s) to the queue; not confirmed yet (use --wait to confirm)"
        ),
        (succeeded, pending) => format!(
            "Queued {succeeded} item(s); {pending} more not confirmed yet (use --wait to confirm)"
        ),
    }
}

fn settle_playlist_items_receipt(
    mut output: output::MutationOutput,
    receipt: &spotuify_protocol::CommandReceipt,
) -> output::MutationOutput {
    match receipt.status {
        Some(spotuify_protocol::ReceiptStatus::Confirmed) => {}
        Some(spotuify_protocol::ReceiptStatus::Failed) => {
            output.ok = false;
            output.succeeded = 0;
            output.failed = output.requested;
            output.errors = output
                .uris
                .iter()
                .map(|uri| output::MutationOutputError {
                    uri: uri.clone(),
                    error: receipt.message.clone(),
                })
                .collect();
            output.message = receipt.message.clone();
        }
        Some(spotuify_protocol::ReceiptStatus::Pending) | None => {
            output.succeeded = 0;
            output.pending = output.requested;
            output.message = format!(
                "Sent {} item(s) to {}; the daemon did not confirm the write",
                output.requested,
                output.playlist_name.as_deref().unwrap_or("the playlist")
            );
        }
    }
    output
}

fn playlist_add_receipt(
    playlist: &Playlist,
    uris: &[String],
    dry_run: bool,
    succeeded: usize,
    errors: Vec<output::MutationOutputError>,
) -> output::MutationOutput {
    let failed = errors.len();
    let message = if dry_run {
        format!("Would add {} item(s) to {}", uris.len(), playlist.name)
    } else {
        format!("Added {succeeded} item(s) to {}", playlist.name)
    };
    output::MutationOutput {
        ok: failed == 0,
        action: "playlist-add".to_string(),
        dry_run: Some(dry_run),
        playlist: Some(playlist_bare_id(&playlist.id)),
        playlist_uri: Some(playlist.id.clone()),
        playlist_name: Some(playlist.name.clone()),
        requested: uris.len(),
        succeeded,
        failed,
        pending: 0,
        uris: uris.to_vec(),
        positions: Vec::new(),
        errors,
        message,
    }
}

fn playlist_remove_receipt(
    playlist: &Playlist,
    uris: &[String],
    dry_run: bool,
    succeeded: usize,
    errors: Vec<output::MutationOutputError>,
) -> output::MutationOutput {
    let failed = errors.len();
    let message = if dry_run {
        format!("Would remove {} item(s) from {}", uris.len(), playlist.name)
    } else {
        format!("Removed {succeeded} item(s) from {}", playlist.name)
    };
    output::MutationOutput {
        ok: failed == 0,
        action: "playlist-remove".to_string(),
        dry_run: Some(dry_run),
        playlist: Some(playlist_bare_id(&playlist.id)),
        playlist_uri: Some(playlist.id.clone()),
        playlist_name: Some(playlist.name.clone()),
        requested: uris.len(),
        succeeded,
        failed,
        pending: 0,
        uris: uris.to_vec(),
        positions: Vec::new(),
        errors,
        message,
    }
}

fn confirm_playlist_add(playlist: &Playlist, uris: &[String]) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!(
            "Confirmation required for `playlist add`. Re-run with --yes or inspect with --dry-run."
        );
    }
    println!("Would add {} item(s) to {}", uris.len(), playlist.name);
    for uri in uris.iter().take(8) {
        println!("- {uri}");
    }
    if uris.len() > 8 {
        println!("... and {} more", uris.len() - 8);
    }
    print!("\nContinue? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Ok(());
    }
    anyhow::bail!("Aborted")
}

fn confirm_playlist_remove(playlist: &Playlist, uris: &[String]) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!(
            "Confirmation required for `playlist remove`. Re-run with --yes or inspect with --dry-run."
        );
    }
    println!("Would remove {} item(s) from {}", uris.len(), playlist.name);
    for uri in uris.iter().take(8) {
        println!("- {uri}");
    }
    if uris.len() > 8 {
        println!("... and {} more", uris.len() - 8);
    }
    print!("\nContinue? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Ok(());
    }
    anyhow::bail!("Aborted")
}

fn confirm_playlist_remove_at(playlist: &Playlist, rows: &[u32], uris: &[String]) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!(
            "Confirmation required for `playlist remove-at`. Re-run with --yes or inspect with --dry-run."
        );
    }
    println!("{}", playlist_remove_at_confirmation(playlist, rows, uris));
    print!("\nContinue? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Ok(());
    }
    anyhow::bail!("Aborted")
}

fn playlist_remove_at_confirmation(playlist: &Playlist, rows: &[u32], uris: &[String]) -> String {
    use std::fmt::Write as _;

    let mut message = format!(
        "Would remove {} exact item(s) from {} with `playlist remove-at`:",
        rows.len(),
        playlist.name
    );
    for (row, uri) in rows.iter().zip(uris) {
        let _ = write!(message, "\n- row {row}: {uri}");
    }
    message
}

/// A daemon error with its STRUCTURED kind preserved. The exit-code
/// mapper downcasts to this instead of substring-matching prose that
/// can contain user input (a search for "login to my heart" used to
/// exit with the auth code).
#[derive(Debug)]
pub struct DaemonRequestError {
    pub kind: spotuify_protocol::IpcErrorKind,
    pub message: String,
    pub retryable: bool,
    pub provider: Option<ProviderId>,
    pub detail: Option<String>,
    pub retry_after_secs: Option<u64>,
}

impl DaemonRequestError {
    fn new(kind: spotuify_protocol::IpcErrorKind, message: String) -> Self {
        Self {
            kind,
            message,
            retryable: kind.is_retryable(),
            provider: None,
            detail: None,
            retry_after_secs: None,
        }
    }

    fn from_response(
        kind: spotuify_protocol::IpcErrorKind,
        message: String,
        retryable: bool,
        provider: Option<ProviderId>,
        detail: Option<String>,
    ) -> Self {
        Self {
            kind,
            message,
            retryable,
            provider,
            detail,
            retry_after_secs: None,
        }
    }
}

impl std::fmt::Display for DaemonRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DaemonRequestError {}

/// Run provider authentication through the daemon-owned session registry.
/// The daemon owns the callback listener, credential persistence, and auth
/// reload; this client only renders and polls serializable session state.
pub async fn ipc_login(provider: Option<String>, method: Option<String>) -> Result<()> {
    ipc_login_with_progress(provider, method, print_auth_session_state).await
}

pub async fn ipc_auth_status(provider: Option<String>) -> Result<AuthStatusData> {
    match daemon_request(Request::AuthStatus {
        provider: parse_provider_id(provider)?,
    })
    .await?
    {
        ResponseData::AuthStatus { status } => Ok(status),
        other => anyhow::bail!("unexpected auth-status response: {other:?}"),
    }
}

pub async fn ipc_logout(provider: Option<String>) -> Result<AuthLogoutData> {
    match daemon_request(Request::AuthLogout {
        provider: parse_provider_id(provider)?,
    })
    .await?
    {
        ResponseData::AuthLogout { result } => Ok(result),
        other => anyhow::bail!("unexpected auth-logout response: {other:?}"),
    }
}

pub async fn ipc_login_with_progress<F>(
    provider: Option<String>,
    method: Option<String>,
    mut on_state: F,
) -> Result<()>
where
    F: FnMut(&AuthSessionData),
{
    let provider = parse_provider_id(provider)?;
    spotuify_launcher::ensure_daemon_running().await?;
    let mut client = IpcClient::connect_with_source(OperationSource::Cli).await?;
    let response = client
        .request(Request::AuthStart { provider, method })
        .await?;
    let mut session = auth_session_from_response(response)?;
    let mut last_state = None;
    let mut interrupt_seen = false;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);

    loop {
        if last_state.as_ref() != Some(&session.state) {
            on_state(&session);
            last_state = Some(session.state.clone());
        }
        match auth_poll_outcome(&session.state) {
            AuthPollOutcome::Continue => {}
            AuthPollOutcome::Authorized => return Ok(()),
            AuthPollOutcome::Failed(message) => anyhow::bail!(message.to_string()),
            AuthPollOutcome::Cancelled => anyhow::bail!("authentication cancelled"),
        }

        tokio::select! {
            result = &mut interrupt, if !interrupt_seen => {
                result.context("failed to listen for Ctrl-C")?;
                interrupt_seen = true;
                let response = client.request(Request::AuthCancel {
                    session_id: session.session_id,
                }).await?;
                session = auth_session_from_response(response)?;
                match auth_poll_outcome(&session.state) {
                    AuthPollOutcome::Cancelled => anyhow::bail!("authentication cancelled"),
                    AuthPollOutcome::Authorized => return Ok(()),
                    AuthPollOutcome::Failed(message) => anyhow::bail!(message.to_string()),
                    AuthPollOutcome::Continue => {
                        eprintln!("Authentication commit already started; waiting for its result...");
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
        let response = client
            .request(Request::AuthPoll {
                session_id: session.session_id,
            })
            .await?;
        session = auth_session_from_response(response)?;
    }
}

fn parse_provider_id(provider: Option<String>) -> Result<Option<ProviderId>> {
    provider
        .map(ProviderId::new)
        .transpose()
        .map_err(|error| provider_error(spotuify_protocol::IpcErrorKind::InvalidRequest, error))
}

fn auth_session_from_response(response: Response) -> Result<AuthSessionData> {
    match response {
        Response::Ok {
            data: ResponseData::AuthSession { session },
        } => Ok(session),
        Response::Error {
            kind,
            message,
            retryable,
            provider,
            detail,
            ..
        } => Err(anyhow::Error::new(DaemonRequestError::from_response(
            kind, message, retryable, provider, detail,
        ))),
        other => anyhow::bail!("unexpected authentication response: {other:?}"),
    }
}

enum AuthPollOutcome<'a> {
    Continue,
    Authorized,
    Failed(&'a str),
    Cancelled,
}

fn auth_poll_outcome(state: &AuthSessionState) -> AuthPollOutcome<'_> {
    match state {
        AuthSessionState::Starting
        | AuthSessionState::AwaitingUser { .. }
        | AuthSessionState::Waiting { .. } => AuthPollOutcome::Continue,
        AuthSessionState::Authorized => AuthPollOutcome::Authorized,
        AuthSessionState::Failed { message } => AuthPollOutcome::Failed(message),
        AuthSessionState::Cancelled => AuthPollOutcome::Cancelled,
    }
}

fn print_auth_session_state(session: &AuthSessionData) {
    match &session.state {
        AuthSessionState::AwaitingUser {
            authorization_url,
            redirect_uri,
            browser_error,
        }
        | AuthSessionState::Waiting {
            authorization_url,
            redirect_uri,
            browser_error,
        } => {
            if let Some(error) = browser_error {
                eprintln!(
                    "Could not launch a browser automatically ({error}).\nOpen this URL in any browser:\n  {authorization_url}\n(Waiting for the OAuth callback on {redirect_uri})"
                );
            } else {
                eprintln!("Opening provider authorization in your browser...");
                eprintln!("If it does not open, visit:\n{authorization_url}\n");
            }
        }
        AuthSessionState::Authorized => {
            if session.method == "none" {
                eprintln!("{} requires no authentication.", session.provider);
            } else {
                eprintln!("{} auth saved in the local auth file.", session.provider);
            }
        }
        AuthSessionState::Starting
        | AuthSessionState::Failed { .. }
        | AuthSessionState::Cancelled => {}
    }
}

#[cfg(test)]
type TestDaemonHandler =
    std::sync::Arc<dyn Fn(Request) -> Result<ResponseData> + Send + Sync + 'static>;

#[cfg(test)]
static TEST_DAEMON_HANDLER: std::sync::Mutex<Option<TestDaemonHandler>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn test_daemon_response(request: &Request) -> Option<Result<ResponseData>> {
    let handler = TEST_DAEMON_HANDLER
        .lock()
        .expect("test daemon handler lock")
        .clone()?;
    Some(handler(request.clone()))
}

async fn daemon_request(request: Request) -> Result<ResponseData> {
    #[cfg(test)]
    if let Some(response) = test_daemon_response(&request) {
        return response;
    }
    spotuify_launcher::ensure_daemon_running().await?;
    let mut client = IpcClient::connect_with_source(OperationSource::Cli).await?;
    let mutation_id = mutation_id_for_request(&request);
    let response = client
        .request_with_mutation_id(request.clone(), mutation_id)
        .await?;
    match response {
        Response::Ok { data } => Ok(data),
        Response::Error {
            kind: spotuify_protocol::IpcErrorKind::AuthRevoked,
            message,
            retryable,
            provider,
            detail,
            ..
        } if request.requires_mutation_id() => {
            Err(anyhow::Error::new(DaemonRequestError::from_response(
                spotuify_protocol::IpcErrorKind::AuthRevoked,
                terminal_auth_revoked_message(&message, provider.as_ref()),
                retryable,
                provider,
                detail,
            )))
        }
        Response::Error {
            kind: spotuify_protocol::IpcErrorKind::AuthRevoked,
            message,
            retryable,
            provider,
            detail,
            ..
        } => {
            handle_auth_revoked_then_retry(
                request,
                mutation_id,
                provider,
                retryable,
                detail,
                &message,
            )
            .await
        }
        Response::Error {
            kind,
            message,
            retryable,
            provider,
            detail,
            ..
        } => Err(anyhow::Error::new(DaemonRequestError::from_response(
            kind, message, retryable, provider, detail,
        ))),
    }
}

fn mutation_id_for_request(request: &Request) -> Option<spotuify_protocol::MutationId> {
    request
        .requires_mutation_id()
        .then(spotuify_protocol::MutationId::new_v7)
}

/// Interactive recovery for auth-revoked reads. Prompts on stdin; on
/// consent, polls the same daemon-owned flow as `spotuify login`, then
/// retries the original request exactly once.
///
/// Non-TTY callers (scripts, pipes) skip the prompt and exit with
/// the actionable error message — they have no way to answer "Y".
async fn handle_auth_revoked_then_retry(
    request: Request,
    mutation_id: Option<spotuify_protocol::MutationId>,
    provider: Option<ProviderId>,
    retryable: bool,
    detail: Option<String>,
    original_message: &str,
) -> Result<ResponseData> {
    use std::io::{BufRead, IsTerminal, Write};

    let recovery_command = auth_recovery_command(provider.as_ref());
    eprintln!("Provider session expired ({original_message}).");

    if !std::io::stdin().is_terminal() {
        return Err(anyhow::Error::new(DaemonRequestError::from_response(
            spotuify_protocol::IpcErrorKind::AuthRevoked,
            format!(
                "Provider session expired and stdin is not a TTY; run `{recovery_command}` to recover"
            ),
            retryable,
            provider,
            detail,
        )));
    }

    eprint!("Re-authenticate now? [Y/n] ");
    std::io::stderr().flush().ok();
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .context("failed to read stdin")?;
    let answer = answer.trim();
    let consent = answer.is_empty() || matches!(answer, "y" | "Y" | "yes" | "Yes" | "YES");
    if !consent {
        return Err(anyhow::Error::new(DaemonRequestError::from_response(
            spotuify_protocol::IpcErrorKind::AuthRevoked,
            format!("Aborted. Run `{recovery_command}` when you're ready to re-authenticate."),
            retryable,
            provider,
            detail,
        )));
    }

    eprintln!("Re-authenticating…");
    ipc_login(auth_recovery_provider(provider), None)
        .await
        .context("OAuth flow failed")?;

    eprintln!("Retrying original command…");
    let mut retry_client = IpcClient::connect_with_source(OperationSource::Cli).await?;
    match retry_client
        .request_with_mutation_id(request, mutation_id)
        .await?
    {
        Response::Ok { data } => Ok(data),
        Response::Error {
            kind,
            message,
            retryable,
            provider,
            detail,
            ..
        } => Err(anyhow::Error::new(DaemonRequestError::from_response(
            kind, message, retryable, provider, detail,
        ))),
    }
}

fn auth_recovery_command(provider: Option<&ProviderId>) -> String {
    provider.map_or_else(
        || "spotuify login".to_string(),
        |provider| format!("spotuify login --provider {provider}"),
    )
}

fn terminal_auth_revoked_message(message: &str, provider: Option<&ProviderId>) -> String {
    let recovery_command = auth_recovery_command(provider);
    format!(
        "{message}. Mutation outcome is terminal under its mutation id; inspect remote state before issuing a new mutation after running `{recovery_command}`"
    )
}

fn auth_recovery_provider(provider: Option<ProviderId>) -> Option<String> {
    provider.map(|provider| provider.to_string())
}

/// Phase 13 (P13-I) — reload the daemon's view of the config file
/// without a restart. Player backend swaps still require a restart;
/// the daemon returns a clear Ack with the message.
pub async fn ipc_reload() -> Result<()> {
    match daemon_request(Request::Reload).await? {
        ResponseData::Ack { message } => {
            println!("{message}");
            Ok(())
        }
        _ => unexpected_response(),
    }
}

/// Phase 13 (P13-I) — request the daemon re-register its active player
/// backend (useful after a VPN flap).
pub async fn ipc_reconnect() -> Result<()> {
    match daemon_request(Request::Reconnect).await? {
        ResponseData::Ack { message } => {
            println!("{message}");
            Ok(())
        }
        _ => unexpected_response(),
    }
}

fn unexpected_response<T>() -> Result<T> {
    anyhow::bail!("unexpected response from daemon")
}

fn parse_lyrics_offset(value: &str) -> Result<i64> {
    let raw = value.trim().strip_suffix("ms").unwrap_or(value.trim());
    raw.parse::<i64>()
        .with_context(|| format!("expected offset like +50ms or -200ms, got `{value}`"))
}

fn read_input(path: &Path) -> Result<String> {
    if path == Path::new("-") {
        let mut raw = String::new();
        std::io::stdin().read_to_string(&mut raw)?;
        return Ok(raw);
    }
    std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::*;
    use spotuify_core::{LyricLine, LyricsProvider, MediaKind, ProviderExtrasCaps, TransportCaps};

    #[cfg(unix)]
    #[tokio::test]
    async fn library_tracks_limit_100000_paginates_over_ipc() -> Result<()> {
        use futures::{SinkExt, StreamExt};
        use spotuify_protocol::{IpcCodec, IpcMessage, IpcPayload};
        use tokio_util::codec::Framed;

        let temp = tempfile::tempdir()?;
        let socket = temp.path().join("library.sock");
        let mut listener = spotuify_protocol::ipc_stream::IpcListener::bind(&socket)?;
        let server = tokio::spawn(async move {
            let mut framed = Framed::new(listener.accept().await?, IpcCodec::new());
            let name = "n".repeat(7_000);
            for (expected_offset, count) in [(0, 2_000), (2_000, 501)] {
                let message = framed.next().await.expect("request")?;
                assert!(matches!(
                    message.payload,
                    IpcPayload::Request(Request::LibraryList {
                        limit: 2_000,
                        offset,
                        ..
                    }) if offset == expected_offset
                ));
                let items: Vec<_> = (expected_offset..expected_offset + count)
                    .map(|row| MediaItem {
                        uri: ResourceUri::spotify(MediaKind::Track, row.to_string())
                            .expect("valid track uri")
                            .to_string(),
                        name: name.clone(),
                        ..Default::default()
                    })
                    .collect();
                framed
                    .send(IpcMessage {
                        id: message.id,
                        source: None,
                        mutation_id: None,
                        payload: IpcPayload::Response(Response::Ok {
                            data: ResponseData::MediaItems { items },
                        }),
                    })
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        });

        let mut client = IpcClient::connect_to(&socket).await?;
        let items = collect_library_tracks(100_000, None, async |request| {
            match client.request(request).await? {
                Response::Ok { data } => Ok(data),
                response => anyhow::bail!("unexpected response: {response:?}"),
            }
        })
        .await?;
        server.await??;
        assert_eq!(items.len(), 2_501);
        for (row, item) in items.iter().enumerate() {
            let expected_uri = ResourceUri::spotify(MediaKind::Track, row.to_string())
                .expect("valid track uri")
                .to_string();
            assert_eq!(item.uri, expected_uri);
        }
        Ok(())
    }

    static TEST_DAEMON_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct TestDaemonGuard;

    impl Drop for TestDaemonGuard {
        fn drop(&mut self) {
            *TEST_DAEMON_HANDLER
                .lock()
                .expect("test daemon handler lock") = None;
        }
    }

    fn install_test_daemon(
        handler: impl Fn(Request) -> Result<ResponseData> + Send + Sync + 'static,
    ) -> TestDaemonGuard {
        *TEST_DAEMON_HANDLER
            .lock()
            .expect("test daemon handler lock") = Some(std::sync::Arc::new(handler));
        TestDaemonGuard
    }

    fn routed_catalog(default_caps: ProviderCaps, owner_caps: ProviderCaps) -> ProviderCatalog {
        ProviderCatalog {
            default_provider: Some(ProviderId::new("default").unwrap()),
            providers: vec![
                ProviderDescriptor {
                    id: ProviderId::new("default").unwrap(),
                    uri_scheme: spotuify_core::UriScheme::new("default").unwrap(),
                    display_name: "Default".to_string(),
                    capabilities: default_caps,
                    is_default: true,
                },
                ProviderDescriptor {
                    id: ProviderId::new("owner").unwrap(),
                    uri_scheme: spotuify_core::UriScheme::new("owner").unwrap(),
                    display_name: "Owner".to_string(),
                    capabilities: owner_caps,
                    is_default: false,
                },
            ],
        }
    }

    fn successful_mutation(action: &str) -> ResponseData {
        ResponseData::Mutation {
            receipt: spotuify_protocol::CommandReceipt {
                ok: true,
                action: action.to_string(),
                message: "ok".to_string(),
                receipt_id: None,
                mutation_id: None,
                status: Some(spotuify_protocol::ReceiptStatus::Confirmed),
                error: None,
                replayed: false,
            },
        }
    }

    fn exact_removal_catalog() -> ProviderCatalog {
        routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                playlists: spotuify_core::PlaylistCaps {
                    list: true,
                    item_read: true,
                    remove: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    fn exact_removal_playlist(tracks_total: u64) -> Playlist {
        Playlist {
            id: "owner:playlist:focus".to_string(),
            name: "Focus".to_string(),
            owner: "Owner".to_string(),
            tracks_total,
            image_url: None,
            version_token: Some("v1".to_string()),
        }
    }

    fn playlist_item(uri: &str) -> MediaItem {
        MediaItem {
            uri: uri.to_string(),
            kind: MediaKind::Track,
            ..Default::default()
        }
    }

    fn install_exact_removal_daemon(
        items: Vec<MediaItem>,
        terminal: impl Fn(Request) -> Result<ResponseData> + Send + Sync + 'static,
    ) -> TestDaemonGuard {
        let catalog = exact_removal_catalog();
        install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaylistsList {
                provider: Some(provider),
            } if provider.as_str() == "owner" => Ok(ResponseData::Playlists {
                playlists: vec![exact_removal_playlist(items.len() as u64)],
            }),
            Request::PlaylistTracks {
                playlist,
                wait: true,
                provider: Some(provider),
            } if playlist == "owner:playlist:focus" && provider.as_str() == "owner" => {
                Ok(ResponseData::MediaItems {
                    items: items.clone(),
                })
            }
            request => terminal(request),
        })
    }

    fn router_with_caps(capabilities: ProviderCaps) -> ProviderRouter {
        let provider = ProviderId::new("music").unwrap();
        ProviderRouter {
            catalog: Some(ProviderCatalog {
                default_provider: Some(provider.clone()),
                providers: vec![ProviderDescriptor {
                    id: provider.clone(),
                    uri_scheme: spotuify_core::UriScheme::new("music").unwrap(),
                    display_name: "Music".to_string(),
                    capabilities,
                    is_default: true,
                }],
            }),
            selected: Some(provider),
        }
    }

    #[test]
    fn auth_recovery_preserves_the_typed_error_provider() {
        let provider = ProviderId::new("nondefault").unwrap();
        assert_eq!(
            auth_recovery_command(Some(&provider)),
            "spotuify login --provider nondefault"
        );
        assert_eq!(
            auth_recovery_provider(Some(provider.clone())),
            Some("nondefault".to_string())
        );
        assert_eq!(auth_recovery_command(None), "spotuify login");
        assert_eq!(auth_recovery_provider(None), None);
        let guidance = terminal_auth_revoked_message("authorization revoked", Some(&provider));
        assert!(guidance.contains("terminal under its mutation id"));
        assert!(guidance.contains("spotuify login --provider nondefault"));
    }

    #[test]
    fn structured_search_ack_error_preserves_typed_metadata_and_auth_guidance() {
        let provider = ProviderId::new("nondefault").unwrap();
        let error = structured_daemon_error(
            spotuify_protocol::IpcErrorKind::AuthRevoked,
            "authorization revoked".to_string(),
            false,
            Some(provider.clone()),
            Some("refresh token rejected".to_string()),
            Some(19),
            Some("search-page request failed"),
            false,
        );
        let structured = error.downcast_ref::<DaemonRequestError>().unwrap();

        assert_eq!(
            structured.kind,
            spotuify_protocol::IpcErrorKind::AuthRevoked
        );
        assert!(!structured.retryable);
        assert_eq!(structured.provider.as_ref(), Some(&provider));
        assert_eq!(structured.detail.as_deref(), Some("refresh token rejected"));
        assert_eq!(structured.retry_after_secs, Some(19));
        assert!(structured.message.contains("search-page request failed"));
        assert!(structured
            .message
            .contains("spotuify login --provider nondefault"));
        assert!(!structured
            .message
            .contains("terminal under its mutation id"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_uri_uses_the_resolved_owner_capability_not_the_default() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                transport: Some(TransportCaps {
                    play: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri { uri, .. },
            } if uri == "owner:track:one" => Ok(successful_mutation("play")),
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        ipc_play_uri("owner:track:one", None, OutputFormat::Json)
            .await
            .expect("the canonical URI owner supports playback");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_uri_context_preserves_selected_track_and_collection() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                transport: Some(TransportCaps {
                    play: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri { uri, context_uri },
            } => {
                assert_eq!(uri, "owner:track:second");
                let context = context_uri.expect("explicit context must reach the daemon");
                assert!(
                    context == spotuify_protocol::LIKED_SONGS_CONTEXT
                        || ["album", "artist", "playlist", "show"]
                            .iter()
                            .any(|kind| context == format!("owner:{kind}:mix"))
                );
                Ok(successful_mutation("play"))
            }
            request => panic!("unexpected context request: {request:?}"),
        });
        for context in [
            "owner:album:mix",
            "owner:artist:mix",
            "owner:playlist:mix",
            "owner:show:mix",
            spotuify_protocol::LIKED_SONGS_CONTEXT,
        ] {
            ipc_play_uri_with_context(
                "owner:track:second",
                Some(context),
                None,
                OutputFormat::Json,
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_uri_context_rejects_wrong_kind_and_foreign_provider_before_mutation() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let caps = ProviderCaps {
            transport: Some(TransportCaps {
                play: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let catalog = routed_catalog(caps.clone(), caps);
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            request => panic!("invalid context must stop before mutation: {request:?}"),
        });
        for (context, reason) in [
            ("owner:track:other", "kind"),
            ("default:playlist:mix", "same provider"),
        ] {
            let error = ipc_play_uri_with_context(
                "owner:track:second",
                Some(context),
                None,
                OutputFormat::Json,
            )
            .await
            .unwrap_err();
            let error = error
                .downcast_ref::<DaemonRequestError>()
                .expect("structured context error");
            assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::InvalidRequest);
            assert!(error.message.contains(reason), "{error}");
        }
        for context in ["owner:playlist:mix", spotuify_protocol::LIKED_SONGS_CONTEXT] {
            let error = ipc_play_uri_with_context(
                "owner:album:collection",
                Some(context),
                None,
                OutputFormat::Json,
            )
            .await
            .expect_err("a collection cannot be the selected track in another collection");
            assert!(error.to_string().contains("kind"), "{error:#}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queue_contexts_reach_the_daemon_in_single_and_many_modes() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                transport: Some(TransportCaps {
                    queue_add: true,
                    ..Default::default()
                }),
                catalog: spotuify_core::CatalogCaps {
                    album_tracks: true,
                    ..Default::default()
                },
                playlists: spotuify_core::PlaylistCaps {
                    item_read: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::QueueAdd { uri } => {
                assert!(uri == "owner:album:mix" || uri == "owner:playlist:mix");
                Ok(successful_mutation("queue"))
            }
            Request::QueueAddMany { uris } => {
                assert_eq!(uris, vec!["owner:album:mix", "owner:playlist:mix"]);
                Ok(successful_mutation("queue"))
            }
            request => panic!("unexpected queue request: {request:?}"),
        });
        for uri in ["owner:album:mix", "owner:playlist:mix"] {
            ipc_queue_add(
                vec![uri.to_string()],
                None,
                None,
                false,
                true,
                None,
                OutputFormat::Json,
            )
            .await
            .unwrap();
        }
        ipc_queue_add(
            vec![
                "owner:album:mix".to_string(),
                "owner:playlist:mix".to_string(),
            ],
            None,
            None,
            true,
            true,
            None,
            OutputFormat::Json,
        )
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queue_contexts_require_collection_reads_and_reject_artist_and_show() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                transport: Some(TransportCaps {
                    queue_add: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            request => panic!("unavailable queue selection must stop before mutation: {request:?}"),
        });
        for uri in [
            "owner:album:mix",
            "owner:playlist:mix",
            "owner:artist:one",
            "owner:show:one",
        ] {
            let error = ipc_queue_add(
                vec![uri.to_string()],
                None,
                None,
                false,
                true,
                None,
                OutputFormat::Json,
            )
            .await
            .unwrap_err();
            let error = error
                .downcast_ref::<DaemonRequestError>()
                .expect("structured queue error");
            assert_eq!(
                error.kind,
                if uri.contains(":album:") || uri.contains(":playlist:") {
                    spotuify_protocol::IpcErrorKind::Unsupported
                } else {
                    spotuify_protocol::IpcErrorKind::InvalidRequest
                }
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_uri_waits_for_the_terminal_playback_result() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = single_provider_catalog(ProviderCaps {
            transport: Some(TransportCaps {
                play: true,
                ..Default::default()
            }),
            ..Default::default()
        });
        let attempts = Arc::new(AtomicUsize::new(0));
        let handler_attempts = attempts.clone();
        let receipt_id = spotuify_protocol::ReceiptId::new_v7();
        let mutation_id = spotuify_protocol::MutationId::new_v7();
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri { uri, .. },
            } if uri == "music:track:one" => {
                let first = handler_attempts.fetch_add(1, Ordering::SeqCst) == 0;
                Ok(ResponseData::Mutation {
                    receipt: spotuify_protocol::CommandReceipt {
                        ok: first,
                        action: "play".to_string(),
                        message: if first {
                            "play accepted".to_string()
                        } else {
                            "no active playback device".to_string()
                        },
                        receipt_id: Some(receipt_id),
                        mutation_id: Some(mutation_id),
                        status: Some(if first {
                            spotuify_protocol::ReceiptStatus::Pending
                        } else {
                            spotuify_protocol::ReceiptStatus::Failed
                        }),
                        error: (!first).then(|| spotuify_protocol::ApiErrorSummary {
                            kind: spotuify_protocol::IpcErrorKind::Provider,
                            message: "no active playback device".to_string(),
                            retry_after_secs: None,
                            provider: Some(ProviderId::new("music").unwrap()),
                            detail: None,
                        }),
                        replayed: !first,
                    },
                })
            }
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        let error = ipc_play_uri("music:track:one", None, OutputFormat::Json)
            .await
            .expect_err("terminal playback failure must fail the CLI command");

        assert!(error.to_string().contains("no active playback device"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_uri_reports_provider_conflict_before_capability_denial() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(ProviderCaps::default(), ProviderCaps::default());
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        let error = ipc_play_uri(
            "owner:track:one",
            Some("default".to_string()),
            OutputFormat::Json,
        )
        .await
        .expect_err("explicit provider conflicts must fail before capability checks");
        let error = error
            .downcast_ref::<DaemonRequestError>()
            .expect("structured CLI error");
        assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::InvalidRequest);
        assert!(error.message.contains("conflicts with URI scheme `owner`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn authoritative_empty_catalog_rejects_default_scoped_commands() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon = install_test_daemon(|request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: None,
                providers: Vec::new(),
            }),
            request => panic!("authoritative empty catalog must stop before {request:?}"),
        });

        for error in [
            ipc_playlists(None, OutputFormat::Json)
                .await
                .expect_err("playlist listing requires a configured default provider"),
            ipc_sync(SyncTargetData::Library, None, OutputFormat::Json)
                .await
                .expect_err("provider sync requires a configured default provider"),
        ] {
            let error = error
                .downcast_ref::<DaemonRequestError>()
                .expect("structured CLI error");
            assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::Unsupported);
            assert!(error.message.contains("no default provider is configured"));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_uri_keeps_legacy_bare_ids_when_provider_catalog_is_unavailable() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon = install_test_daemon(|request| match request {
            // A legacy daemon cannot decode these newer variants and closes the
            // connection — a plain (untyped) error, not a typed rejection.
            Request::ProvidersList | Request::ResolveTarget { .. } => {
                Err(anyhow::anyhow!("Connection closed. Restart the daemon"))
            }
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri { uri, .. },
            } if uri == "legacy-track-id" => Ok(successful_mutation("play")),
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        ipc_play_uri("legacy-track-id", None, OutputFormat::Json)
            .await
            .expect("provider discovery must remain additive for legacy daemons");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_query_gates_the_selected_search_result_owner() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps {
                search: spotuify_core::SearchCaps {
                    remote: true,
                    kinds: vec![MediaKind::Track],
                    ..Default::default()
                },
                ..Default::default()
            },
            ProviderCaps {
                transport: Some(TransportCaps {
                    play: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::ResolveTarget {
                input,
                provider: None,
                ..
            } if input == "owner song" => Ok(ResponseData::TargetResolved { target: None }),
            Request::Search { query, .. } if query == "owner song" => {
                Ok(ResponseData::SearchResults {
                    items: vec![MediaItem {
                        uri: "owner:track:one".to_string(),
                        name: "Owner Song".to_string(),
                        kind: MediaKind::Track,
                        ..Default::default()
                    }],
                })
            }
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri { uri, .. },
            } if uri == "owner:track:one" => Ok(successful_mutation("play")),
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        ipc_play_query(
            "owner song",
            SearchScopeData::Track,
            None,
            OutputFormat::Json,
        )
        .await
        .expect("playback capability follows the search result owner");
    }

    fn single_provider_catalog(capabilities: ProviderCaps) -> ProviderCatalog {
        let provider = ProviderId::new("music").unwrap();
        ProviderCatalog {
            default_provider: Some(provider.clone()),
            providers: vec![ProviderDescriptor {
                id: provider,
                uri_scheme: spotuify_core::UriScheme::new("music").unwrap(),
                display_name: "Music".to_string(),
                capabilities,
                is_default: true,
            }],
        }
    }

    // Regression: `spotuify play <URI/share link>` must play the reference
    // directly regardless of `--type`, never fall through to a text search of
    // the raw string. Adapted from the pre-refactor `direct_play_uri` test.
    #[tokio::test(flavor = "current_thread")]
    async fn direct_play_uri_accepts_uris_and_share_links() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = single_provider_catalog(ProviderCaps {
            transport: Some(TransportCaps {
                play: true,
                ..Default::default()
            }),
            ..Default::default()
        });

        // A canonical playlist URI under the default `--type track` scope.
        let canonical_catalog = catalog.clone();
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: canonical_catalog.default_provider.clone(),
                providers: canonical_catalog.providers.clone(),
            }),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri { uri, .. },
            } if uri == "music:playlist:party" => Ok(successful_mutation("play")),
            Request::Search { .. } => {
                panic!("a canonical URI must play directly, not fall through to search")
            }
            request => panic!("unexpected test daemon request: {request:?}"),
        });
        ipc_play_query(
            "music:playlist:party",
            SearchScopeData::Track,
            None,
            OutputFormat::Json,
        )
        .await
        .expect("a canonical playlist URI plays directly under --type track");
        drop(_daemon);

        // A share link the daemon resolves, again under `--type track`.
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::ResolveTarget { input, .. }
                if input == "https://open.spotify.com/album/xyz" =>
            {
                Ok(ResponseData::TargetResolved {
                    target: Some(spotuify_core::ResolvedTarget {
                        provider: ProviderId::new("music").unwrap(),
                        uri: ResourceUri::parse("music:album:xyz").unwrap(),
                    }),
                })
            }
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri { uri, .. },
            } if uri == "music:album:xyz" => Ok(successful_mutation("play")),
            Request::Search { .. } => {
                panic!("a resolved share link must play directly, not fall through to search")
            }
            request => panic!("unexpected test daemon request: {request:?}"),
        });
        ipc_play_query(
            "https://open.spotify.com/album/xyz",
            SearchScopeData::Track,
            None,
            OutputFormat::Json,
        )
        .await
        .expect("a resolved share link plays directly under --type track");
    }

    // Regression: a released daemon predates ResolveTarget and closes the
    // connection while decoding it. The CLI must normalize share links / URIs
    // client-side in that compat path, never hand the raw URL to a text search.
    #[tokio::test(flavor = "current_thread")]
    async fn compat_daemon_resolves_share_links_client_side_never_text_search() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        // catalog: None mirrors a daemon too old to answer ProvidersList.
        let router = ProviderRouter {
            catalog: None,
            selected: None,
        };
        let _daemon = install_test_daemon(|request| match request {
            Request::ResolveTarget { .. } => Err(anyhow::anyhow!("connection closed")),
            Request::Search { .. } => {
                panic!("a share link must resolve client-side, not fall through to search")
            }
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        let resolved = router
            .resolve_required(
                "https://open.spotify.com/track/abc?si=junk",
                vec![MediaKind::Track],
            )
            .await
            .expect("share link resolves under compat");
        assert_eq!(resolved, "spotify:track:abc");

        let optional = router
            .resolve_optional("https://open.spotify.com/album/xyz", vec![MediaKind::Album])
            .await
            .expect("share link resolves under compat");
        assert_eq!(optional.as_deref(), Some("spotify:album:xyz"));

        // Free-form text has no canonical form, so it still falls through to a
        // search (resolve_optional reports "unresolved" rather than inventing a
        // URI); the compat path must not swallow it.
        let free = router
            .resolve_optional("just a title", vec![MediaKind::Track])
            .await
            .expect("free text under compat");
        assert_eq!(free, None);
    }

    // The forward-compat contract at the CLI layer: a daemon newer than this
    // build emits a tag we've never heard of, and `spotuify events` must relay
    // it and keep reading rather than erroring out or reconnecting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_relays_an_unknown_tag_and_keeps_reading() {
        use futures::{SinkExt, StreamExt};
        use spotuify_protocol::ipc_stream::IpcListener;
        use spotuify_protocol::{IpcCodec, IpcMessage, IpcPayload};
        use tokio_util::codec::Framed;

        let temp = tempfile::TempDir::new().unwrap();
        let socket = temp.path().join("future.sock");
        let mut listener = IpcListener::bind(&socket).unwrap();

        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, IpcCodec::new());
            // Wait for the subscribe so neither frame races the subscription.
            let _subscribe = framed.next().await.unwrap().unwrap();
            let future_frame = serde_json::from_value::<DaemonEvent>(serde_json::json!({
                "event": "from-the-future",
                "detail": {"x": 1},
            }))
            .unwrap();
            for event in [
                future_frame,
                DaemonEvent::PlaybackChanged {
                    action: "play".to_string(),
                    playback: None,
                },
            ] {
                framed
                    .send(IpcMessage {
                        id: 0,
                        source: None,
                        mutation_id: None,
                        payload: IpcPayload::Event(event),
                    })
                    .await
                    .unwrap();
            }
            // Hold the connection open: a reconnect would be visible as a
            // second accept, and the client must not need one.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let mut out = Vec::new();
        super::stream_events(
            &socket,
            &[],
            false,
            Some(Duration::from_secs(3)),
            EventsFormat::Jsonl,
            &mut out,
        )
        .await
        .expect("an unknown tag must not fail the stream");
        server.abort();

        let lines: Vec<&str> = std::str::from_utf8(&out).unwrap().lines().collect();
        assert_eq!(lines.len(), 2, "both events must be relayed: {lines:?}");
        let unknown: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(unknown["event"], "from-the-future");
        // Relayed verbatim: the payload this build can't model survives.
        assert_eq!(unknown["detail"]["x"], 1);
        assert!(unknown["_received_at_ms"].is_i64());
        let known: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(known["event"], "playback-changed");
    }

    /// `--timeout` is the caller's whole patience budget, so an outage must be
    /// bounded by it too: the reconnect ladder alone runs 6.2 s, and a caller
    /// who asked for a fraction of a second must not wait out the ladder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_timeout_bounds_the_reconnect_backoff() {
        use futures::StreamExt;
        use spotuify_protocol::ipc_stream::IpcListener;
        use spotuify_protocol::IpcCodec;
        use tokio_util::codec::Framed;

        let temp = tempfile::TempDir::new().unwrap();
        let socket = temp.path().join("flaky.sock");
        let mut listener = IpcListener::bind(&socket).unwrap();

        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, IpcCodec::new());
            // Read the subscribe, then hang up and stop listening entirely, so
            // every reconnect attempt fails immediately.
            let _subscribe = framed.next().await;
            drop(framed);
            drop(listener);
        });

        // Shorter than the first backoff, so a single unbounded sleep is
        // already a visible overrun.
        let silence = Duration::from_millis(50);
        let started = Instant::now();
        let mut out = Vec::new();
        super::stream_events(
            &socket,
            &[],
            false,
            Some(silence),
            EventsFormat::Jsonl,
            &mut out,
        )
        .await
        .expect("a silent exit, not a reconnect-budget error");

        server.await.unwrap();
        let elapsed = started.elapsed();
        // The margin IS the base backoff: finishing inside it proves the loop
        // never slept a full backoff the caller hadn't budgeted for.
        assert!(
            elapsed < EVENTS_RECONNECT_BASE_DELAY,
            "reconnect backoff ran past the deadline: {elapsed:?}"
        );
        assert!(out.is_empty());
    }

    /// The mechanism behind the bound, tested without wall-clock margins: a
    /// wait longer than the budget must come back at the budget, not at its
    /// own length.
    #[tokio::test(flavor = "current_thread")]
    async fn within_deadline_refuses_to_outlive_the_budget() {
        // Already expired: don't start the work at all.
        let expired = Instant::now() - Duration::from_secs(1);
        assert!(super::within_deadline(Some(expired), async { 1 })
            .await
            .is_none());

        // Work far longer than the budget returns as soon as the budget ends.
        let started = Instant::now();
        let outcome = super::within_deadline(
            Some(Instant::now() + Duration::from_millis(50)),
            tokio::time::sleep(Duration::from_secs(30)),
        )
        .await;
        assert!(outcome.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "waited for the work instead of the budget"
        );

        // No deadline (no --timeout) means wait as long as it takes.
        assert_eq!(super::within_deadline(None, async { 7 }).await, Some(7));
    }

    // A legacy daemon populates receipt_id + emits MutationFinalized but does
    // not dedupe by mutation_id, so replaying re-executes the write. Without a
    // dedup signal the finalize wait must run the mutation exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_daemon_without_dedup_signal_runs_the_mutation_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        use futures::{SinkExt, StreamExt};
        use spotuify_protocol::ipc_stream::IpcListener;
        use spotuify_protocol::{
            CommandReceipt, IpcCodec, IpcMessage, IpcPayload, ReceiptId, ReceiptStatus,
        };
        use tokio_util::codec::Framed;

        let temp = tempfile::TempDir::new().unwrap();
        let socket = temp.path().join("legacy.sock");
        let mut listener = IpcListener::bind(&socket).unwrap();
        let mutation_calls = Arc::new(AtomicUsize::new(0));
        let server_calls = mutation_calls.clone();
        let receipt_id = ReceiptId::new_v7();

        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, IpcCodec::new());
            while let Some(Ok(message)) = framed.next().await {
                if let IpcPayload::Request(Request::RadioStart { .. }) = &message.payload {
                    let first = server_calls.fetch_add(1, Ordering::SeqCst) == 0;
                    framed
                        .send(IpcMessage {
                            id: message.id,
                            source: None,
                            mutation_id: None,
                            payload: IpcPayload::Response(Response::Ok {
                                data: ResponseData::Mutation {
                                    receipt: CommandReceipt {
                                        ok: true,
                                        action: "radio".to_string(),
                                        message: "queued".to_string(),
                                        // Legacy shape: receipt_id set, no dedup.
                                        receipt_id: Some(receipt_id),
                                        mutation_id: None,
                                        status: Some(ReceiptStatus::Pending),
                                        error: None,
                                        replayed: false,
                                    },
                                },
                            }),
                        })
                        .await
                        .unwrap();
                    if first {
                        framed
                            .send(IpcMessage {
                                id: 0,
                                source: None,
                                mutation_id: None,
                                payload: IpcPayload::Event(DaemonEvent::MutationFinalized {
                                    receipt_id,
                                    status: ReceiptStatus::Confirmed,
                                    message: "done".to_string(),
                                }),
                            })
                            .await
                            .unwrap();
                    }
                }
            }
        });

        let mut client = IpcClient::connect_to(&socket).await.unwrap();
        client.subscribe_events().await.unwrap();
        let request = Request::RadioStart {
            seed_uri: "music:track:seed".to_string(),
            dry_run: false,
        };
        let mutation_id = mutation_id_for_request(&request);
        let data = match client
            .request_with_mutation_id(request.clone(), mutation_id)
            .await
            .unwrap()
        {
            Response::Ok { data } => data,
            other => panic!("unexpected response: {other:?}"),
        };
        // `daemon_dedupes = false` → replay_id is None.
        let terminal = await_mutation_finalized(&mut client, &request, data, receipt_id, None)
            .await
            .expect("the event finalizes the mutation without a replay");
        match terminal {
            ResponseData::Mutation { receipt } => {
                assert_eq!(receipt.status, Some(ReceiptStatus::Confirmed));
            }
            other => panic!("unexpected terminal response: {other:?}"),
        }
        // Give the server time to observe any erroneous replay.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            mutation_calls.load(Ordering::SeqCst),
            1,
            "a legacy daemon must receive the mutation exactly once"
        );
        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn explicit_playlist_links_do_not_require_saved_playlist_lookup() {
        let router = ProviderRouter {
            catalog: None,
            selected: None,
        };
        for input in [
            "spotify:playlist:unsaved",
            "https://open.spotify.com/playlist/unsaved?si=share",
        ] {
            assert_eq!(
                daemon_playlist_target(input, &router, ResourceCapability::PlaylistItems)
                    .await
                    .unwrap(),
                "spotify:playlist:unsaved"
            );
        }
        assert!(daemon_playlist_target(
            "https://open.spotify.com/track/track-id",
            &router,
            ResourceCapability::PlaylistItems,
        )
        .await
        .is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_tracks_uses_the_canonical_playlist_owner_capability() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                playlists: spotuify_core::PlaylistCaps {
                    list: true,
                    item_read: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaylistTracks {
                playlist,
                provider: None,
                wait: true,
            } if playlist == "owner:playlist:focus" => {
                Ok(ResponseData::MediaItems { items: Vec::new() })
            }
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        ipc_playlist(crate::PlaylistCommand::Tracks {
            playlist: "owner:playlist:focus".to_string(),
            provider: None,
            format: OutputFormat::Json,
        })
        .await
        .expect(
            "explicit playlist reads must use the owner capability without listing saved playlists",
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_bare_names_preserve_explicit_and_default_resolution_scope() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        for selected in [Some("owner".to_string()), None] {
            let catalog = routed_catalog(
                ProviderCaps::default(),
                ProviderCaps {
                    playlists: spotuify_core::PlaylistCaps {
                        list: true,
                        item_read: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            let expected_for_daemon = selected
                .as_deref()
                .map(|provider| ProviderId::new(provider).unwrap());
            let _daemon = install_test_daemon(move |request| match request {
                Request::ProvidersList => Ok(ResponseData::ProviderList {
                    default_provider: catalog.default_provider.clone(),
                    providers: catalog.providers.clone(),
                }),
                Request::ResolveTarget {
                    input, provider, ..
                } if input == "Focus" => {
                    assert_eq!(provider, expected_for_daemon);
                    Ok(ResponseData::TargetResolved { target: None })
                }
                Request::PlaylistsList { provider } => {
                    assert_eq!(provider, expected_for_daemon);
                    Ok(ResponseData::Playlists {
                        playlists: vec![Playlist {
                            id: "owner:playlist:focus".to_string(),
                            name: "Focus".to_string(),
                            owner: "Owner".to_string(),
                            tracks_total: 0,
                            image_url: None,
                            version_token: None,
                        }],
                    })
                }
                Request::PlaylistTracks {
                    playlist,
                    provider,
                    wait: true,
                } if playlist == "owner:playlist:focus" => {
                    assert_eq!(provider, expected_for_daemon);
                    Ok(ResponseData::MediaItems { items: Vec::new() })
                }
                request => panic!("unexpected test daemon request: {request:?}"),
            });

            ipc_playlist(crate::PlaylistCommand::Tracks {
                playlist: "Focus".to_string(),
                provider: selected,
                format: OutputFormat::Json,
            })
            .await
            .expect("bare playlist names retain their resolution scope");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_dry_runs_use_only_read_only_daemon_preview_requests() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                playlists: spotuify_core::PlaylistCaps {
                    list: true,
                    item_read: true,
                    create: true,
                    add: true,
                    remove: true,
                    unfollow: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_daemon = observed.clone();
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaylistsList {
                provider: Some(provider),
            } if provider.as_str() == "owner" => Ok(ResponseData::Playlists {
                playlists: vec![Playlist {
                    id: "owner:playlist:focus".to_string(),
                    name: "Focus".to_string(),
                    owner: "Owner".to_string(),
                    tracks_total: 1,
                    image_url: None,
                    version_token: Some("v1".to_string()),
                }],
            }),
            Request::PlaylistCreatePreview {
                name,
                description: None,
                uris,
                provider: Some(provider),
            } if name == "Focus"
                && uris.len() == 1
                && uris[0] == "owner:track:one"
                && provider.as_str() == "owner" =>
            {
                observed_for_daemon.lock().unwrap().push("create-preview");
                Ok(ResponseData::Playlists {
                    playlists: Vec::new(),
                })
            }
            Request::Search {
                query,
                source: SearchSourceData::Local,
                scope: SearchScopeData::Track,
                provider: Some(provider),
                ..
            } if query == "owner:track:one" && provider.as_str() == "owner" => {
                observed_for_daemon.lock().unwrap().push("cached-track");
                let mut item = media_item(&query, "Cached track", 1_000);
                item.subtitle = "Cached artist".to_string();
                Ok(ResponseData::SearchResults { items: vec![item] })
            }
            Request::PlaylistItemsPreview {
                playlist,
                uris,
                action,
                provider: None,
            } if playlist == "owner:playlist:focus"
                && uris.len() == 1
                && uris[0] == "owner:track:one" =>
            {
                observed_for_daemon.lock().unwrap().push(match action {
                    PlaylistItemMutationAction::Add => "add-preview",
                    PlaylistItemMutationAction::Remove => "remove-preview",
                });
                Ok(ResponseData::Playlists {
                    playlists: vec![Playlist {
                        id: playlist,
                        name: "Focus".to_string(),
                        owner: "Owner".to_string(),
                        tracks_total: 1,
                        image_url: None,
                        version_token: Some("v1".to_string()),
                    }],
                })
            }
            request => panic!("dry-run issued unexpected daemon request: {request:?}"),
        });

        let path = std::env::temp_dir().join(format!(
            "spotuify-cli-playlist-preview-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(
            &path,
            concat!(
                r#"{"position":1,"query":"one","status":"resolved","chosen_uri":"owner:track:one","confidence":1.0,"reason":"test","alternatives":[],"source":"test"}"#,
                "\n"
            ),
        )
        .unwrap();
        let create = ipc_playlist_create(
            "Focus",
            &path,
            true,
            false,
            Some("owner".to_string()),
            OutputFormat::Json,
        )
        .await;
        let _ = std::fs::remove_file(&path);
        create.expect("playlist create dry-run must use the daemon preview command");

        ipc_playlist_add(
            "owner:playlist:focus",
            vec!["owner:track:one".to_string()],
            None,
            true,
            false,
            None,
            OutputFormat::Json,
        )
        .await
        .expect("playlist add dry-run must use the daemon preview command");
        ipc_playlist_remove(
            "owner:playlist:focus",
            vec!["owner:track:one".to_string()],
            None,
            true,
            false,
            None,
            OutputFormat::Json,
        )
        .await
        .expect("playlist remove dry-run must use the daemon preview command");
        ipc_playlist_unfollow(
            "owner:playlist:focus",
            true,
            false,
            None,
            OutputFormat::Json,
        )
        .await
        .expect("playlist unfollow dry-run must only resolve the playlist");

        assert_eq!(
            *observed.lock().unwrap(),
            [
                "create-preview",
                "cached-track",
                "add-preview",
                "remove-preview"
            ]
        );
    }

    fn receipt_with_status(
        action: &str,
        message: &str,
        status: Option<spotuify_protocol::ReceiptStatus>,
    ) -> spotuify_protocol::CommandReceipt {
        spotuify_protocol::CommandReceipt {
            ok: status != Some(spotuify_protocol::ReceiptStatus::Failed),
            action: action.to_string(),
            message: message.to_string(),
            receipt_id: None,
            mutation_id: None,
            status,
            error: None,
            replayed: false,
        }
    }

    fn install_playlist_items_daemon(
        terminal: Option<spotuify_protocol::ReceiptStatus>,
    ) -> TestDaemonGuard {
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                playlists: spotuify_core::PlaylistCaps {
                    list: true,
                    item_read: true,
                    add: true,
                    remove: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaylistsList {
                provider: Some(provider),
            } if provider.as_str() == "owner" => Ok(ResponseData::Playlists {
                playlists: vec![exact_removal_playlist(1)],
            }),
            Request::PlaylistAddItems { .. } => Ok(ResponseData::Mutation {
                receipt: receipt_with_status("playlist-add", "provider version conflict", terminal),
            }),
            Request::PlaylistRemoveItems { .. } => Ok(ResponseData::Mutation {
                receipt: receipt_with_status(
                    "playlist-remove",
                    "provider version conflict",
                    terminal,
                ),
            }),
            request => panic!("unexpected playlist request: {request:?}"),
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_add_and_remove_fail_when_the_provider_rejects_the_write() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon = install_playlist_items_daemon(Some(spotuify_protocol::ReceiptStatus::Failed));
        let add = ipc_playlist_add(
            "owner:playlist:focus",
            vec!["owner:track:one".to_string()],
            None,
            false,
            true,
            None,
            OutputFormat::Json,
        )
        .await
        .expect_err("a rejected add must not report success");
        assert!(add.to_string().contains("provider version conflict"));
        let remove = ipc_playlist_remove(
            "owner:playlist:focus",
            vec!["owner:track:one".to_string()],
            None,
            false,
            true,
            None,
            OutputFormat::Json,
        )
        .await
        .expect_err("a rejected remove must not report success");
        assert!(remove.to_string().contains("provider version conflict"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_add_and_remove_succeed_on_a_confirmed_write() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon =
            install_playlist_items_daemon(Some(spotuify_protocol::ReceiptStatus::Confirmed));
        for remove in [false, true] {
            let uris = vec!["owner:track:one".to_string()];
            let result = if remove {
                ipc_playlist_remove(
                    "owner:playlist:focus",
                    uris,
                    None,
                    false,
                    true,
                    None,
                    OutputFormat::Json,
                )
                .await
            } else {
                ipc_playlist_add(
                    "owner:playlist:focus",
                    uris,
                    None,
                    false,
                    true,
                    None,
                    OutputFormat::Json,
                )
                .await
            };
            result.expect("a confirmed write succeeds");
        }
    }

    #[test]
    fn playlist_item_receipts_count_only_confirmed_writes() {
        let playlist = exact_removal_playlist(1);
        let uris = vec!["owner:track:one".to_string(), "owner:track:two".to_string()];
        let build = || playlist_add_receipt(&playlist, &uris, false, uris.len(), Vec::new());

        let confirmed = settle_playlist_items_receipt(
            build(),
            &receipt_with_status(
                "playlist-add",
                "ok",
                Some(spotuify_protocol::ReceiptStatus::Confirmed),
            ),
        );
        assert!(confirmed.ok);
        assert_eq!(
            (confirmed.succeeded, confirmed.pending, confirmed.failed),
            (2, 0, 0)
        );

        for status in [Some(spotuify_protocol::ReceiptStatus::Pending), None] {
            let pending = settle_playlist_items_receipt(
                build(),
                &receipt_with_status("playlist-add", "ok", status),
            );
            assert_eq!(
                (pending.succeeded, pending.pending, pending.failed),
                (0, 2, 0)
            );
            assert!(pending.message.contains("did not confirm"));
        }

        let failed = settle_playlist_items_receipt(
            build(),
            &receipt_with_status(
                "playlist-add",
                "provider resource not found",
                Some(spotuify_protocol::ReceiptStatus::Failed),
            ),
        );
        assert!(!failed.ok);
        assert_eq!((failed.succeeded, failed.pending, failed.failed), (0, 0, 2));
        assert_eq!(failed.errors.len(), 2);
    }

    #[test]
    fn queue_add_message_separates_confirmed_from_pending() {
        assert_eq!(queue_add_message(2, 0), "Queued 2 item(s)");
        assert!(queue_add_message(0, 2).contains("not confirmed"));
        assert!(!queue_add_message(0, 2).starts_with("Queued"));
        assert!(queue_add_message(1, 1).contains("1 more not confirmed"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queue_add_without_wait_fails_on_a_failed_acknowledgement() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = single_provider_catalog(ProviderCaps {
            transport: Some(TransportCaps {
                queue_add: true,
                ..Default::default()
            }),
            ..Default::default()
        });
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::QueueAdd { uri } => Ok(ResponseData::Mutation {
                receipt: receipt_with_status(
                    "queue",
                    "provider resource not found",
                    if uri.ends_with("missing") {
                        Some(spotuify_protocol::ReceiptStatus::Failed)
                    } else {
                        Some(spotuify_protocol::ReceiptStatus::Pending)
                    },
                ),
            }),
            request => panic!("unexpected queue request: {request:?}"),
        });
        ipc_queue_add(
            vec!["music:track:one".to_string()],
            None,
            None,
            false,
            false,
            None,
            OutputFormat::Json,
        )
        .await
        .expect("a pending acknowledgement is not a failure");
        let error = ipc_queue_add(
            vec![
                "music:track:one".to_string(),
                "music:track:missing".to_string(),
            ],
            None,
            None,
            false,
            false,
            None,
            OutputFormat::Json,
        )
        .await
        .expect_err("a failed acknowledgement must fail the command");
        assert!(error.to_string().contains("pending 1, failed 1"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queue_search_and_many_follow_the_acknowledged_status() {
        use spotuify_protocol::ReceiptStatus;

        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = single_provider_catalog(ProviderCaps {
            transport: Some(TransportCaps {
                queue_add: true,
                ..Default::default()
            }),
            search: spotuify_core::SearchCaps {
                remote: true,
                kinds: vec![MediaKind::Track],
                ..Default::default()
            },
            ..Default::default()
        });
        let status = std::sync::Arc::new(std::sync::Mutex::new(None));
        let handler_status = status.clone();
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::Search { .. } => Ok(ResponseData::SearchResults {
                items: vec![playlist_item("music:track:one")],
            }),
            Request::QueueAdd { .. } | Request::QueueAddMany { .. } => Ok(ResponseData::Mutation {
                receipt: receipt_with_status(
                    "queue",
                    "queue partially applied (1 action(s) succeeded)",
                    *handler_status.lock().unwrap(),
                ),
            }),
            request => panic!("unexpected queue request: {request:?}"),
        });
        let search = || {
            ipc_queue_add(
                Vec::new(),
                None,
                Some("one".to_string()),
                false,
                false,
                None,
                OutputFormat::Json,
            )
        };
        let many = || {
            ipc_queue_add(
                vec!["music:track:one".to_string(), "music:track:two".to_string()],
                None,
                None,
                true,
                false,
                None,
                OutputFormat::Json,
            )
        };

        for accepted in [
            Some(ReceiptStatus::Pending),
            Some(ReceiptStatus::Confirmed),
            None,
        ] {
            *status.lock().unwrap() = accepted;
            search().await.expect("an accepted search add succeeds");
            many().await.expect("an accepted batch add succeeds");
        }

        *status.lock().unwrap() = Some(ReceiptStatus::Failed);
        for error in [
            search().await.expect_err("a failed search add must fail"),
            many().await.expect_err("a failed batch add must fail"),
        ] {
            assert!(error.to_string().contains("partially applied"), "{error:#}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_remove_at_freezes_duplicate_occurrences_for_preview_and_write() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon = install_exact_removal_daemon(
            vec![
                playlist_item("owner:track:duplicate"),
                playlist_item("owner:track:other"),
                playlist_item("owner:track:duplicate"),
            ],
            |request| match request {
                Request::PlaylistRemoveOccurrencesPreview {
                    playlist,
                    items,
                    provider: Some(provider),
                } if playlist == "owner:playlist:focus" && provider.as_str() == "owner" => {
                    assert_eq!(items.len(), 1);
                    assert_eq!(items[0].uri().as_uri(), "owner:track:duplicate");
                    assert_eq!(items[0].positions(), [0, 2]);
                    Ok(ResponseData::Playlists {
                        playlists: vec![exact_removal_playlist(3)],
                    })
                }
                Request::PlaylistRemoveOccurrences {
                    playlist,
                    items,
                    provider: Some(provider),
                } if playlist == "owner:playlist:focus" && provider.as_str() == "owner" => {
                    assert_eq!(items.len(), 1);
                    assert_eq!(items[0].uri().as_uri(), "owner:track:duplicate");
                    assert_eq!(items[0].positions(), [0, 2]);
                    Ok(successful_mutation("playlist-remove"))
                }
                request => panic!("unexpected exact removal request: {request:?}"),
            },
        );

        for dry_run in [true, false] {
            ipc_playlist(crate::PlaylistCommand::RemoveAt {
                playlist: "owner:playlist:focus".to_string(),
                rows: vec![1, 3],
                dry_run,
                yes: true,
                provider: None,
                format: OutputFormat::Json,
            })
            .await
            .expect("duplicate rows must remain exact occurrences");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_remove_at_rejects_an_authoritative_row_from_another_provider() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon = install_exact_removal_daemon(
            vec![playlist_item("default:track:wrong-owner")],
            |request| panic!("provider mismatch must stop before preview: {request:?}"),
        );

        let error = ipc_playlist(crate::PlaylistCommand::RemoveAt {
            playlist: "owner:playlist:focus".to_string(),
            rows: vec![1],
            dry_run: true,
            yes: false,
            provider: None,
            format: OutputFormat::Json,
        })
        .await
        .expect_err("an exact occurrence must share its playlist provider");
        assert!(error
            .to_string()
            .contains("playlist provider `owner` conflicts with row 1 URI scheme `default`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_remove_at_rejects_empty_zero_and_duplicate_rows_before_daemon_io() {
        for (rows, message) in [
            (vec![], "provide at least one playlist row"),
            (vec![0], "playlist rows are 1-based; row 0 is invalid"),
            (vec![2, 2], "playlist rows must not contain duplicates"),
        ] {
            let error = ipc_playlist(crate::PlaylistCommand::RemoveAt {
                playlist: "owner:playlist:focus".to_string(),
                rows,
                dry_run: true,
                yes: false,
                provider: None,
                format: OutputFormat::Json,
            })
            .await
            .expect_err("invalid rows must fail before daemon discovery");
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn playlist_remove_at_confirmation_names_command_rows_and_uris() {
        assert_eq!(
            playlist_remove_at_confirmation(
                &exact_removal_playlist(5),
                &[1, 5],
                &[
                    "owner:track:duplicate".to_string(),
                    "owner:track:duplicate".to_string(),
                ],
            ),
            concat!(
                "Would remove 2 exact item(s) from Focus with `playlist remove-at`:\n",
                "- row 1: owner:track:duplicate\n",
                "- row 5: owner:track:duplicate"
            )
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_remove_at_rejects_rows_beyond_the_authoritative_listing() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon =
            install_exact_removal_daemon(vec![playlist_item("owner:track:one")], |request| {
                panic!("out-of-range selection must stop before preview: {request:?}")
            });

        let error = ipc_playlist(crate::PlaylistCommand::RemoveAt {
            playlist: "owner:playlist:focus".to_string(),
            rows: vec![2],
            dry_run: true,
            yes: false,
            provider: None,
            format: OutputFormat::Json,
        })
        .await
        .expect_err("row 2 must be invalid for a one-item playlist");
        assert_eq!(error.to_string(), "playlist row 2 is out of range (1-1)");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_remove_at_hints_upgrade_without_downgrading_an_old_daemon() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon =
            install_exact_removal_daemon(vec![playlist_item("owner:track:one")], |request| {
                match request {
                    Request::PlaylistRemoveOccurrencesPreview { .. } => Err(anyhow::anyhow!(
                        "unknown variant `playlist-remove-occurrences-preview`"
                    )),
                    request => panic!("exact preview must never downgrade: {request:?}"),
                }
            });

        let error = ipc_playlist(crate::PlaylistCommand::RemoveAt {
            playlist: "owner:playlist:focus".to_string(),
            rows: vec![1],
            dry_run: true,
            yes: false,
            provider: None,
            format: OutputFormat::Json,
        })
        .await
        .expect_err("unsupported exact preview must surface");
        let message = format!("{error:#}");
        assert!(message.contains(
            "the running daemon does not support exact playlist occurrence removal; upgrade spotuify and restart the daemon"
        ));
        assert!(message.contains("unknown variant `playlist-remove-occurrences-preview`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_remove_at_surfaces_a_replayed_failed_terminal_receipt() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let receipt_id = spotuify_protocol::ReceiptId::new_v7();
        let mutation_id = spotuify_protocol::MutationId::new_v7();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler_attempts = attempts.clone();
        let _daemon =
            install_exact_removal_daemon(vec![playlist_item("owner:track:one")], move |request| {
                match request {
                Request::PlaylistRemoveOccurrences { .. }
                    if handler_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 =>
                {
                    Ok(ResponseData::Mutation {
                        receipt: spotuify_protocol::CommandReceipt {
                            ok: true,
                            action: "playlist-remove-occurrences".to_string(),
                            message: "exact removal accepted".to_string(),
                            receipt_id: Some(receipt_id),
                            mutation_id: Some(mutation_id),
                            status: Some(spotuify_protocol::ReceiptStatus::Pending),
                            error: None,
                            replayed: false,
                        },
                    })
                }
                Request::PlaylistRemoveOccurrences { .. } => Ok(ResponseData::Mutation {
                    receipt: spotuify_protocol::CommandReceipt {
                        ok: false,
                        action: "playlist-remove-occurrences".to_string(),
                        message: "playlist changed before the exact removal committed".to_string(),
                        receipt_id: Some(receipt_id),
                        mutation_id: Some(mutation_id),
                        status: Some(spotuify_protocol::ReceiptStatus::Failed),
                        error: Some(spotuify_protocol::ApiErrorSummary {
                            kind: spotuify_protocol::IpcErrorKind::InvalidRequest,
                            message: "playlist changed".to_string(),
                            retry_after_secs: None,
                            provider: Some(ProviderId::new("owner").unwrap()),
                            detail: Some(
                                "playlist row 1 (zero-based position 0) now contains another item"
                                    .to_string(),
                            ),
                        }),
                        replayed: true,
                    },
                }),
                request => panic!("unexpected exact removal request: {request:?}"),
            }
            });

        let error = ipc_playlist(crate::PlaylistCommand::RemoveAt {
            playlist: "owner:playlist:focus".to_string(),
            rows: vec![1],
            dry_run: false,
            yes: true,
            provider: None,
            format: OutputFormat::Json,
        })
        .await
        .expect_err("a failed terminal receipt must not print a success receipt");
        let structured = error
            .downcast_ref::<DaemonRequestError>()
            .expect("terminal receipt failure remains structured");
        assert_eq!(
            structured.kind,
            spotuify_protocol::IpcErrorKind::InvalidRequest
        );
        assert_eq!(
            structured.provider.as_ref().map(ProviderId::as_str),
            Some("owner")
        );
        assert_eq!(
            structured.detail.as_deref(),
            Some("playlist row 1 (zero-based position 0) now contains another item")
        );
        assert_eq!(
            structured.message,
            "playlist changed before the exact removal committed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn playlist_remove_at_preserves_authoritative_structured_errors_verbatim() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let _daemon = install_exact_removal_daemon(
            vec![
                playlist_item("owner:track:one"),
                playlist_item("owner:track:two"),
                playlist_item("owner:track:three"),
            ],
            |request| {
                match request {
                Request::PlaylistRemoveOccurrences { .. } => {
                    Err(anyhow::Error::new(DaemonRequestError::from_response(
                        spotuify_protocol::IpcErrorKind::InvalidRequest,
                        "playlist row 3 (zero-based position 2) contains `owner:track:playlist position 2 remix`"
                            .to_string(),
                        false,
                        Some(ProviderId::new("owner").unwrap()),
                        Some(
                            "provider returned title `playlist position 2 remix` during validation"
                                .to_string(),
                        ),
                    )))
                }
                request => panic!("unexpected exact removal request: {request:?}"),
            }
            },
        );

        let error = ipc_playlist(crate::PlaylistCommand::RemoveAt {
            playlist: "owner:playlist:focus".to_string(),
            rows: vec![3],
            dry_run: false,
            yes: true,
            provider: None,
            format: OutputFormat::Json,
        })
        .await
        .expect_err("the exact daemon validation error must surface");
        let structured = error.downcast_ref::<DaemonRequestError>().unwrap();
        assert_eq!(
            structured.message,
            "playlist row 3 (zero-based position 2) contains `owner:track:playlist position 2 remix`"
        );
        assert_eq!(
            structured.detail.as_deref(),
            Some("provider returned title `playlist position 2 remix` during validation")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn save_current_pins_the_playing_items_owner_and_capability() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(
            ProviderCaps::default(),
            ProviderCaps {
                library: spotuify_core::LibraryCaps {
                    save_kinds: vec![MediaKind::Track],
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaybackGet => Ok(ResponseData::Playback {
                playback: Playback {
                    item: Some(MediaItem {
                        uri: "owner:track:one".to_string(),
                        name: "Owner Song".to_string(),
                        kind: MediaKind::Track,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            }),
            Request::LibrarySave {
                uri: Some(uri),
                current: false,
            } if uri == "owner:track:one" => Ok(successful_mutation("save")),
            request => panic!("unexpected test daemon request: {request:?}"),
        });

        ipc_save_target("like", "current", false, None, OutputFormat::Json)
            .await
            .expect("save current must gate the playing item's owner");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn save_current_rejects_explicit_provider_conflict_before_mutation() {
        let _serial = TEST_DAEMON_SERIAL.lock().await;
        let catalog = routed_catalog(ProviderCaps::default(), ProviderCaps::default());
        let _daemon = install_test_daemon(move |request| match request {
            Request::ProvidersList => Ok(ResponseData::ProviderList {
                default_provider: catalog.default_provider.clone(),
                providers: catalog.providers.clone(),
            }),
            Request::PlaybackGet => Ok(ResponseData::Playback {
                playback: Playback {
                    item: Some(MediaItem {
                        uri: "owner:track:one".to_string(),
                        name: "Owner Song".to_string(),
                        kind: MediaKind::Track,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            }),
            request => panic!("provider conflict must stop before mutation: {request:?}"),
        });

        let error = ipc_save_target(
            "like",
            "current",
            false,
            Some("default".to_string()),
            OutputFormat::Json,
        )
        .await
        .expect_err("the selected provider must own the current item");
        let error = error
            .downcast_ref::<DaemonRequestError>()
            .expect("structured CLI error");
        assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::InvalidRequest);
        assert!(error.message.contains("conflicts with URI scheme `owner`"));
    }

    #[test]
    fn client_attaches_ids_only_to_committed_ops_mutations() {
        let operation_id = spotuify_protocol::OperationId::new_v7();
        assert!(mutation_id_for_request(&Request::OpsUndo {
            operation_id: Some(operation_id),
            dry_run: true,
            force: false,
            bulk_since_ms: None,
        })
        .is_none());
        assert!(mutation_id_for_request(&Request::OpsUndo {
            operation_id: Some(operation_id),
            dry_run: false,
            force: false,
            bulk_since_ms: None,
        })
        .is_some());
        assert!(mutation_id_for_request(&Request::OpsRedo {
            operation_id: Some(operation_id),
        })
        .is_some());
    }

    #[test]
    fn auth_poll_outcome_tracks_terminal_states() {
        assert!(matches!(
            auth_poll_outcome(&AuthSessionState::Starting),
            AuthPollOutcome::Continue
        ));
        assert!(matches!(
            auth_poll_outcome(&AuthSessionState::Authorized),
            AuthPollOutcome::Authorized
        ));
        assert!(matches!(
            auth_poll_outcome(&AuthSessionState::Failed {
                message: "denied".to_string(),
            }),
            AuthPollOutcome::Failed("denied")
        ));
        assert!(matches!(
            auth_poll_outcome(&AuthSessionState::Cancelled),
            AuthPollOutcome::Cancelled
        ));
    }

    #[test]
    fn remote_search_uses_catalog_default_provider() {
        let provider = ProviderId::new("music").unwrap();
        let router = ProviderRouter {
            catalog: Some(ProviderCatalog {
                default_provider: Some(provider.clone()),
                providers: vec![ProviderDescriptor {
                    id: provider.clone(),
                    uri_scheme: spotuify_core::UriScheme::new("music").unwrap(),
                    display_name: "Music".to_string(),
                    capabilities: ProviderCaps {
                        search: spotuify_core::SearchCaps {
                            remote: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    is_default: true,
                }],
            }),
            selected: None,
        };

        assert_eq!(
            router.remote_source().unwrap(),
            SearchSourceData::Remote(provider)
        );
        assert_eq!(router.request_provider(), None);
    }

    #[test]
    fn capability_gate_returns_structured_unsupported_error() {
        let provider = ProviderId::new("readonly").unwrap();
        let router = ProviderRouter {
            catalog: Some(ProviderCatalog {
                default_provider: Some(provider.clone()),
                providers: vec![ProviderDescriptor {
                    id: provider.clone(),
                    uri_scheme: spotuify_core::UriScheme::new("readonly").unwrap(),
                    display_name: "Read Only".to_string(),
                    capabilities: ProviderCaps::default(),
                    is_default: true,
                }],
            }),
            selected: Some(provider),
        };

        let error = router
            .require("playlist creation", |caps| caps.playlists.create)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<DaemonRequestError>().unwrap().kind,
            spotuify_protocol::IpcErrorKind::Unsupported
        );
    }

    #[test]
    fn all_search_accepts_any_advertised_kind_but_exact_kinds_fail_closed() {
        let router = router_with_caps(ProviderCaps {
            search: spotuify_core::SearchCaps {
                remote: true,
                kinds: vec![MediaKind::Track],
                ..Default::default()
            },
            ..Default::default()
        });

        assert!(router.require_search_scope(&SearchScopeData::All).is_ok());
        assert!(router.require_search_scope(&SearchScopeData::Track).is_ok());
        assert!(router
            .require_search_scope(&SearchScopeData::Episode)
            .is_err());
        assert!(router_with_caps(ProviderCaps {
            search: spotuify_core::SearchCaps {
                remote: true,
                kinds: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .require_search_scope(&SearchScopeData::All)
        .is_err());
    }

    #[test]
    fn related_artists_requires_its_semantic_capability() {
        assert!(router_with_caps(ProviderCaps::default())
            .require_resource("music:artist:one", "related artists", |caps| {
                caps.extras.related_artists
            })
            .is_err());
        assert!(router_with_caps(ProviderCaps {
            extras: ProviderExtrasCaps {
                related_artists: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .require_resource("music:artist:one", "related artists", |caps| {
            caps.extras.related_artists
        })
        .is_ok());
    }

    #[test]
    fn artist_top_tracks_requires_its_own_capability() {
        let related_only = ProviderCaps {
            extras: ProviderExtrasCaps {
                related_artists: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let artist = ResourceUri::parse("music:artist:one").unwrap();
        assert!(!ResourceCapability::ArtistTopTracks.supported(&related_only, &artist));
        let top_tracks = ProviderCaps {
            extras: ProviderExtrasCaps {
                artist_top_tracks: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(ResourceCapability::ArtistTopTracks.supported(&top_tracks, &artist));
    }

    #[test]
    fn transportless_radio_allows_preview_but_rejects_live_start() {
        let router = router_with_caps(ProviderCaps {
            extras: ProviderExtrasCaps {
                radio: true,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(router.require_radio_start("music:track:one", true).is_ok());
        let error = router
            .require_radio_start("music:track:one", false)
            .unwrap_err();
        assert!(error.to_string().contains("radio queue additions"));
    }

    #[test]
    fn live_radio_and_playlist_play_require_and_accept_transport_capabilities() {
        let extras_only = router_with_caps(ProviderCaps {
            extras: ProviderExtrasCaps {
                radio: true,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(extras_only
            .require_resource("music:playlist:focus", "playlist playback", |caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.play)
            })
            .is_err());

        let queue_only = router_with_caps(ProviderCaps {
            transport: Some(TransportCaps {
                queue_read: true,
                queue_add: true,
                ..Default::default()
            }),
            extras: ProviderExtrasCaps {
                radio: true,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(queue_only
            .require_radio_start("music:track:one", false)
            .is_ok());

        let playable = router_with_caps(ProviderCaps {
            transport: Some(TransportCaps {
                play: true,
                queue_add: true,
                ..Default::default()
            }),
            extras: ProviderExtrasCaps {
                radio: true,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(playable
            .require_resource("music:playlist:focus", "playlist playback", |caps| {
                caps.transport
                    .as_ref()
                    .is_some_and(|transport| transport.play)
            })
            .is_ok());
        assert!(playable
            .require_radio_start("music:track:one", false)
            .is_ok());
    }

    #[test]
    fn resource_capability_gates_follow_uri_owner_and_retain_playlist_scope() {
        let default_provider = ProviderId::new("default").unwrap();
        let routed_provider = ProviderId::new("routed").unwrap();
        let routed_caps = ProviderCaps {
            extras: ProviderExtrasCaps {
                related_artists: true,
                ..Default::default()
            },
            transport: Some(TransportCaps {
                play: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let catalog = ProviderCatalog {
            default_provider: Some(default_provider.clone()),
            providers: vec![
                ProviderDescriptor {
                    id: default_provider.clone(),
                    uri_scheme: spotuify_core::UriScheme::new("default").unwrap(),
                    display_name: "Default".to_string(),
                    capabilities: ProviderCaps::default(),
                    is_default: true,
                },
                ProviderDescriptor {
                    id: routed_provider.clone(),
                    uri_scheme: spotuify_core::UriScheme::new("routed").unwrap(),
                    display_name: "Routed".to_string(),
                    capabilities: routed_caps,
                    is_default: false,
                },
            ],
        };
        let router = ProviderRouter {
            catalog: Some(catalog.clone()),
            selected: None,
        };

        assert!(router
            .require_resource("routed:artist:one", "related artists", |caps| {
                caps.extras.related_artists
            })
            .is_ok());
        assert!(router
            .require_resource("default:artist:one", "related artists", |caps| {
                caps.extras.related_artists
            })
            .is_err());
        assert_eq!(
            router
                .provider_for_resource("routed:playlist:focus")
                .unwrap(),
            Some(routed_provider)
        );

        let explicitly_default = ProviderRouter {
            catalog: Some(catalog),
            selected: Some(default_provider),
        };
        let error = explicitly_default
            .provider_for_resource("routed:playlist:focus")
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("conflicts with URI scheme `routed`"));
    }

    #[test]
    fn invalid_provider_id_returns_structured_usage_error() {
        let error = parse_provider_id(Some("Not Valid".to_string())).unwrap_err();
        let error = error.downcast_ref::<DaemonRequestError>().unwrap();
        assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::InvalidRequest);
        assert!(error.message.contains("invalid provider id"));
    }

    #[test]
    fn resolve_request_preserves_bare_id_and_expected_kind() {
        let provider = ProviderId::new("music").unwrap();
        let request = ProviderRouter {
            catalog: None,
            selected: Some(provider.clone()),
        }
        .resolve_request("bare-id", vec![MediaKind::Playlist]);

        assert!(matches!(
            request,
            Request::ResolveTarget {
                input,
                provider: Some(actual_provider),
                expected_kinds: Some(kinds),
            } if input == "bare-id"
                && actual_provider == provider
                && kinds == vec![MediaKind::Playlist]
        ));
    }

    #[test]
    fn terminal_mutation_result_preserves_structured_auth_error() {
        let provider = ProviderId::new("nondefault").unwrap();
        let data = ResponseData::Mutation {
            receipt: spotuify_protocol::CommandReceipt {
                ok: false,
                action: "queue".into(),
                message: "authorization revoked".into(),
                receipt_id: Some(spotuify_protocol::ReceiptId::new_v7()),
                mutation_id: Some(spotuify_protocol::MutationId::new_v7()),
                status: Some(spotuify_protocol::ReceiptStatus::Failed),
                error: Some(spotuify_protocol::ApiErrorSummary {
                    kind: spotuify_protocol::IpcErrorKind::AuthRevoked,
                    message: "authorization revoked".into(),
                    retry_after_secs: Some(17),
                    provider: Some(provider.clone()),
                    detail: Some("refresh token rejected".into()),
                }),
                replayed: true,
            },
        };

        let err = terminal_mutation_result(data).unwrap_err();
        let structured = err.downcast_ref::<DaemonRequestError>().unwrap();
        assert_eq!(
            structured.kind,
            spotuify_protocol::IpcErrorKind::AuthRevoked
        );
        assert_eq!(structured.provider.as_ref(), Some(&provider));
        assert_eq!(structured.retry_after_secs, Some(17));
        assert_eq!(structured.detail.as_deref(), Some("refresh token rejected"));
        assert!(!structured.retryable);
        assert!(structured
            .message
            .contains("spotuify login --provider nondefault"));
        assert!(structured
            .message
            .contains("terminal under its mutation id"));
    }

    #[test]
    fn terminal_mutation_result_returns_confirmed_receipt_not_pending_data() {
        let receipt_id = spotuify_protocol::ReceiptId::new_v7();
        let data = ResponseData::Mutation {
            receipt: spotuify_protocol::CommandReceipt {
                ok: true,
                action: "save".into(),
                message: "save confirmed".into(),
                receipt_id: Some(receipt_id),
                mutation_id: Some(spotuify_protocol::MutationId::new_v7()),
                status: Some(spotuify_protocol::ReceiptStatus::Confirmed),
                error: None,
                replayed: true,
            },
        };

        let terminal = terminal_mutation_result(data).unwrap();
        assert!(matches!(
            terminal,
            ResponseData::Mutation {
                receipt: spotuify_protocol::CommandReceipt {
                    receipt_id: Some(id),
                    status: Some(spotuify_protocol::ReceiptStatus::Confirmed),
                    replayed: true,
                    ..
                }
            } if id == receipt_id
        ));
    }

    fn media_item(uri: &str, name: &str, duration_ms: u64) -> MediaItem {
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
            duration_ms,
            image_url: None,
            kind: MediaKind::Track,
            source: None,
            freshness: None,
            explicit: None,
            is_playable: None,
            ..Default::default()
        }
    }

    fn line(start_ms: u64, text: &str) -> LyricLine {
        LyricLine {
            start_ms,
            text: text.to_string(),
            is_rtl: false,
        }
    }

    fn lyrics() -> SyncedLyrics {
        SyncedLyrics {
            provider: LyricsProvider::Lrclib,
            track_uri: "spotify:track:one".to_string(),
            lines: vec![
                line(0, "first"),
                line(1_000, "second"),
                line(2_000, "third"),
                line(3_000, "fourth"),
            ],
            fetched_at_ms: 1,
            synced: true,
            language: None,
            source_url: None,
        }
    }

    #[test]
    fn lyric_window_keeps_active_line_centered_when_possible() {
        let lines = lyrics().lines;

        assert_eq!(lyric_window(&lines, 2, 3), 1..4);
        assert_eq!(lyric_window(&lines, 0, 3), 0..3);
        assert_eq!(lyric_window(&lines, 3, 3), 1..4);
    }

    #[test]
    fn playback_progress_advances_while_playing_and_clamps_to_duration() {
        let anchor = Instant::now();
        let playback = Playback {
            item: Some(media_item("spotify:track:one", "One", 2_000)),
            is_playing: true,
            progress_ms: 1_500,
            ..Playback::default()
        };

        assert_eq!(
            playback_progress_at(&playback, anchor, anchor + Duration::from_secs(1)),
            2_000
        );

        let paused = Playback {
            is_playing: false,
            progress_ms: 1_500,
            ..playback
        };
        assert_eq!(
            playback_progress_at(&paused, anchor, anchor + Duration::from_secs(1)),
            1_500
        );
    }

    #[test]
    fn follow_view_applies_display_lead_to_active_line() {
        let playback = Playback {
            item: Some(media_item("spotify:track:one", "One", 4_000)),
            is_playing: false,
            progress_ms: 1_500,
            ..Playback::default()
        };
        let mut follower = LyricsFollower::new(playback, 700);
        follower.lyrics = Some(lyrics());

        let view = follower.view_at(follower.anchored_at);

        assert_eq!(view.active_line, Some(2));
    }

    #[test]
    fn jsonl_follow_output_emits_active_line_payload() {
        let playback = Playback {
            item: Some(media_item("spotify:track:one", "One", 4_000)),
            is_playing: true,
            progress_ms: 1_250,
            ..Playback::default()
        };
        let lyrics = lyrics();
        let view = FollowView {
            playback: &playback,
            lyrics: Some(&lyrics),
            progress_ms: 1_250,
            active_line: Some(1),
            status: None,
        };
        let mut out = Vec::new();

        write_follow_jsonl(&mut out, &view).expect("jsonl should write");

        let json: serde_json::Value =
            serde_json::from_slice(&out).expect("output should be valid JSON");
        assert_eq!(json["event"], "line");
        assert_eq!(json["track_uri"], "spotify:track:one");
        assert_eq!(json["line_index"], 1);
        assert_eq!(json["text"], "second");
    }

    #[test]
    fn table_follow_output_marks_current_line() {
        let playback = Playback {
            item: Some(media_item("spotify:track:one", "One", 4_000)),
            is_playing: false,
            progress_ms: 2_000,
            ..Playback::default()
        };
        let lyrics = lyrics();
        let view = FollowView {
            playback: &playback,
            lyrics: Some(&lyrics),
            progress_ms: 2_000,
            active_line: Some(2),
            status: None,
        };
        let mut out = Vec::new();

        write_follow_table(&mut out, &view, 3, false).expect("table should write");

        let rendered = String::from_utf8(out).expect("utf8 output");
        assert!(rendered.contains("paused  00:02"));
        assert!(rendered.contains("> third"));
    }
}
